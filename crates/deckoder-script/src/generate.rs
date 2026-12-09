//! Generated layers: `layers/<Nom>.luau` returns the layer's content.
//!
//! ```lua
//! local buttons = {}
//! for i = 1, 9 do
//!     buttons[pos(2, i)] = { text = tostring(i), action = { type = "type", text = tostring(i) } }
//! end
//! return { fill = { "2,1-2,8" }, buttons = buttons }
//! ```
//!
//! The script runs when the profile loads, in a sandbox of its own, with:
//! `pos(row, col)` (the `"row,col"` key), `layer` (`name`, `rows`, `cols`) and
//! `fs.list(dir)` / `fs.exists(path)`, read-only and limited to the profile.

use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use deckoder_model::{LAYERS_DIR, Layer, SCRIPT_EXT};
use mlua::{Lua, LuaSerdeExt, Value, VmState};

use crate::{CALL_BUDGET, short_error};

/// Memory a generator may use.
const MEMORY_LIMIT: usize = 32 << 20;
/// Most entries `fs.list` returns.
const LIST_LIMIT: usize = 4096;

/// Runs the generator of `name` and returns the layer it describes.
pub fn generate_layer(
    name: &str,
    source: &str,
    profile_dir: &Path,
    rows: u8,
    cols: u8,
) -> Result<Layer, String> {
    let file = format!("{LAYERS_DIR}/{name}.{SCRIPT_EXT}");
    let lua = Lua::new();
    let _ = lua.set_memory_limit(MEMORY_LIMIT);
    let deadline = Instant::now() + CALL_BUDGET * 4;
    lua.set_interrupt(move |_| {
        if Instant::now() > deadline {
            Err(mlua::Error::RuntimeError(format!(
                "génération interrompue : plus de {} ms",
                (CALL_BUDGET * 4).as_millis()
            )))
        } else {
            Ok(VmState::Continue)
        }
    });
    install(&lua, name, profile_dir, rows, cols).map_err(|e| e.to_string())?;
    lua.sandbox(true).map_err(|e| e.to_string())?;
    let value = lua
        .load(source)
        .set_name(format!("@{file}"))
        .eval::<Value>()
        .map_err(|e| short_error(&e))?;
    let Value::Table(_) = value else {
        return Err(format!(
            "{file} : le script doit se terminer par « return {{ buttons = … }} » (il renvoie {})",
            value.type_name()
        ));
    };
    let mut layer: Layer = lua
        .from_value(value)
        .map_err(|e| format!("{file} : calque invalide : {e}"))?;
    layer.name = name.to_owned();
    layer.generated = true;
    Ok(layer)
}

fn install(lua: &Lua, name: &str, dir: &Path, rows: u8, cols: u8) -> mlua::Result<()> {
    let g = lua.globals();
    // mlua installs a `require` that reads files: generators have `fs` instead.
    g.raw_set("require", Value::Nil)?;
    g.raw_set(
        "pos",
        lua.create_function(|_, (r, c): (u8, u8)| Ok(format!("{r},{c}")))?,
    )?;
    let layer = lua.create_table()?;
    layer.raw_set("name", name)?;
    layer.raw_set("rows", rows)?;
    layer.raw_set("cols", cols)?;
    g.raw_set("layer", layer)?;

    let fs = lua.create_table()?;
    let root = dir.to_path_buf();
    fs.raw_set(
        "list",
        lua.create_function(move |_, rel: Option<String>| {
            let path = inside(&root, rel.as_deref().unwrap_or(""))?;
            let mut names: Vec<String> = std::fs::read_dir(&path)
                .map_err(|e| mlua::Error::RuntimeError(format!("fs.list : {e}")))?
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.'))
                .take(LIST_LIMIT)
                .collect();
            names.sort();
            Ok(names)
        })?,
    )?;
    let root = dir.to_path_buf();
    fs.raw_set(
        "exists",
        lua.create_function(move |_, rel: String| {
            // A path that leads out of the profile, or nowhere, does not exist.
            Ok(inside(&root, &rel).is_ok_and(|p| p.exists()))
        })?,
    )?;
    g.raw_set("fs", fs)?;

    let n = name.to_owned();
    g.raw_set(
        "print",
        lua.create_function(move |_, args: mlua::Variadic<Value>| {
            let text: Vec<String> = args
                .iter()
                .map(|v| v.to_string().unwrap_or_else(|_| v.type_name().to_owned()))
                .collect();
            tracing::info!("[calque {n}] {}", text.join("\t"));
            Ok(())
        })?,
    )?;
    Ok(())
}

/// `rel` under the profile directory, where it really leads: no absolute
/// paths, no `..`, and no symbolic link out of the profile.
fn inside(root: &Path, rel: &str) -> mlua::Result<PathBuf> {
    let p = Path::new(rel);
    if p.components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(mlua::Error::RuntimeError(format!(
            "« {rel} » : chemin relatif au profil attendu, sans « .. »"
        )));
    }
    let fail = |e: std::io::Error| mlua::Error::RuntimeError(format!("« {rel} » : {e}"));
    let root = root.canonicalize().map_err(fail)?;
    let real = root.join(p).canonicalize().map_err(fail)?;
    if !real.starts_with(&root) {
        return Err(mlua::Error::RuntimeError(format!(
            "« {rel} » : mène hors du profil"
        )));
    }
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;
    use deckoder_model::{Action, Pos};

    #[test]
    fn builds_a_layer_from_a_loop() {
        let src = r#"
            local buttons = {}
            for c = 1, layer.cols do
                buttons[pos(2, c)] = { text = tostring(c), action = { type = "type", text = tostring(c) } }
            end
            return { fill = { "2,1-2,8" }, buttons = buttons }
        "#;
        let dir = tempfile::tempdir().unwrap();
        let l = generate_layer("Pavé", src, dir.path(), 4, 8).unwrap();
        assert!(l.generated);
        assert_eq!(l.name, "Pavé");
        assert_eq!(l.buttons.len(), 8);
        let b = &l.buttons[&"2,3".parse::<Pos>().unwrap()];
        assert_eq!(b.appearance.text.as_deref(), Some("3"));
        assert_eq!(b.action, Some(Action::Type { text: "3".into() }));
        assert_eq!(l.fill.len(), 1);
    }

    #[test]
    fn lists_files_inside_the_profile_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("icons/emoji")).unwrap();
        for f in ["b.svg", "a.svg", ".cache"] {
            std::fs::write(dir.path().join("icons/emoji").join(f), "").unwrap();
        }
        let src = r#"
            local buttons = {}
            for i, f in fs.list("icons/emoji") do
                buttons[pos(1, i)] = { icon = "icons/emoji/" .. f }
            end
            return { buttons = buttons }
        "#;
        let l = generate_layer("E", src, dir.path(), 4, 8).unwrap();
        let icons: Vec<_> = l
            .buttons
            .values()
            .map(|b| b.appearance.icon.clone().unwrap())
            .collect();
        assert_eq!(icons, ["icons/emoji/a.svg", "icons/emoji/b.svg"]);
        let e = generate_layer(
            "E",
            r#"return { buttons = fs.list("../..") }"#,
            dir.path(),
            4,
            8,
        )
        .unwrap_err();
        assert!(e.contains(".."), "{e}");
    }

    /// Neither `require` nor a symbolic link reaches files out of the profile.
    #[test]
    fn generators_stay_inside_the_profile() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.luau"), "return 1").unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("icons")).unwrap();
        std::fs::write(dir.path().join("icons/a.svg"), "").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("icons/dehors")).unwrap();
        let text = |src: &str| {
            let src =
                format!("return {{ buttons = {{ [pos(1, 1)] = {{ text = tostring({src}) }} }} }}");
            let l = generate_layer("G", &src, dir.path(), 4, 8)?;
            Ok::<_, String>(
                l.buttons
                    .values()
                    .next()
                    .unwrap()
                    .appearance
                    .text
                    .clone()
                    .unwrap(),
            )
        };
        assert_eq!(text("require").unwrap(), "nil");
        assert_eq!(text(r#"fs.exists("icons/a.svg")"#).unwrap(), "true");
        assert_eq!(
            text(r#"fs.exists("icons/dehors/secret.luau")"#).unwrap(),
            "false"
        );
        assert_eq!(text(r#"fs.exists("icons/dehors")"#).unwrap(), "false");
        let e = text(r#"#fs.list("icons/dehors")"#).unwrap_err();
        assert!(e.contains("hors du profil"), "{e}");
        // The link itself is listed: it is a name inside the profile.
        assert_eq!(text(r#"#fs.list("icons")"#).unwrap(), "2");
    }

    #[test]
    fn reports_errors_with_the_file_name() {
        let dir = tempfile::tempdir().unwrap();
        let e = generate_layer("X", "local x = nil\nreturn x.y", dir.path(), 4, 8).unwrap_err();
        assert!(e.contains("layers/X.luau:2"), "{e}");
        let e = generate_layer(
            "X",
            r#"return { buttons = { ["9"] = {} } }"#,
            dir.path(),
            4,
            8,
        )
        .unwrap_err();
        assert!(e.contains("calque invalide"), "{e}");
        let e = generate_layer("X", "while true do end", dir.path(), 4, 8).unwrap_err();
        assert!(e.contains("interrompue"), "{e}");
    }
}
