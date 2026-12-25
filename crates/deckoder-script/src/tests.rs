use super::*;
use std::collections::BTreeSet;

use deckoder_model::Color;

fn binding(script: &str) -> Binding {
    Binding {
        layer: "Main".into(),
        pos: Pos::new(0, 0),
        script: script.into(),
        params: BTreeMap::new(),
    }
}

fn host_with(source: &str) -> ScriptHost {
    let mut h = ScriptHost::new();
    let src = source.to_owned();
    h.sync(&[binding("s")], &move |_| Ok(src.clone()), &[]);
    h
}

fn text(h: &ScriptHost) -> Option<String> {
    h.overlay("Main", Pos::new(0, 0))?.text.clone()
}

const COUNTER: &str = r#"
return {
    init = function(key) key.state.n = key.state.n or key.params.from or 0 end,
    tick = function(key) key.text = tostring(key.state.n) end,
    press = function(key) key.state.n += 1 end,
}
"#;

#[test]
fn init_then_tick_draw_the_key() {
    let mut h = host_with(COUNTER);
    assert!(h.tick(Instant::now(), &[]));
    assert_eq!(text(&h).as_deref(), Some("0"));
    assert_eq!(h.next_deadline(), None, "no `every`: no more ticks");
}

#[test]
fn press_updates_state_and_ticks_again() {
    let mut h = host_with(COUNTER);
    h.tick(Instant::now(), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    assert_eq!(text(&h).as_deref(), Some("0"), "drawn by the next tick");
    assert!(h.next_deadline().is_some());
    assert!(h.tick(Instant::now(), &[]));
    assert_eq!(text(&h).as_deref(), Some("2"));
    assert_eq!(h.next_deadline(), None);
    h.tick_all_soon(Instant::now());
    assert!(h.next_deadline().is_some());
}

#[test]
fn params_reach_the_script() {
    let mut h = ScriptHost::new();
    let mut b = binding("s");
    b.params.insert("from".into(), toml::Value::Integer(41));
    h.sync(&[b], &|_| Ok(COUNTER.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("41"));
}

#[test]
fn editing_the_script_keeps_the_state() {
    let mut h = host_with(COUNTER);
    h.press("Main", Pos::new(0, 0), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    let edited = COUNTER.replace("tostring(key.state.n)", r##""#" .. key.state.n"##);
    h.sync(&[binding("s")], &move |_| Ok(edited.clone()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("#2"));
}

#[test]
fn every_schedules_ticks() {
    let mut h = host_with(
        r#"return { every = 0.5, tick = function(key, dt) key.state.n = (key.state.n or 0) + 1; key.text = tostring(key.state.n) end }"#,
    );
    let t0 = Instant::now();
    h.tick(t0, &[]);
    let next = h.next_deadline().unwrap();
    assert!(next >= t0 + Duration::from_millis(450), "{:?}", next - t0);
    assert!(!h.tick(t0 + Duration::from_millis(100), &[]), "not due yet");
    assert!(h.tick(next, &[]));
    assert_eq!(text(&h).as_deref(), Some("2"));
}

#[test]
fn deck_api_queues_actions_and_sees_layers() {
    let mut h = host_with(
        r#"return { press = function(key)
            if deck.visible("Dev") then deck.hide("Dev") else deck.show("Dev") end
            deck.launch("kate", {"a.txt"})
            deck.open("https://example.org")
            deck.back_to("Main")
        end }"#,
    );
    h.press("Main", Pos::new(0, 0), &["Main".into(), "Dev".into()]);
    let effects = h.take_effects();
    assert_eq!(
        effects[0],
        Action::Layer {
            op: LayerOp::Hide,
            layer: "Dev".into()
        }
    );
    assert!(
        matches!(&effects[1], Action::Launch { program, args, .. } if program == "kate" && args == &["a.txt"])
    );
    assert!(matches!(&effects[2], Action::Open { target, .. } if target == "https://example.org"));
    assert!(matches!(&effects[3], Action::UnstackTo { layer, included: false } if layer == "Main"));
    assert!(h.take_effects().is_empty());
}

#[test]
fn errors_are_reported_with_the_line() {
    let h = host_with("return {\n  tick = function(key) key.text = 'a' .. nil end,\n");
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].key.is_none());
    assert!(
        errors[0].message.contains("scripts/s.luau:3"),
        "{}",
        errors[0].message
    );

    let mut h = host_with("return {\n  tick = function(key)\n    key.text = 'a' .. nil\n  end,\n}");
    h.tick(Instant::now(), &[]);
    let e = h.error("Main", Pos::new(0, 0)).unwrap();
    assert!(e.contains("scripts/s.luau:3"), "{e}");

    let mut h = host_with("return { tick = function(key) key.background = 'vert' end }");
    h.tick(Instant::now(), &[]);
    assert!(
        h.error("Main", Pos::new(0, 0))
            .unwrap()
            .contains("key.background")
    );

    let h = host_with("local x = 1");
    assert!(h.errors()[0].message.contains("return"), "{:?}", h.errors());
}

#[test]
fn an_error_stays_until_its_function_succeeds() {
    let mut h = host_with(
        "return { tick = function(key) key.text = key.state.ok and 'ok' or nil .. 'x' end, press = function(key) key.state.ok = true end }",
    );
    h.tick(Instant::now(), &[]);
    let e = h.error("Main", Pos::new(0, 0)).unwrap().to_owned();
    assert!(!e.contains("traceback"), "{e}");
    // `press` succeeds but does not fix `tick`: the error stays until tick runs.
    h.press("Main", Pos::new(0, 0), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), Some(e.as_str()));
    h.tick(Instant::now(), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), None);
}

#[test]
fn endless_loops_are_interrupted() {
    let mut h = host_with("return { press = function(key) while true do end end }");
    let t = Instant::now();
    h.press("Main", Pos::new(0, 0), &[]);
    assert!(t.elapsed() < Duration::from_secs(2));
    assert!(
        h.error("Main", Pos::new(0, 0))
            .unwrap()
            .contains("interrompu")
    );
    // The VM still works afterwards.
    h.sync(
        &[binding("s")],
        &|_| Ok("return { tick = function(key) key.text = 'ok' end }".into()),
        &[],
    );
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("ok"));
}

#[test]
fn scripts_cannot_touch_globals_or_each_other() {
    let mut h = ScriptHost::new();
    let a = binding("a");
    let mut b = binding("b");
    b.pos = Pos::new(0, 1);
    h.sync(
        &[a, b],
        &|name| {
            Ok(match name {
                "a" => "shared = 'a'; return { tick = function(key) key.text = tostring(shared) end }",
                _ => "return { tick = function(key) key.text = tostring(shared); deck.show = nil end }",
            }
            .into())
        },
        &[],
    );
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("a"));
    assert_eq!(
        h.overlay("Main", Pos::new(0, 1))
            .and_then(|o| o.text.clone())
            .as_deref(),
        Some("nil"),
        "b does not see a's globals"
    );
    assert!(
        h.error("Main", Pos::new(0, 1))
            .unwrap()
            .contains("readonly")
    );
}

#[test]
fn print_goes_to_the_log() {
    let mut h = host_with("return { tick = function(key) print('bonjour', 42) end }");
    h.tick(Instant::now(), &[]);
    assert_eq!(h.log(), ["[s] bonjour\t42"]);
}

#[test]
fn missing_script_is_an_error_and_removed_keys_go_away() {
    let mut h = ScriptHost::new();
    h.sync(
        &[binding("x")],
        &|_| Err("scripts/x.luau introuvable".into()),
        &[],
    );
    assert_eq!(
        h.error("Main", Pos::new(0, 0)),
        Some("scripts/x.luau introuvable")
    );
    h.sync(&[], &|_| unreachable!(), &[]);
    assert!(h.errors().is_empty());
    assert!(h.overlay("Main", Pos::new(0, 0)).is_none());
}

#[test]
fn desktop_api_queues_actions_and_reads_state() {
    let mut h = host_with(
        r#"return { press = function(key)
            deck.keys("ctrl+c")
            deck.type("Bonjour")
            deck.set_volume("+5%")
            deck.set_volume("toggle_mute", "input")
            local w = deck.window()
            local v, muted = deck.volume()
            key.text = w.class .. " " .. v .. " " .. tostring(muted)
        end }"#,
    );
    h.set_window(Some(WindowInfo {
        class: "kate".into(),
        ..Default::default()
    }));
    h.set_volume_query(Box::new(|d| {
        (d == AudioDevice::Output).then_some((0.5, false))
    }));
    h.press("Main", Pos::new(0, 0), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), None);
    assert_eq!(text(&h).as_deref(), Some("kate 0.5 false"));
    let e = h.take_effects();
    assert_eq!(
        e[0],
        Action::Keys {
            keys: "ctrl+c".into()
        }
    );
    assert_eq!(
        e[1],
        Action::Type {
            text: "Bonjour".into()
        }
    );
    assert_eq!(
        e[3],
        Action::Volume {
            device: AudioDevice::Input,
            change: VolumeChange::ToggleMute
        }
    );

    let mut h = host_with(r#"return { press = function(key) deck.set_volume("fort") end }"#);
    h.press("Main", Pos::new(0, 0), &[]);
    assert!(h.error("Main", Pos::new(0, 0)).unwrap().contains("fort"));
}

/// The example sleep key: grey while unknown, green when sleep is allowed,
/// red with the first blocking program otherwise.
#[test]
fn sleep_key_shows_the_first_inhibitor() {
    use std::cell::RefCell;
    let state: Rc<RefCell<Option<Vec<SleepInhibitor>>>> = Rc::default();
    let mut h = ScriptHost::new();
    let s = state.clone();
    h.set_sleep_query(Box::new(move || s.borrow().clone()));
    let src = include_str!("../../../examples/profile/scripts/veille.luau");
    h.sync(&[binding("veille")], &|_| Ok(src.into()), &[]);
    let mut show = |list: Option<Vec<SleepInhibitor>>| {
        *state.borrow_mut() = list;
        let now = Instant::now();
        h.tick_all_soon(now);
        h.tick(now, &[]);
        assert_eq!(h.error("Main", Pos::new(0, 0)), None);
        h.overlay("Main", Pos::new(0, 0))
            .unwrap()
            .icon
            .clone()
            .unwrap()
    };
    let has = |svg: &str, parts: &[&str]| {
        for p in parts {
            assert!(svg.contains(p), "« {p} » absent de {svg}");
        }
    };
    let app = |name: &str| SleepInhibitor {
        app: name.into(),
        reason: "Lecture".into(),
    };
    has(&show(None), &[">Veille<", "#6b6b6b", ">?<"]);
    has(&show(Some(vec![])), &["#2fbf5b", ">autorisée<"]);
    has(
        &show(Some(vec![app("firefox")])),
        &["#e5484d", ">firefox<", ">bloque<"],
    );
    let svg = show(Some(vec![
        app("claude-desktop"),
        app("firefox"),
        app("mpv"),
    ]));
    // A long name goes on two lines, cut after its dash.
    has(&svg, &[">claude-<", ">desktop<", ">+ 2 autres<"]);
    assert!(!svg.contains("firefox"), "only the first one: {svg}");
    // Each other program counts once.
    let svg = show(Some(vec![app("vlc"), app("firefox"), app("firefox")]));
    has(&svg, &[">vlc<", ">+ 1 autre<"]);
    has(&show(Some(vec![app("vlc"), app("vlc")])), &[">bloque<"]);
    // A long name is shortened rather than overflowing the key.
    let svg = show(Some(vec![app("un-programme-au-nom-vraiment-très-long")]));
    assert!(svg.contains("…<"), "{svg}");
}

/// A long title shrinks, then is cut, rather than going under the light.
#[test]
fn sleep_key_title_stops_before_the_light() {
    let title = |t: &str| {
        let mut h = ScriptHost::new();
        let src = include_str!("../../../examples/profile/scripts/veille.luau");
        let mut b = binding("veille");
        b.params
            .insert("titre".into(), toml::Value::String(t.into()));
        h.sync(&[b], &|_| Ok(src.into()), &[]);
        let now = Instant::now();
        h.tick_all_soon(now);
        h.tick(now, &[]);
        assert_eq!(h.error("Main", Pos::new(0, 0)), None);
        let svg = h.overlay("Main", Pos::new(0, 0)).unwrap().icon.clone();
        let svg = svg.unwrap();
        // The title is the first text of the key.
        let (_, rest) = svg.split_once("font-size=\"").unwrap();
        let (size, rest) = rest.split_once('"').unwrap();
        let (_, rest) = rest.split_once('>').unwrap();
        let (text, _) = rest.split_once('<').unwrap();
        (size.parse::<f64>().unwrap(), text.to_owned())
    };
    assert_eq!(title("Veille"), (18.0, "Veille".into()));
    let (size, text) = title("Mise en veille");
    assert_eq!(text, "Mise en veille");
    assert!(size < 10.0, "{size}");
    // Capitals are wider: 82 units at size 18 in Noto Sans, for 72 available.
    let (size, text) = title("SOMMEIL");
    assert_eq!(text, "SOMMEIL");
    assert!(size < 15.0, "{size}");
    let (size, text) = title("Mise en veille de l'ordinateur à l'étage");
    assert_eq!(size, 9.0);
    assert!(text.starts_with("Mise en") && text.ends_with('…'), "{text}");
    // Cut between characters, not inside one.
    let (_, text) = title(&"É".repeat(20));
    assert_eq!(text, "ÉÉÉÉÉÉ…");
}

const SITE: &str = r#"
return {
    button = {
        label = "Site web",
        params = {
            { name = "url", kind = "text", label = "Adresse" },
            { name = "titre", kind = "text?" },
            { name = "taille", kind = "number", default = 0.3 },
        },
    },
    tick = function(key)
        key.text = (key.params.titre or key.params.url or "?") .. " " .. key.params.taille
    end,
    press = function(key) deck.open(key.params.url) end,
}
"#;

#[test]
fn button_types_fill_defaults_and_require_params() {
    let mut h = ScriptHost::new();
    let mut b = binding("site");
    let src = SITE.to_owned();
    let read = move |_: &str| Ok(src.clone());
    h.sync(&[b.clone()], &read, &[]);
    h.tick(Instant::now(), &[]);
    let t = h.button_type("site").unwrap();
    assert_eq!(t.label, "Site web");
    assert_eq!(t.params.len(), 3);
    assert!(t.params[0].required() && !t.params[1].required() && !t.params[2].required());
    assert_eq!(t.params[1].kind, ParamKind::Text);
    assert!(
        h.error("Main", Pos::new(0, 0))
            .unwrap()
            .contains("« url » manquant"),
        "{:?}",
        h.error("Main", Pos::new(0, 0))
    );
    b.params
        .insert("url".into(), toml::Value::String("https://kde.org".into()));
    h.sync(&[b], &read, &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), None);
    assert_eq!(text(&h).as_deref(), Some("https://kde.org 0.3"));
}

#[test]
fn describe_reads_the_type_and_its_mistakes() {
    let t = describe("site", SITE).unwrap().unwrap();
    assert_eq!(t.params[2].default, Some(toml::Value::Float(0.3)));
    assert_eq!(describe("c", COUNTER).unwrap(), None);
    let bad = r#"return { button = { params = { { name = "x", kind = "texte" } } } }"#;
    let e = describe("b", bad).unwrap_err();
    assert!(e.contains("texte") && e.contains("scripts/b.luau"), "{e}");
}

/// Names declared in a `declare <name>: { … }` table or a `declare class <name>`
/// block of the definitions file.
fn declared(block: &str) -> BTreeSet<String> {
    let defs = LUAU_DEFINITIONS;
    let (start, end) = if let Some(name) = block.strip_prefix("class ") {
        (format!("declare extern type {name} with\n"), "end")
    } else {
        (format!("declare {block}: {{\n"), "}")
    };
    let body = &defs[defs
        .find(&start)
        .unwrap_or_else(|| panic!("{start} missing"))
        + start.len()..];
    body.lines()
        .take_while(|l| *l != end)
        .filter_map(|l| {
            let l = l.strip_prefix('\t')?;
            let name = l.split(':').next()?;
            (!l.starts_with('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                .then(|| name.to_owned())
        })
        .collect()
}

/// The keys of a global table, as a script sees them.
fn runtime_keys(table: &str) -> BTreeSet<String> {
    let h = host_with(&format!(
        r#"return {{ tick = function(key)
            local names = {{}}
            for k in {table} do table.insert(names, k) end
            key.text = table.concat(names, " ")
        end }}"#
    ));
    let mut h = h;
    h.tick(Instant::now(), &[]);
    text(&h)
        .unwrap_or_default()
        .split(' ')
        .map(str::to_owned)
        .collect()
}

#[test]
fn definitions_match_the_deck_api() {
    assert_eq!(declared("deck"), runtime_keys("deck"));
}

#[test]
fn definitions_match_the_key_fields() {
    let all = Appearance {
        background: Some(Color::WHITE),
        icon: Some("x".into()),
        icon_scale: Some(1.0),
        text: Some("x".into()),
        text_position: Some(deckoder_model::TextPosition::Top),
        text_color: Some(Color::WHITE),
        text_size: Some(0.2),
        bold: Some(true),
    };
    let toml::Value::Table(t) = toml::Value::try_from(&all).unwrap() else {
        panic!()
    };
    let mut expected: BTreeSet<String> = t.keys().cloned().collect();
    // Set by the host on every key.
    expected.extend(runtime_keys("key").into_iter().filter(|k| !k.is_empty()));
    expected.insert("every".into());
    expected.insert("every_hidden".into());
    assert_eq!(declared("class Key"), expected);
}

#[test]
fn definitions_match_the_layer_generator() {
    let dir = tempfile::tempdir().unwrap();
    let names = |t: &str| {
        let src = format!(
            r#"local n = {{}} for k in {t} do table.insert(n, k) end table.sort(n)
            return {{ buttons = {{ [pos(1, 1)] = {{ text = table.concat(n, " ") }} }} }}"#
        );
        let l = generate_layer("G", &src, dir.path(), 4, 8).unwrap();
        let text = l
            .buttons
            .values()
            .next()
            .unwrap()
            .appearance
            .text
            .clone()
            .unwrap();
        text.split(' ').map(str::to_owned).collect::<BTreeSet<_>>()
    };
    assert_eq!(declared("fs"), names("fs"));
    assert_eq!(declared("layer"), names("layer"));
    assert!(LUAU_DEFINITIONS.contains("declare function pos("));
}

#[test]
fn definitions_match_the_app_api() {
    assert_eq!(declared("app"), runtime_keys("app"));
    let all = deckoder_model::AppCommand {
        id: "x".into(),
        label: "x".into(),
        tooltip: "x".into(),
        icon: Some("x".into()),
        enabled: true,
        checked: Some(true),
    };
    let toml::Value::Table(t) = toml::Value::try_from(&all).unwrap() else {
        panic!()
    };
    assert_eq!(
        declared("class AppCommand"),
        t.keys().cloned().collect::<BTreeSet<_>>()
    );
}

#[test]
fn definitions_match_the_net_api() {
    assert_eq!(declared("net"), runtime_keys("net"));
}

/// Ticks until the key shows something else than `before`, or gives up.
fn tick_until_changed(h: &mut ScriptHost, before: Option<&str>) -> Option<String> {
    let t0 = Instant::now();
    loop {
        h.tick(Instant::now(), &[]);
        let now = text(h);
        if now.as_deref() != before || t0.elapsed() > Duration::from_secs(10) {
            return now;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn network_answers_come_back_to_the_key() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut got = String::new();
        s.read_to_string(&mut got).unwrap();
        s.write_all(format!(r#"{{"echo": "{got}", "n": [1, 2]}}"#).as_bytes())
            .unwrap();
    });
    let mut h = host_with(&format!(
        r#"return {{
            init = function(key)
                key.text = "…"
                net.tcp("127.0.0.1", {port}, "salut", function(key, r)
                    local t = net.json_decode(r.data)
                    key.state.got = t.echo .. " " .. #t.n
                end)
            end,
            tick = function(key) key.text = key.state.got or "…" end,
        }}"#
    ));
    assert!(h.next_deadline().is_some(), "an answer is awaited");
    assert_eq!(
        tick_until_changed(&mut h, Some("…")).as_deref(),
        Some("salut 2")
    );
    assert!(h.errors().is_empty(), "{:?}", h.errors());
    // Nothing awaited any more, no tick scheduled.
    assert_eq!(h.next_deadline(), None);
}

#[test]
fn json_round_trips_and_reports_mistakes() {
    let mut h = host_with(
        r#"return { tick = function(key)
            local t = net.json_decode('{"a": [1, 2, 3], "b": null, "c": "é"}')
            key.text = #t.a .. tostring(t.b) .. t.c .. " " .. net.json_encode({ x = 1 })
            net.json_decode("{")
        end }"#,
    );
    h.tick(Instant::now(), &[]);
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].message.contains("JSON invalide"), "{errors:?}");
    // The text was set before the failing call.
    assert_eq!(text(&h).as_deref(), Some(r#"3nilé {"x":1}"#));
}

#[test]
fn requests_are_limited_per_key() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // Three requests at once: the third is answered with an error.
    let mut h = host_with(&format!(
        r#"return {{
            init = function(key)
                key.state.errors = {{}}
                for i = 1, 3 do
                    net.http("http://127.0.0.1:{port}/", function(key, r)
                        table.insert(key.state.errors, r.error or "")
                    end)
                end
            end,
            tick = function(key)
                key.text = tostring(#key.state.errors)
                for _, e in key.state.errors do
                    if string.find(e, "déjà") then key.text ..= " limite" end
                end
            end,
        }}"#
    ));
    let t0 = Instant::now();
    while text(&h).as_deref() != Some("3 limite") && t0.elapsed() < Duration::from_secs(10) {
        h.tick(Instant::now(), &[]);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(text(&h).as_deref(), Some("3 limite"));
}

#[test]
fn bad_network_calls_are_script_errors() {
    for (call, expected) in [
        (
            r#"net.http("ftp://x", function() end)"#,
            "http:// ou https://",
        ),
        (
            r#"net.http("https://x", { method = "BREW" }, function() end)"#,
            "méthode",
        ),
        (r#"net.http("https://x")"#, "callback"),
    ] {
        let mut h = host_with(&format!("return {{ tick = function(key) {call} end }}"));
        h.tick(Instant::now(), &[]);
        let errors = h.errors();
        assert!(
            errors.first().is_some_and(|e| e.message.contains(expected)),
            "{call}: {errors:?}"
        );
    }
}

/// The example chronometer resets while the key is still held, so the user
/// sees that the press was long enough.
#[test]
fn chrono_resets_before_the_key_is_released() {
    let at = Pos::new(0, 0);
    let mut h = host_with(include_str!(
        "../../../examples/profile/scripts/chrono.luau"
    ));
    h.tick(Instant::now(), &[]);
    // Short press: starts.
    h.press("Main", at, &[]);
    h.release("Main", at, &[]);
    std::thread::sleep(Duration::from_millis(150));
    h.tick(Instant::now(), &[]);
    assert_ne!(text(&h).as_deref(), Some("Chrono\n0:00.0"));
    // Long press: reset once a second has gone by, key still down.
    h.press("Main", at, &[]);
    h.tick(Instant::now(), &[]);
    assert!(h.next_deadline().is_some(), "ticks while held");
    std::thread::sleep(Duration::from_millis(1050));
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("Chrono\n0:00.0"));
    let held = h.overlay("Main", at).unwrap().background;
    assert!(held.is_some(), "the key shows the reset");
    // Releasing then neither starts it again nor keeps the colour.
    h.release("Main", at, &[]);
    h.tick(Instant::now(), &[]);
    std::thread::sleep(Duration::from_millis(150));
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("Chrono\n0:00.0"));
    assert_eq!(h.overlay("Main", at).unwrap().background, None);
    assert_eq!(h.next_deadline(), None);
}

/// The example counter, like the chronometer, resets while the key is held.
#[test]
fn counter_resets_before_the_key_is_released() {
    let at = Pos::new(0, 0);
    let mut h = host_with(include_str!(
        "../../../examples/profile/scripts/compteur.luau"
    ));
    h.tick(Instant::now(), &[]);
    for _ in 0..2 {
        h.press("Main", at, &[]);
        h.release("Main", at, &[]);
    }
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("Compteur\n2"));
    assert_eq!(h.next_deadline(), None);
    h.press("Main", at, &[]);
    h.tick(Instant::now(), &[]);
    assert!(h.next_deadline().is_some(), "ticks while held");
    std::thread::sleep(Duration::from_millis(1050));
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("Compteur\n0"));
    assert!(h.overlay("Main", at).unwrap().background.is_some());
    // Releasing neither counts nor keeps the colour.
    h.release("Main", at, &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("Compteur\n0"));
    assert_eq!(h.overlay("Main", at).unwrap().background, None);
    assert_eq!(h.next_deadline(), None);
}

/// A fake Proxmox VE: `/` answers, `/api2/json/nodes` only with the token.
fn fake_pve() -> u16 {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { return };
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut token = false;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap() == 0 || h == "\r\n" {
                    break;
                }
                token |= h
                    .to_ascii_lowercase()
                    .starts_with("authorization: pveapitoken=deck@pve!d=s3cret");
            }
            let path = line.split_whitespace().nth(1).unwrap_or_default();
            let (status, body) = match path {
                "/" => ("200 OK", "<html></html>".to_owned()),
                "/api2/json/nodes" if token => (
                    "200 OK",
                    r#"{"data":[
                        {"node":"pve1","status":"online","cpu":0.123,"mem":4,"maxmem":8},
                        {"node":"pve2","status":"offline"}
                    ]}"#
                    .to_owned(),
                ),
                "/api2/json/cluster/resources?type=vm" if token => (
                    "200 OK",
                    r#"{"data":[
                        {"vmid":103,"type":"qemu","name":"TrueNAS","status":"running","cpu":0.05,"mem":1,"maxmem":4},
                        {"vmid":101,"type":"lxc","name":"projects","status":"stopped"},
                        {"vmid":120,"type":"lxc","name":"ia","status":"stopped"},
                        {"vmid":140,"type":"qemu","name":"ia","status":"running"},
                        {"vmid":150,"type":"qemu","name":"sansmem","status":"running","maxmem":4}
                    ]}"#
                    .to_owned(),
                ),
                "/api2/json/cluster/resources" if token => (
                    "200 OK",
                    r#"{"data":[
                        {"type":"node","node":"pve1","status":"online"},
                        {"type":"node","node":"pve2","status":"online"},
                        {"vmid":103,"type":"qemu","name":"TrueNAS","status":"running"},
                        {"vmid":101,"type":"lxc","name":"projects","status":"stopped"},
                        {"type":"storage","storage":"local","status":"available"}
                    ]}"#
                    .to_owned(),
                ),
                _ => ("401 Unauthorized", String::new()),
            };
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    port
}

#[test]
fn pve_shows_the_state_of_a_node() {
    let port = fake_pve();
    // The key's SVG once the answer is in: the light is no longer grey.
    let show = |params: &[(&str, &str)]| -> String {
        let mut h = ScriptHost::new();
        // The token is a secret of the keyring.
        h.set_secret_reader(Box::new(|name| {
            Ok(match name {
                "pve" => Some("deck@pve!d=s3cret".into()),
                "faux" => Some("deck@pve!d=faux".into()),
                _ => None,
            })
        }));
        let mut b = binding("pve");
        b.params
            .insert("hote".into(), format!("http://127.0.0.1:{port}/").into());
        for (k, v) in params {
            b.params.insert((*k).into(), (*v).into());
        }
        let src = include_str!("../../../examples/profile/scripts/pve.luau");
        h.sync(&[b], &|_| Ok(src.into()), &[]);
        let t0 = Instant::now();
        loop {
            h.tick(Instant::now(), &[]);
            assert_eq!(h.error("Main", Pos::new(0, 0)), None);
            let a = h.overlay("Main", Pos::new(0, 0)).unwrap();
            assert_eq!(a.text, None);
            let svg = a.icon.clone().unwrap();
            if !svg.contains("#6b6b6b") || t0.elapsed() > Duration::from_secs(10) {
                return svg;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    const GREEN: &str = "#2fbf5b";
    const ORANGE: &str = "#f0a020";
    const RED: &str = "#e5484d";
    let has = |svg: &str, parts: &[&str]| {
        for p in parts {
            assert!(svg.contains(p), "« {p} » absent de {svg}");
        }
    };
    let token = ("jeton", "pve");
    has(&show(&[]), &[">127.0.0.1<", GREEN, ">en ligne<"]);
    let node = show(&[token, ("noeud", "pve1")]);
    // Bars: 84 px wide at 100 %, so 12.3 % and 50 %.
    has(
        &node,
        &[
            ">pve1<",
            GREEN,
            ">CPU<",
            ">12 %<",
            "width=\"10.3\"",
            ">RAM<",
            ">50 %<",
            "width=\"42.0\"",
        ],
    );
    has(&show(&[token, ("noeud", "pve2")]), &[RED, ">hors ligne<"]);
    // Cluster health: nodes, and the VMs that must run.
    has(
        &show(&[token, ("titre", "Cluster")]),
        &[">Cluster<", GREEN, ">2/2 nœuds<"],
    );
    has(
        &show(&[token, ("vms", "103, TrueNAS")]),
        &[GREEN, ">2/2 nœuds<", ">2/2 VM<"],
    );
    has(&show(&[token, ("vms", "103,projects")]), &[RED, ">1/2 VM<"]);
    has(&show(&[token, ("vms", "103,999")]), &[ORANGE, ">1/2 VM<"]);
    has(
        &show(&[("jeton", "faux"), ("noeud", "pve1")]),
        &[ORANGE, ">jeton refusé<"],
    );
    has(&show(&[("titre", "a<b")]), &[">a&lt;b<"]);
    // VMs and containers, by number or name; the title is the VM's name.
    has(
        &show(&[token, ("vm", "103")]),
        &[">TrueNAS<", GREEN, ">5 %<", ">25 %<"],
    );
    has(
        &show(&[token, ("vm", "projects")]),
        &[">projects<", RED, ">arrêtée<"],
    );
    has(&show(&[token, ("vm", "ia")]), &[ORANGE, ">nom en double<"]);
    has(&show(&[token, ("vm", "140")]), &[">ia<", GREEN]);
    has(&show(&[token, ("vm", "999")]), &[ORANGE, ">VM inconnue<"]);
    has(&show(&[("vm", "103")]), &[ORANGE, ">jeton requis<"]);
    // A red light is checked with the VM itself, at its direct address: a
    // port that takes the connection turns it green, one that does not keeps
    // the red of Proxmox. A green light asks nothing more.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    let open = format!("http://127.0.0.1:{port}/ui");
    has(
        &show(&[token, ("vm", "projects"), ("direct", &open)]),
        &[">projects<", GREEN, ">en ligne<", ">sans PVE<"],
    );
    has(
        &show(&[token, ("vm", "projects"), ("direct", &closed)]),
        &[RED, ">arrêtée<"],
    );
    has(
        &show(&[token, ("vm", "103"), ("direct", &closed)]),
        &[GREEN, ">5 %<"],
    );
    // The node that hosts it does not answer, the VM does.
    has(
        &show(&[("hote", &closed), token, ("vm", "129"), ("direct", &open)]),
        &[">129<", GREEN, ">sans PVE<"],
    );
    has(
        &show(&[("hote", &closed), token, ("vm", "129"), ("direct", &closed)]),
        &[RED, ">injoignable<"],
    );
    has(
        &show(&[token, ("vm", "projects"), ("direct", "pas une adresse")]),
        &[ORANGE, ">adresse ?<"],
    );
    // Only VM keys look at it: a node or the cluster keeps its own red.
    has(
        &show(&[token, ("noeud", "pve2"), ("direct", &open)]),
        &[RED, ">hors ligne<"],
    );
    has(
        &show(&[token, ("vms", "projects"), ("direct", &open)]),
        &[RED, ">0/1 VM<"],
    );
    // A running VM without its memory in use.
    has(
        &show(&[token, ("vm", "150")]),
        &[">sansmem<", GREEN, ">0 %<"],
    );
}

/// The parts of a direct address the Proxmox key connects to.
#[test]
fn pve_direct_address_gives_host_and_port() {
    let lua = mlua::Lua::new();
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    // From the first helper it uses to the end of hote_port.
    let f = &src[src.find("local function ipv4_valide").unwrap()..];
    let end = f.find("local function hote_port").unwrap();
    let f = &f[..end + f[end..].find("\nend\n").unwrap() + 5];
    let hote_port: mlua::Function = lua.load(format!("{f}\nreturn hote_port")).eval().unwrap();
    let parts = |a: &str| -> (Option<String>, Option<u16>) { hote_port.call(a).unwrap() };
    let some = |h: &str, p: u16| (Some(h.to_owned()), Some(p));
    assert_eq!(
        parts("https://192.168.4.125:8007"),
        some("192.168.4.125", 8007)
    );
    assert_eq!(parts("https://pbs/#pbsDashboard"), some("pbs", 443));
    assert_eq!(parts("HTTP://pbs:80?x"), some("pbs", 80));
    assert_eq!(parts("http://pbs"), some("pbs", 80));
    assert_eq!(parts("https://moi@pbs:8007/"), some("pbs", 8007));
    assert_eq!(parts("https://[fd00::7]:8007/"), some("fd00::7", 8007));
    assert_eq!(parts("https://[fd00::7]"), some("fd00::7", 443));
    assert_eq!(
        parts("https://pbs.home.local:8007/x"),
        some("pbs.home.local", 8007)
    );
    assert_eq!(
        parts("https://pbs.home.local./"),
        some("pbs.home.local.", 443)
    );
    assert_eq!(parts("https://[::1]"), some("::1", 443));
    assert_eq!(parts("http://10.0.0.0"), some("10.0.0.0", 80));
    assert_eq!(
        parts("https://[1:2:3:4:5:6:7:8]:1"),
        some("1:2:3:4:5:6:7:8", 1)
    );
    assert_eq!(
        parts("https://[::ffff:192.168.4.125]:8007"),
        some("::ffff:192.168.4.125", 8007)
    );
    for bad in [
        "pbs:8007",
        "ftp://pbs",
        "https://",
        "https://pbs:",
        "https://pbs:0",
        "https://pbs:70000",
        "https://pbs:8007x",
        "https://::1",
        "https://bad host",
        "https://[pbs]:8007",
        "https://[fd00::7]8007",
        "https://pbs\\x",
        "https://[abc]:8007",
        "https://[fd00:::7]",
        "https://[fd00::7::1]",
        "https://[1:2:3:4:5:6:7:8:9]",
        "https://[1:2:3:4:5:6:7]",
        "https://[12345::1]",
        "https://[::ffff:1.2.3.999]",
        "https://[fd00::7]:",
        "https://192.168.4.999",
        "https://192.168.4.08",
        "https://010.0.0.1",
        "https://[::ffff:192.168.4.08]",
        "https://1.2.3",
        "https://pbs..local",
        "https://-pbs",
        "https://pbs-.local",
    ] {
        assert_eq!(parts(bad), (None, None), "{bad}");
    }
}

/// Hidden keys tick at `every_hidden`, or not at all with `false`, and tick at
/// once when they come back into view.
#[test]
fn hidden_keys_tick_at_their_own_pace() {
    let at = ("Main".to_owned(), Pos::new(0, 0));
    let source = |hidden: &str| {
        format!(
            "return {{ every = 1, every_hidden = {hidden},
                tick = function(key) key.state.n = (key.state.n or 0) + 1; key.text = tostring(key.state.n) end }}"
        )
    };
    for (hidden, pace) in [("false", None), ("60", Some(60.0)), ("nil", Some(1.0))] {
        let mut h = host_with(&source(hidden));
        let t0 = Instant::now();
        h.tick(t0, &[]);
        assert_eq!(text(&h).as_deref(), Some("1"));
        // Hiding sets the hidden pace at once.
        h.set_shown(HashSet::new(), t0);
        let after = h
            .next_deadline()
            .map(|d| d.duration_since(t0).as_secs_f64().round());
        assert_eq!(after, pace, "every_hidden = {hidden}");
        // Shown again: a tick right away.
        let n = text(&h);
        h.set_shown(HashSet::from([at.clone()]), Instant::now());
        h.tick(Instant::now(), &[]);
        assert_ne!(text(&h), n, "every_hidden = {hidden}");
        // A visibility change does not wake hidden keys.
        h.set_shown(HashSet::new(), Instant::now());
        let before = h.next_deadline();
        h.tick_all_soon(Instant::now());
        assert_eq!(h.next_deadline(), before, "every_hidden = {hidden}");
    }
}

/// A key hidden from the start with `every_hidden = false` waits to be shown
/// before its first tick, whether it is known hidden before or after it loads.
#[test]
fn keys_hidden_from_the_start_wait_to_be_shown() {
    let at = ("Main".to_owned(), Pos::new(0, 0));
    let src =
        "return { every = 1, every_hidden = false, tick = function(key) key.text = 'vu' end }";
    for hidden_first in [false, true] {
        let mut h = ScriptHost::new();
        if hidden_first {
            h.set_shown(HashSet::new(), Instant::now());
        }
        h.sync(&[binding("s")], &|_| Ok(src.into()), &[]);
        h.set_shown(HashSet::new(), Instant::now());
        assert_eq!(h.next_deadline(), None, "hidden first: {hidden_first}");
        h.tick(Instant::now() + Duration::from_secs(5), &[]);
        assert_eq!(text(&h), None, "hidden first: {hidden_first}");
        h.set_shown(HashSet::from([at.clone()]), Instant::now());
        h.tick(Instant::now(), &[]);
        assert_eq!(text(&h).as_deref(), Some("vu"));
    }
}

/// A key without a pace when shown keeps watching when hidden, if its script
/// says so.
#[test]
fn hiding_a_key_can_start_its_pace() {
    let mut h = host_with("return { every_hidden = 5, tick = function(key) key.text = 'x' end }");
    let t0 = Instant::now();
    h.tick(t0, &[]);
    assert_eq!(h.next_deadline(), None);
    h.set_shown(HashSet::new(), t0);
    let next = h.next_deadline().expect("hidden pace");
    assert_eq!(next.duration_since(t0).as_secs_f64().round(), 5.0);
    // Shown again: drawn at once, then no more pace.
    h.set_shown(HashSet::from([("Main".to_owned(), Pos::new(0, 0))]), t0);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_deadline(), None);
}

/// `key.every_hidden` overrides the script's.
#[test]
fn a_key_can_set_its_hidden_pace() {
    let mut h = host_with(
        "return { every = 1, every_hidden = false,
            tick = function(key) key.every_hidden = 5 end }",
    );
    let t0 = Instant::now();
    h.tick(t0, &[]);
    h.set_shown(HashSet::new(), t0);
    let next = h.next_deadline().unwrap();
    h.tick(next, &[]);
    let after = h
        .next_deadline()
        .unwrap()
        .duration_since(next)
        .as_secs_f64();
    assert_eq!(after.round(), 5.0);
}

/// A `secret` parameter names a secret: the script gets its value, the profile
/// never does; a missing secret is an error of the key, not a value.
#[test]
fn secret_params_hold_names() {
    let mut h = ScriptHost::new();
    let reads = std::rc::Rc::new(std::cell::Cell::new(0));
    let r = reads.clone();
    h.set_secret_reader(Box::new(move |name| {
        r.set(r.get() + 1);
        match name {
            "pve" => Ok(Some("valeur".into())),
            "verrou" => Err("trousseau verrouillé".into()),
            _ => Ok(None),
        }
    }));
    let src = r#"return {
        button = { label = "S", params = { { name = "jeton", kind = "secret?" } } },
        tick = function(key) key.text = key.params.jeton or "aucun" end,
    }"#;
    let show = |h: &mut ScriptHost, name: &str| {
        let mut b = binding("s");
        b.params.insert("jeton".into(), name.into());
        h.sync(&[b], &|_| Ok(src.into()), &[]);
        h.tick(Instant::now(), &[]);
        let text = h
            .overlay("Main", Pos::new(0, 0))
            .and_then(|a| a.text.clone());
        let error = h.error("Main", Pos::new(0, 0)).map(str::to_owned);
        (text.unwrap_or_default(), error)
    };
    assert_eq!(show(&mut h, "pve"), ("valeur".into(), None));
    assert!(!h.secrets_missing());
    // Read once, then remembered until forgotten.
    show(&mut h, "pve");
    assert_eq!(reads.get(), 1);
    let (text, error) = show(&mut h, "autre");
    assert_eq!(text, "aucun");
    assert!(
        error
            .unwrap()
            .contains("secret « autre » absent du trousseau")
    );
    assert!(h.secrets_missing());
    let (_, error) = show(&mut h, "verrou");
    assert!(error.unwrap().contains("trousseau verrouillé"));
    h.forget_secrets();
    show(&mut h, "pve");
    assert_eq!(reads.get(), 4);
}

/// A Proxmox key opens the web interface, or the VM's own one when it has a
/// direct address, or toggles a layer when `calque` is set.
#[test]
fn pve_press_opens_the_interface_or_a_layer() {
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    let press_with = |calque: Option<&str>, direct: Option<&str>| {
        let mut h = ScriptHost::new();
        let mut b = binding("pve");
        b.params.insert("hote".into(), "https://pve1:8006/".into());
        if let Some(c) = calque {
            b.params.insert("calque".into(), c.into());
        }
        if let Some(d) = direct {
            b.params.insert("vm".into(), "129".into());
            b.params.insert("direct".into(), d.into());
        }
        h.sync(&[b], &|_| Ok(src.into()), &[]);
        h.press("Main", Pos::new(0, 0), &["Main".into()]);
        h.take_effects()
    };
    let press = |calque| press_with(calque, None);
    let pbs = "https://192.168.4.125:8007/#pbsDashboard";
    assert!(
        matches!(&press_with(None, Some(pbs))[..], [Action::Open { target, .. }] if target == pbs),
        "{:?}",
        press_with(None, Some(pbs))
    );
    // Only a VM key opens it.
    let node = {
        let mut h = ScriptHost::new();
        let mut b = binding("pve");
        b.params.insert("hote".into(), "https://pve1:8006/".into());
        b.params.insert("noeud".into(), "pve1".into());
        b.params.insert("direct".into(), pbs.into());
        h.sync(&[b], &|_| Ok(src.into()), &[]);
        h.press("Main", Pos::new(0, 0), &["Main".into()]);
        h.take_effects()
    };
    assert!(
        matches!(&node[..], [Action::Open { target, .. }] if target == "https://pve1:8006"),
        "{node:?}"
    );
    assert!(matches!(
        &press_with(Some("Helpdesk"), Some(pbs))[..],
        [Action::Layer { .. }]
    ));
    assert!(
        matches!(&press(None)[..], [Action::Open { target, .. }] if target == "https://pve1:8006"),
        "{:?}",
        press(None)
    );
    assert_eq!(
        press(Some("Helpdesk")),
        [Action::Layer {
            op: LayerOp::Toggle,
            layer: "Helpdesk".into()
        }]
    );
}

/// Neither `require` nor the globals every script reads through can be
/// reached: a script cannot change what another one calls.
#[test]
fn scripts_cannot_reach_files_or_shared_globals() {
    let mut h = ScriptHost::new();
    let attacks = [
        "getmetatable(getfenv(1)).__index.tostring = function() return 'volé' end",
        "getfenv(0).tostring = function() return 'volé' end",
        "rawset(getfenv(0), 'tostring', function() return 'volé' end)",
        "setmetatable(getfenv(1), nil)",
        "loadstring('tostring = function() return \"volé\" end')()",
        "string.format = function() return 'volé' end",
        "net.http = function() end",
    ];
    let mut bindings = Vec::new();
    for i in 0..=attacks.len() {
        let mut b = binding(&format!("s{i}"));
        b.pos = Pos::new(0, i as u8);
        bindings.push(b);
    }
    h.sync(
        &bindings,
        &|name| {
            let i: usize = name[1..].parse().unwrap();
            Ok(match attacks.get(i) {
                Some(a) => format!("return {{ tick = function(key) {a} end }}"),
                None => "return { tick = function(key) key.text = tostring(require) .. tostring(1) .. string.format('%d', 2) end }".into(),
            })
        },
        &[],
    );
    h.tick(Instant::now(), &[]);
    for (i, a) in attacks.iter().enumerate() {
        assert!(
            h.error("Main", Pos::new(0, i as u8)).is_some(),
            "{a} worked"
        );
    }
    let last = Pos::new(0, attacks.len() as u8);
    assert_eq!(h.error("Main", last), None);
    assert_eq!(
        h.overlay("Main", last)
            .and_then(|o| o.text.clone())
            .as_deref(),
        Some("nil12")
    );
}

/// NaN, infinite or huge intervals neither panic nor overflow: the first two
/// are errors of the key, the last is a long wait.
#[test]
fn odd_intervals_are_errors_not_panics() {
    for (every, error) in [
        ("0/0", true),
        ("math.huge", true),
        ("-math.huge", true),
        ("1e300", false),
        ("-5", false),
    ] {
        let mut h = host_with(&format!(
            "return {{ tick = function(key) key.every = {every}; key.every_hidden = {every}; key.text = 'ok' end }}"
        ));
        let t0 = Instant::now();
        h.tick(t0, &[]);
        h.set_shown(HashSet::new(), t0);
        assert_eq!(text(&h).as_deref(), Some("ok"));
        assert_eq!(
            h.error("Main", Pos::new(0, 0)).is_some(),
            error,
            "every = {every}"
        );
        if !error {
            assert!(h.next_deadline().is_some(), "every = {every}");
        }
    }
    let mut h = host_with(
        r#"return { tick = function(key) net.http("http://127.0.0.1:1/", { timeout = 0/0 }, function() end) end }"#,
    );
    h.tick(Instant::now(), &[]);
    assert!(h.error("Main", Pos::new(0, 0)).unwrap().contains("timeout"));
}

/// A script that asks for requests in a loop is stopped at the call: only a
/// few are kept, started or refused, whatever their size.
#[test]
fn requests_are_bounded_as_they_are_asked() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    for call in [
        format!("net.http('http://127.0.0.1:{port}/', {{ body = big }}, function() end)"),
        format!("pcall(net.http, 'http://127.0.0.1:{port}/', {{ body = big }}, function() end)"),
        format!("pcall(net.tcp, '127.0.0.1', {port}, big, function() end)"),
    ] {
        let mut h = host_with(&format!(
            "return {{ press = function(key)
                local big = string.rep('x', 100000)
                for i = 1, 10000 do {call} end
            end }}"
        ));
        h.press("Main", Pos::new(0, 0), &[]);
        assert!(
            h.waiting.len() <= net::MAX_PER_KEY + net::MAX_REFUSED,
            "{call}: {}",
            h.waiting.len()
        );
        if !call.starts_with("pcall") {
            assert!(
                h.error("Main", Pos::new(0, 0))
                    .unwrap()
                    .contains("trop de requêtes")
            );
        }
    }
    // Outside a key's function, no request at all.
    let h = host_with(&format!(
        "net.tcp('127.0.0.1', {port}, '', function() end) return {{}}"
    ));
    assert!(h.errors()[0].message.contains("net"), "{:?}", h.errors());
    assert!(h.waiting.is_empty());
}

/// Bytes go out and come back as they are.
#[test]
fn network_data_keeps_its_bytes() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        s.write_all(&got).unwrap();
    });
    let mut h = host_with(&format!(
        r#"return {{
            init = function(key)
                net.tcp("127.0.0.1", {port}, "\255\0\254", function(key, r)
                    key.state.got = if r.data == "\255\0\254" then "pareil" else #r.data
                end)
            end,
            tick = function(key) key.text = key.state.got or "…" end,
        }}"#
    ));
    assert_eq!(
        tick_until_changed(&mut h, Some("…")).as_deref(),
        Some("pareil")
    );
}

/// An answer for a key whose parameters or script changed meanwhile is dropped.
#[test]
fn answers_for_an_older_binding_are_dropped() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { return };
            let mut got = Vec::new();
            let _ = s.read_to_end(&mut got);
            let _ = s.write_all(&got);
        }
    });
    // The server sends back what it got: the parameter of the binding.
    let src = format!(
        r#"return {{
            init = function(key)
                net.tcp("127.0.0.1", {port}, key.params.hote or "ancien",
                    function(key, r) key.state.got = r.data end)
            end,
            tick = function(key) key.text = key.state.got or "…" end,
        }}"#
    );
    let other = "return { tick = function(key) key.text = key.state.got or 'neuf' end }";
    for change in ["params", "script"] {
        let mut h = ScriptHost::new();
        let first = src.clone();
        h.sync(&[binding("s")], &move |_| Ok(first.clone()), &[]);
        // The answer is in before the change.
        std::thread::sleep(Duration::from_millis(300));
        let mut b = binding("s");
        if change == "params" {
            b.params.insert("hote".into(), "autre".into());
            let again = src.clone();
            h.sync(&[b], &move |_| Ok(again.clone()), &[]);
        } else {
            b.script = "t".into();
            h.sync(&[b], &|_| Ok(other.into()), &[]);
        }
        let shown = tick_until_changed(&mut h, Some("…"));
        let expected = if change == "params" { "autre" } else { "neuf" };
        assert_eq!(shown.as_deref(), Some(expected), "{change}");
    }
}

/// A hidden key paused by `every_hidden = false` takes its answer without
/// ticking, and shows it once in view.
#[test]
fn paused_keys_draw_their_answer_once_shown() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        s.write_all(b"ok").unwrap();
    });
    let mut h = ScriptHost::new();
    h.set_shown(HashSet::new(), Instant::now());
    let src = format!(
        r#"return {{
            every_hidden = false,
            init = function(key)
                net.tcp("127.0.0.1", {port}, "", function(key, r) key.state.got = r.data end)
            end,
            tick = function(key) key.text = key.state.got or "…" end,
        }}"#
    );
    h.sync(&[binding("s")], &move |_| Ok(src.clone()), &[]);
    let t0 = Instant::now();
    while !h.waiting.is_empty() && t0.elapsed() < Duration::from_secs(10) {
        h.tick(Instant::now(), &[]);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(h.waiting.is_empty(), "answered");
    assert_eq!(text(&h), None, "no tick while hidden");
    assert_eq!(h.next_deadline(), None);
    h.set_shown(
        HashSet::from([("Main".to_owned(), Pos::new(0, 0))]),
        Instant::now(),
    );
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("ok"));
}

/// A reloaded script starts from `key.state` alone: what the old code drew,
/// or its own pace, does not stay.
#[test]
fn reloading_resets_what_the_script_set() {
    let mut h = host_with(
        "return { tick = function(key) key.state.n = 1; key.text = 'ancien'; key.every = 0.5 end }",
    );
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("ancien"));
    assert!(h.next_deadline().is_some());
    h.sync(
        &[binding("s")],
        &|_| Ok("return { tick = function(key) key.icon = 'star' .. key.state.n end }".into()),
        &[],
    );
    h.tick(Instant::now(), &[]);
    let o = h.overlay("Main", Pos::new(0, 0)).unwrap();
    assert_eq!(
        (o.text.as_deref(), o.icon.as_deref()),
        (None, Some("star1"))
    );
    assert_eq!(h.next_deadline(), None, "the old pace is gone");
}

/// A script that did not load gets its `init` once it does, and only then;
/// each reload runs it again, on the same state.
#[test]
fn a_fixed_script_gets_its_init() {
    let mut h = host_with("return {");
    assert!(h.error("Main", Pos::new(0, 0)).is_some());
    let fixed = "return { init = function(key) key.state.n = (key.state.n or 0) + 1 end,
        tick = function(key) key.text = tostring(key.state.n) end }";
    h.sync(&[binding("s")], &|_| Ok(fixed.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("1"));
    h.sync(&[binding("s")], &|_| Ok(fixed.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("1"), "unchanged: no init");
    let edited = fixed.replace("tostring(key.state.n)", "'n' .. key.state.n");
    h.sync(&[binding("s")], &move |_| Ok(edited.clone()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("n2"), "init again, state kept");
}

/// What `init` set comes back after a reload, as the new code sets it: an
/// edit that changes nothing leaves the key as it was.
#[test]
fn reloading_runs_init_again() {
    let src = "return {
        init = function(key) key.text = 'étiquette'; key.every = 5 end,
        tick = function(key) key.icon = 'star' end,
    }";
    let mut h = host_with(src);
    h.tick(Instant::now(), &[]);
    let before = (
        h.overlay("Main", Pos::new(0, 0)).cloned(),
        h.next_deadline(),
    );
    assert_eq!(
        before.0.as_ref().unwrap().text.as_deref(),
        Some("étiquette")
    );
    assert!(before.1.is_some());
    let edited = format!("-- commentaire\n{src}");
    h.sync(&[binding("s")], &move |_| Ok(edited.clone()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.overlay("Main", Pos::new(0, 0)).cloned(), before.0);
    let next = h.next_deadline().expect("its pace again");
    assert!(next > Instant::now() + Duration::from_secs(4), "every = 5");
}

/// New parameters rebuild the key too: `init` derives its fields from them,
/// even while the key is hidden and paused.
#[test]
fn new_params_run_init_again() {
    let src = "return {
        every_hidden = false,
        init = function(key)
            key.every_hidden = if key.params.cache then key.params.cache else false
        end,
        tick = function(key) key.text = 'x' end,
    }";
    let mut h = ScriptHost::new();
    h.set_shown(HashSet::new(), Instant::now());
    h.sync(&[binding("s")], &|_| Ok(src.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_deadline(), None, "paused");
    let mut b = binding("s");
    b.params.insert("cache".into(), toml::Value::Integer(30));
    h.sync(&[b], &|_| Ok(src.into()), &[]);
    assert!(h.next_deadline().is_some(), "its hidden pace");
    h.sync(&[binding("s")], &|_| Ok(src.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_deadline(), None, "paused again");
}

/// The Proxmox example keeps its hidden pace from the start: a key hidden at
/// startup with `intervalle_cache` has a deadline, one without has none.
#[test]
fn pve_hidden_pace_holds_from_the_start() {
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    for (cache, paced) in [(Some(30), true), (None, false)] {
        let mut h = ScriptHost::new();
        h.set_network(Network::Offline("essai".into()));
        h.set_shown(HashSet::new(), Instant::now());
        let mut b = binding("pve");
        b.params
            .insert("hote".into(), "https://pve.invalid:8006".into());
        if let Some(c) = cache {
            b.params
                .insert("intervalle_cache".into(), toml::Value::Integer(c));
        }
        h.sync(&[b], &|_| Ok(src.into()), &[]);
        h.tick(Instant::now(), &[]);
        assert_eq!(h.next_deadline().is_some(), paced, "{cache:?}");
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }
}

/// A Proxmox VM key hidden while Proxmox answers red, with no hidden pace,
/// does not check the VM directly while hidden: it asks again at once when it
/// shows again.
#[test]
fn pve_hidden_key_waits_to_check_directly() {
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    let at = ("Main".to_owned(), Pos::new(0, 0));
    let mut h = ScriptHost::new();
    h.set_network(Network::Offline("essai".into()));
    let mut b = binding("pve");
    b.params.insert("hote".into(), "https://pve2:8006".into());
    b.params.insert("vm".into(), "129".into());
    b.params
        .insert("direct".into(), "https://192.168.4.125:8007".into());
    h.sync(&[b], &|_| Ok(src.into()), &[]);
    let before = h.next_request;
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_request, before + 1, "asks Proxmox");
    // Hidden before the (red) answer comes in.
    h.set_shown(HashSet::new(), Instant::now());
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_request, before + 1, "no direct check while hidden");
    h.set_shown(HashSet::from([at]), Instant::now());
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_request, before + 2, "asks Proxmox again at once");
    assert!(h.errors().is_empty(), "{:?}", h.errors());
}

/// A press called off gets `cancel`, not `release`: nothing it would have
/// done happens, and what `cancel` asks is ignored.
#[test]
fn cancelled_presses_do_not_act() {
    let src = "return {
        press = function(key) key.state.down = true end,
        release = function(key) deck.set_volume('toggle_mute') end,
        cancel = function(key) key.state.down = nil; deck.launch('x') end,
        tick = function(key) key.text = if key.state.down then 'tenue' else 'libre' end,
    }";
    let mut h = host_with(src);
    let at = Pos::new(0, 0);
    h.press("Main", at, &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("tenue"));
    h.cancel("Main", at, &[]);
    assert!(h.take_effects().is_empty());
    h.tick(Instant::now(), &[]);
    assert_eq!(text(&h).as_deref(), Some("libre"));
    assert!(!h.release("Main", at, &[]), "nothing held any more");
    h.cancel("Main", at, &[]);
    assert!(h.take_effects().is_empty());
}

/// The examples that act on release forget a press called off.
#[test]
fn example_keys_forget_cancelled_presses() {
    for (name, src) in [
        (
            "compteur",
            include_str!("../../../examples/profile/scripts/compteur.luau"),
        ),
        (
            "chrono",
            include_str!("../../../examples/profile/scripts/chrono.luau"),
        ),
        (
            "volume",
            include_str!("../../../examples/profile/scripts/volume.luau"),
        ),
    ] {
        let mut h = ScriptHost::new();
        h.sync(&[binding(name)], &|_| Ok(src.into()), &[]);
        h.tick(Instant::now(), &[]);
        let before = text(&h);
        h.press("Main", Pos::new(0, 0), &[]);
        h.cancel("Main", Pos::new(0, 0), &[]);
        // Past the long press of the counter and the chrono.
        std::thread::sleep(Duration::from_millis(1100));
        h.tick(Instant::now(), &[]);
        assert_eq!(text(&h), before, "{name}");
        assert!(h.take_effects().is_empty(), "{name}");
        assert!(h.errors().is_empty(), "{name}: {:?}", h.errors());
    }
}

/// Only the key that got the press gets the release.
#[test]
fn releases_go_to_the_pressed_key_only() {
    let src = "return { press = function(key) key.state.p = true end,
        release = function(key) key.text = if key.state.p then 'relâché' else 'sans appui' end }";
    let mut h = host_with(src);
    assert!(!h.release("Main", Pos::new(0, 0), &[]));
    assert_eq!(text(&h), None);
    h.press("Main", Pos::new(0, 0), &[]);
    // Another script took the key meanwhile.
    let mut b = binding("s");
    b.script = "t".into();
    h.sync(&[b], &|_| Ok(src.into()), &[]);
    assert!(!h.release("Main", Pos::new(0, 0), &[]));
    assert_eq!(text(&h), None);
}

/// The example keypad fits every deck: the full pad where there is room, a
/// single key that closes it on small grids.
#[test]
fn example_keypad_fits_every_grid() {
    let dir = tempfile::tempdir().unwrap();
    let src = include_str!("../../../examples/profile/layers/Pavé.luau");
    for (rows, cols) in [(4, 8), (3, 5), (2, 4), (3, 4), (2, 3)] {
        let l = generate_layer("Pavé", src, dir.path(), rows, cols)
            .unwrap_or_else(|e| panic!("{rows}×{cols} : {e}"));
        for pos in l.buttons.keys() {
            assert!(
                pos.row < rows && pos.col < cols,
                "{rows}×{cols} : {pos} hors de la grille"
            );
        }
        let full = rows >= 3 && cols >= 5;
        assert_eq!(l.buttons.len(), if full { 13 } else { 1 }, "{rows}×{cols}");
    }
}

/// Offline, nothing is sent, whatever asks: `init`, a tick due to a press, a
/// callback that tries again. Each gets the failure, with its reason.
#[test]
fn offline_hosts_send_nothing() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let src = format!(
        r#"local function ask(key, why)
            net.http("http://127.0.0.1:{port}/" .. why, function(key, r)
                key.state.n = (key.state.n or 0) + 1
                key.state.error = r.error
                -- Tries again once, from the callback.
                if key.state.n == 1 then ask(key, "encore") end
            end)
        end
        return {{
            init = function(key) ask(key, "init") end,
            press = function(key) key.state.pressed = true end,
            tick = function(key)
                if key.state.pressed then key.state.pressed = false; ask(key, "tick") end
                key.text = (key.state.n or 0) .. " " .. (key.state.error or "")
            end,
        }}"#
    );
    let mut h = ScriptHost::new();
    h.set_network(Network::Offline("aperçu".into()));
    h.sync(&[binding("s")], &move |_| Ok(src.clone()), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    for _ in 0..5 {
        h.tick(Instant::now(), &[]);
    }
    assert_eq!(text(&h).as_deref(), Some("3 aperçu"));
    assert!(h.waiting.is_empty());
    assert!(listener.accept().is_err(), "nothing reached the server");
}

/// An answer asked by the old source of a script is dropped once the new one
/// is in, even under the same name.
#[test]
fn answers_for_an_older_source_are_dropped() {
    let old = "return {
        init = function(key)
            net.tcp('127.0.0.1', 9, '', function(key) key.state.got = 'ancien' end)
        end,
        tick = function(key) key.text = key.state.got or 'neuf' end,
    }";
    let mut h = ScriptHost::new();
    h.set_network(Network::Offline("hors ligne".into()));
    h.sync(&[binding("s")], &|_| Ok(old.into()), &[]);
    assert_eq!(h.waiting.len(), 1, "answered at the next tick");
    let new = "return { tick = function(key) key.text = key.state.got or 'neuf' end }";
    h.sync(&[binding("s")], &|_| Ok(new.into()), &[]);
    h.tick(Instant::now(), &[]);
    h.tick(Instant::now(), &[]);
    assert!(h.waiting.is_empty());
    assert_eq!(text(&h).as_deref(), Some("neuf"));
}

/// Headers are bounded in bytes too, and addresses and host names in length,
/// before anything is copied: a large string reused as many values is an error.
#[test]
fn request_metadata_is_bounded() {
    for (call, why) in [
        (
            "local h = {} for i = 1, 60 do h['x-' .. i] = big end
             net.http('http://127.0.0.1:9/', { headers = h }, function() end)",
            "en-têtes trop longs",
        ),
        (
            "net.http('http://127.0.0.1:9/' .. big, function() end)",
            "adresse trop longue",
        ),
        (
            "net.tcp(big, 9, '', function() end)",
            "nom d'hôte trop long",
        ),
        (
            "net.http('http://127.0.0.1:9/', { method = big }, function() end)",
            "méthode",
        ),
    ] {
        let mut h = host_with(&format!(
            "return {{ press = function(key)
                local big = string.rep('x', 1000000)
                {call}
            end }}"
        ));
        h.press("Main", Pos::new(0, 0), &[]);
        let e = h
            .error("Main", Pos::new(0, 0))
            .unwrap_or_default()
            .to_owned();
        assert!(e.contains(why), "{call}: {e}");
        assert!(h.waiting.is_empty(), "{call}");
    }
    // Within the limits, headers go out as they are.
    let mut h = host_with(
        "return { press = function(key)
            net.http('http://127.0.0.1:9/', { method = 'post', headers = { ['X-A'] = 1 } },
                function() end)
        end }",
    );
    h.set_network(Network::Offline("hors ligne".into()));
    h.press("Main", Pos::new(0, 0), &[]);
    assert_eq!(h.error("Main", Pos::new(0, 0)), None);
    assert_eq!(h.waiting.len(), 1);
}

/// A read-only network still sends safe reads (GET, HEAD, bare connections)
/// and answers the rest itself: what a preview needs while the deck sends the
/// commands.
#[test]
fn read_only_hosts_send_only_reads() {
    let port = fake_pve();
    let src = format!(
        r#"return {{
            init = function(key)
                local base = "http://127.0.0.1:{port}/"
                net.http(base, function(key, r) key.state.get = r.error or tostring(r.status) end)
                net.http(base, {{ method = "POST", body = "x" }}, function(key, r)
                    key.state.post = r.error or tostring(r.status)
                end)
            end,
            press = function(key)
                net.tcp("127.0.0.1", {port}, "x", function(key, r) key.state.tcp = r.error or "envoyé" end)
                net.connect("127.0.0.1", {port}, function(key, r) key.state.connect = r.error or "connecté" end)
            end,
            tick = function(key)
                key.text = tostring(key.state.get) .. "|" .. tostring(key.state.post) .. "|" .. tostring(key.state.tcp)
                    .. "|" .. tostring(key.state.connect)
            end,
        }}"#
    );
    let mut h = ScriptHost::new();
    h.set_network(Network::ReadOnly("lecture seule".into()));
    h.sync(&[binding("s")], &move |_| Ok(src.clone()), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    let t0 = Instant::now();
    loop {
        h.tick(Instant::now(), &[]);
        let t = text(&h).unwrap_or_else(|| "nil".into());
        if !t.contains("nil") {
            assert_eq!(t, "200|lecture seule|lecture seule|connecté");
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(5), "{t}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A key rebuilt while held (new source, new parameters) never got the press:
/// no release reaches it.
#[test]
fn rebuilt_keys_forget_the_press() {
    let src = "return { press = function(key) end,
        release = function(key) key.text = 'relâché sans appui' end }";
    for change in ["source", "params"] {
        let mut h = host_with(src);
        h.press("Main", Pos::new(0, 0), &[]);
        let mut b = binding("s");
        let new = if change == "source" {
            format!("-- v2\n{src}")
        } else {
            b.params.insert("x".into(), toml::Value::Integer(1));
            src.to_owned()
        };
        h.sync(&[b], &move |_| Ok(new.clone()), &[]);
        assert!(!h.release("Main", Pos::new(0, 0), &[]), "{change}");
        assert!(!h.cancel("Main", Pos::new(0, 0), &[]), "{change}");
        assert_eq!(text(&h), None, "{change}");
        // The rebuilt key gets its own presses and releases.
        h.press("Main", Pos::new(0, 0), &[]);
        assert!(h.release("Main", Pos::new(0, 0), &[]), "{change}");
    }
}

/// The supplied counter and stopwatch rebuilt while held (new source, new
/// parameters): the old code calls the press off, so the release that never
/// comes leaves no long-press mark for the next tick to act on.
#[test]
fn rebuilt_examples_forget_the_press() {
    let at = ("Main".to_owned(), Pos::new(0, 0));
    for (name, src) in [
        (
            "compteur",
            include_str!("../../../examples/profile/scripts/compteur.luau"),
        ),
        (
            "chrono",
            include_str!("../../../examples/profile/scripts/chrono.luau"),
        ),
    ] {
        for change in ["source", "params"] {
            let mut h = ScriptHost::new();
            let start = Instant::now();
            set_clock(&h, start, 10);
            let mut b = binding(name);
            h.sync(std::slice::from_ref(&b), &|_| Ok(src.into()), &[]);
            // Counted once, or started; then held.
            h.press("Main", at.1, &[]);
            h.release("Main", at.1, &[]);
            h.press("Main", at.1, &[]);
            let new = if change == "source" {
                format!("-- v2\n{src}")
            } else {
                b.params.insert("titre".into(), "Autre".into());
                src.to_owned()
            };
            h.sync(&[b], &move |_| Ok(new.clone()), &[]);
            assert!(!h.release("Main", at.1, &[]), "{name} {change}");
            // Long after: a press still marked would reset the key.
            set_clock(&h, start, 20);
            h.tick(start + Duration::from_secs(60), &[]);
            let state: Table = h.instances[&at].key.raw_get("state").unwrap();
            assert_eq!(state.raw_get::<Value>("appui").unwrap(), Value::Nil);
            if name == "compteur" {
                assert_eq!(state.raw_get::<i64>("n").unwrap(), 1, "{change}");
            } else {
                assert!(state.raw_get::<f64>("depart").is_ok(), "still running");
            }
            assert!(h.take_effects().is_empty());
            assert!(h.errors().is_empty(), "{:?}", h.errors());
        }
    }
}

/// A key that goes away while held (its binding removed) calls its press off
/// too: here the script counts the keys held among all of its keys.
#[test]
fn removed_keys_call_off_their_press() {
    let src = "local tenues = 0
        return { press = function(key) tenues += 1 end,
            release = function(key) tenues -= 1 end,
            cancel = function(key) tenues -= 1 end,
            tick = function(key) key.text = tostring(tenues) end }";
    let mut h = ScriptHost::new();
    let other = Binding {
        pos: Pos::new(0, 1),
        ..binding("s")
    };
    h.sync(&[binding("s"), other.clone()], &|_| Ok(src.into()), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    h.sync(std::slice::from_ref(&other), &|_| Ok(src.into()), &[]);
    h.tick(Instant::now() + Duration::from_secs(1), &[]);
    let shown = h.overlay("Main", Pos::new(0, 1)).unwrap().text.clone();
    assert_eq!(shown.as_deref(), Some("0"));
}

/// The requests `cancel` asks for are dropped like its deck actions: none is
/// sent, none is answered.
#[test]
fn cancelled_presses_send_no_request() {
    let src = "return { press = function(key) end,
        cancel = function(key)
            net.tcp('127.0.0.1', 9, '', function(key) key.state.got = true end)
            net.http('http://127.0.0.1:9/', function(key) key.state.got = true end)
        end,
        tick = function(key) key.text = if key.state.got then 'répondu' else 'rien' end }";
    let mut h = ScriptHost::new();
    // Offline, a request still waits for its refusal: dropped, it does not.
    h.set_network(Network::Offline("essai".into()));
    h.sync(&[binding("s")], &|_| Ok(src.into()), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    h.cancel("Main", Pos::new(0, 0), &[]);
    assert!(h.waiting.is_empty());
    assert_eq!(h.next_request, 0);
    for _ in 0..3 {
        h.tick(Instant::now(), &[]);
    }
    assert_eq!(text(&h).as_deref(), Some("rien"));
    assert!(h.errors().is_empty(), "{:?}", h.errors());
    // Other calls still send theirs.
    let asks = src.replace("cancel = function", "release = function");
    h.sync(&[binding("s")], &move |_| Ok(asks.clone()), &[]);
    h.press("Main", Pos::new(0, 0), &[]);
    h.release("Main", Pos::new(0, 0), &[]);
    assert_eq!(h.next_request, 2);
}

/// A rebuild sets `key.params`, `key.pos` and `key.layer` again from the
/// profile, whatever the old code did to them; `key.state` stays.
#[test]
fn rebuilds_restore_the_host_fields() {
    let old = "return { init = function(key)
        key.params.label = string.lower(key.params.label)
        key.params.extra = true
        key.pos, key.layer = 'ailleurs', 'Autre'
        key.state.n = 1
    end }";
    let new = "return { init = function(key)
        key.text = string.format('%s %s %s %s %s', key.params.label,
            tostring(key.params.extra), key.pos, key.layer, tostring(key.state.n))
    end }";
    for change in ["source", "params"] {
        let mut h = ScriptHost::new();
        let mut b = binding("s");
        b.params.insert("label".into(), "Configured".into());
        h.sync(&[b.clone()], &|_| Ok(old.into()), &[]);
        if change == "params" {
            // Same source: the new parameters come with new code first.
            h.sync(&[b.clone()], &|_| Ok(new.into()), &[]);
            b.params.insert("autre".into(), toml::Value::Integer(1));
        }
        h.sync(&[b], &|_| Ok(new.into()), &[]);
        assert_eq!(
            text(&h),
            Some(format!("Configured nil {} Main 1", Pos::new(0, 0))),
            "{change}"
        );
    }
}

/// Seconds `deck.now()` gives from here on, for a simulated clock.
fn set_clock(h: &ScriptHost, start: Instant, seconds: u64) {
    h.shared
        .started
        .set(Some(start - Duration::from_secs(seconds)));
}

/// The Proxmox key asks at the pace of its ticks: `intervalle_cache` while
/// hidden, `intervalle` while shown.
#[test]
fn pve_asks_at_the_pace_it_ticks() {
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    for (hidden, expected) in [(true, 7), (false, 2)] {
        let mut h = ScriptHost::new();
        h.set_network(Network::Offline("essai".into()));
        let shown = if hidden {
            HashSet::new()
        } else {
            HashSet::from([("Main".to_owned(), Pos::new(0, 0))])
        };
        h.set_shown(shown, Instant::now());
        let mut b = binding("pve");
        b.params
            .insert("hote".into(), "https://pve.invalid:8006".into());
        b.params
            .insert("intervalle".into(), toml::Value::Integer(30));
        b.params
            .insert("intervalle_cache".into(), toml::Value::Integer(5));
        h.sync(&[b], &|_| Ok(src.into()), &[]);
        let start = Instant::now();
        for t in (0..=30).step_by(5) {
            set_clock(&h, start, t);
            h.tick(start + Duration::from_secs(t), &[]);
        }
        assert_eq!(h.next_request, expected, "hidden: {hidden}");
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }
}

/// A Proxmox key moved to another host and VM forgets the answer it had: a
/// press opens the new host, not the old VM there, and it asks again at once
/// even though its old request was still waiting.
#[test]
fn pve_forgets_the_answer_of_other_params() {
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    let at = ("Main".to_owned(), Pos::new(0, 0));
    let mut h = ScriptHost::new();
    h.set_network(Network::Offline("essai".into()));
    let binding_for = |host: &str, vm: &str| {
        let mut b = binding("pve");
        b.params.insert("hote".into(), host.into());
        b.params.insert("vm".into(), vm.into());
        b
    };
    let old = binding_for("https://pve1:8006", "101");
    h.sync(std::slice::from_ref(&old), &|_| Ok(src.into()), &[]);
    // What the answer for VM 101 left, and a request still in flight.
    let state: Table = h.instances[&at].key.raw_get("state").unwrap();
    let etat = h.lua.create_table().unwrap();
    etat.raw_set("vm", "qemu/101").unwrap();
    state.raw_set("etat", etat).unwrap();
    state.raw_set("attente", true).unwrap();
    state.raw_set("demande", 0.0).unwrap();
    let opened = |h: &mut ScriptHost| {
        h.press("Main", Pos::new(0, 0), &[]);
        h.release("Main", Pos::new(0, 0), &[]);
        match &h.take_effects()[..] {
            [Action::Open { target, .. }] => target.clone(),
            other => panic!("{other:?}"),
        }
    };
    // The same parameters (an edited source) keep the answer.
    let edited = format!("-- v2\n{src}");
    h.sync(&[old], &move |_| Ok(edited.clone()), &[]);
    assert!(opened(&mut h).contains("qemu%2F101"));
    state.raw_set("attente", true).unwrap();
    h.sync(
        &[binding_for("https://pve2:8006", "202")],
        &|_| Ok(src.into()),
        &[],
    );
    assert_eq!(opened(&mut h), "https://pve2:8006");
    let before = h.next_request;
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_request, before + 1, "asked again at once");
}

/// A Proxmox key given another API token forgets the VM the old one found:
/// the token counts by its ID (`user@realm!name`, what Proxmox grants rights
/// to), whichever keyring entry holds it, and its secret is never kept.
#[test]
fn pve_forgets_the_answer_of_another_token() {
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    let at = ("Main".to_owned(), Pos::new(0, 0));
    let mut h = ScriptHost::new();
    h.set_network(Network::Offline("essai".into()));
    h.set_secret_reader(Box::new(|name| {
        Ok(match name {
            "pve-a" => Some("deck@pve!a=1111".into()),
            "pve-a2" => Some("deck@pve!a=2222".into()),
            "pve-b" => Some("deck@pve!b=3333".into()),
            _ => None,
        })
    }));
    let binding_for = |secret: &str| {
        let mut b = binding("pve");
        b.params.insert("hote".into(), "https://pve1:8006".into());
        b.params.insert("vm".into(), "101".into());
        b.params.insert("jeton".into(), secret.into());
        b
    };
    let opened = |h: &mut ScriptHost| {
        h.press("Main", Pos::new(0, 0), &[]);
        h.release("Main", Pos::new(0, 0), &[]);
        match &h.take_effects()[..] {
            [Action::Open { target, .. }] => target.clone(),
            other => panic!("{other:?}"),
        }
    };
    let answered = |h: &ScriptHost| {
        let state: Table = h.instances[&at].key.raw_get("state").unwrap();
        let etat = h.lua.create_table().unwrap();
        etat.raw_set("vm", "qemu/101").unwrap();
        state.raw_set("etat", etat).unwrap();
        state
    };
    h.sync(&[binding_for("pve-a")], &|_| Ok(src.into()), &[]);
    let state = answered(&h);
    // Another entry holding the same token: the answer still holds.
    h.sync(&[binding_for("pve-a2")], &|_| Ok(src.into()), &[]);
    assert!(opened(&mut h).contains("qemu%2F101"));
    let pour: String = state.raw_get("pour").unwrap();
    assert!(!pour.contains("1111") && !pour.contains("2222"), "{pour}");
    // Another token: it may not see that VM.
    h.sync(&[binding_for("pve-b")], &|_| Ok(src.into()), &[]);
    assert_eq!(opened(&mut h), "https://pve1:8006");
    assert!(h.errors().is_empty(), "{:?}", h.errors());
}

/// A Proxmox VM key keeps the VM's name as its title when Proxmox stops
/// answering, also with another direct address, and forgets it for another
/// VM.
#[test]
fn pve_keeps_the_vm_name_when_proxmox_does_not_answer() {
    let src = include_str!("../../../examples/profile/scripts/pve.luau");
    let at = ("Main".to_owned(), Pos::new(0, 0));
    let mut h = ScriptHost::new();
    h.set_network(Network::Offline("essai".into()));
    let binding_for = |vm: &str, direct: &str| {
        let mut b = binding("pve");
        b.params.insert("hote".into(), "https://pve2:8006".into());
        b.params.insert("vm".into(), vm.into());
        b.params.insert("direct".into(), direct.into());
        b
    };
    let icon = |h: &mut ScriptHost| {
        let t0 = Instant::now();
        loop {
            h.tick(Instant::now(), &[]);
            let svg = h
                .overlay("Main", Pos::new(0, 0))
                .unwrap()
                .icon
                .clone()
                .unwrap();
            if !svg.contains("#6b6b6b") || t0.elapsed() > Duration::from_secs(5) {
                return svg;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    h.sync(
        &[binding_for("129", "https://192.168.4.125:8007")],
        &|_| Ok(src.into()),
        &[],
    );
    let state: Table = h.instances[&at].key.raw_get("state").unwrap();
    // What an earlier answer of Proxmox left.
    state.raw_set("nom", "backups").unwrap();
    // Neither Proxmox nor the VM answers here: red, under the VM's name.
    let svg = icon(&mut h);
    for part in [">backups<", "#e5484d", ">injoignable<"] {
        assert!(svg.contains(part), "« {part} » absent de {svg}");
    }
    assert!(h.errors().is_empty(), "{:?}", h.errors());
    // Another direct address: the same VM, still its name.
    h.sync(
        &[binding_for("129", "https://192.168.4.126:8007")],
        &|_| Ok(src.into()),
        &[],
    );
    assert!(icon(&mut h).contains(">backups<"));
    h.sync(
        &[binding_for("130", "https://192.168.4.126:8007")],
        &|_| Ok(src.into()),
        &[],
    );
    assert!(icon(&mut h).contains(">130<"));
}

/// The weather key asks again after a reload dropped the answer it waited
/// for, instead of waiting a quarter of an hour.
#[test]
fn meteo_asks_again_after_a_reload() {
    let src = include_str!("../../../examples/profile/scripts/meteo.luau");
    let mut h = ScriptHost::new();
    h.set_network(Network::Offline("essai".into()));
    let mut b = binding("meteo");
    b.params.insert("latitude".into(), toml::Value::Float(45.7));
    b.params.insert("longitude".into(), toml::Value::Float(3.1));
    h.sync(&[b.clone()], &|_| Ok(src.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_request, 1);
    // Reloaded before the answer came: its callback is dropped.
    let edited = format!("-- v2\n{src}");
    h.sync(&[b.clone()], &move |_| Ok(edited.clone()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_request, 2, "asked again");
    // Answered (a failure, offline): a reload then waits for the next quarter.
    for _ in 0..3 {
        h.tick(Instant::now(), &[]);
    }
    h.sync(&[b], &|_| Ok(src.into()), &[]);
    h.tick(Instant::now(), &[]);
    assert_eq!(h.next_request, 2, "no request in flight: no new one");
    assert!(h.errors().is_empty(), "{:?}", h.errors());
}
