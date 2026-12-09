//! Scripted keys, in Luau.
//!
//! A script is a file `scripts/<name>.luau` returning a table:
//!
//! ```lua
//! return {
//!     every = 1,                        -- seconds between two `tick` calls
//!     init = function(key) end,         -- once, when the key is created
//!     tick = function(key, dt) end,     -- draws the key: after init, press,
//!                                       -- release, a layer change, and every
//!                                       -- `every` seconds
//!     press = function(key) end,
//!     release = function(key) end,
//! }
//! ```
//!
//! Each button using the script gets its own `key` table. The script sets its
//! appearance (`key.text`, `key.icon`, `key.background`…), keeps its data in
//! `key.state` (kept when the script is edited) and reads `key.params` from the
//! profile. The `deck` table changes layers and launches programs.
//!
//! Every call runs under a time budget and the whole VM under a memory limit: a
//! faulty script marks its key in error, it never blocks the deck.

mod generate;
mod types;

pub use generate::generate_layer;
pub use types::{ButtonType, ParamKind, ParamSpec};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use deckoder_model::{
    Action, Appearance, AudioDevice, Color, LaunchMode, LayerOp, Pos, SCRIPT_EXT, SCRIPTS_DIR,
    TextPosition, VolumeChange, WindowInfo,
};
use mlua::{Function, Lua, LuaSerdeExt, Table, Value, VmState};

/// Longest a single script call may run.
pub const CALL_BUDGET: Duration = Duration::from_millis(250);
/// Memory of the whole Luau VM.
const MEMORY_LIMIT: usize = 64 << 20;
/// Shortest interval between two ticks of a key.
const MIN_EVERY: f64 = 0.02;
/// Lines of `print` output kept for the editor.
const LOG_LINES: usize = 200;

/// A button that uses a script.
#[derive(Clone, Debug, PartialEq)]
pub struct Binding {
    pub layer: String,
    pub pos: Pos,
    pub script: String,
    pub params: BTreeMap<String, toml::Value>,
}

/// A problem shown to the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptError {
    pub script: String,
    /// The key whose call failed; `None` when the script itself does not load.
    pub key: Option<(String, Pos)>,
    pub message: String,
}

/// State the `deck` functions share with the host.
#[derive(Default)]
struct Shared {
    /// Actions asked for during the current call.
    effects: RefCell<Vec<Action>>,
    /// Visible layers, as of the start of the current call.
    visible: RefCell<Vec<String>>,
    /// When the current call must stop.
    deadline: Cell<Option<Instant>>,
    /// Script of the current call, for `print`.
    current: RefCell<String>,
    log: RefCell<VecDeque<String>>,
    started: Cell<Option<Instant>>,
    /// The window that has the focus.
    window: RefCell<Option<WindowInfo>>,
    volume: RefCell<Option<VolumeQuery>>,
}

/// Reads the volume (level, muted) of a device, for `deck.volume`.
pub type VolumeQuery = Box<dyn Fn(AudioDevice) -> Option<(f32, bool)>>;

struct Module {
    source: String,
    /// The table the script returned, or why there is none.
    table: Result<Table, String>,
    /// The button type the script declares.
    button: Option<ButtonType>,
}

struct Instance {
    script: String,
    /// The button's own parameters.
    params: BTreeMap<String, toml::Value>,
    /// What `key.params` holds: the button's parameters and the type's defaults.
    effective: BTreeMap<String, toml::Value>,
    key: Table,
    overlay: Appearance,
    /// Last failure of each function (`key` for an invalid appearance field). An
    /// error stays until the same function succeeds.
    errors: BTreeMap<String, String>,
    last_tick: Instant,
    next_tick: Option<Instant>,
}

pub struct ScriptHost {
    lua: Lua,
    shared: Rc<Shared>,
    modules: HashMap<String, Module>,
    instances: BTreeMap<(String, Pos), Instance>,
    /// Bumped when an overlay or an error changes.
    generation: u64,
}

impl ScriptHost {
    pub fn new() -> Self {
        let lua = Lua::new();
        let shared = Rc::new(Shared::default());
        shared.started.set(Some(Instant::now()));
        install_api(&lua, &shared).expect("the deck API installs");
        let _ = lua.set_memory_limit(MEMORY_LIMIT);
        let s = shared.clone();
        lua.set_interrupt(move |_| match s.deadline.get() {
            Some(d) if Instant::now() > d => Err(mlua::Error::RuntimeError(format!(
                "script interrompu : plus de {} ms sans rendre la main",
                CALL_BUDGET.as_millis()
            ))),
            _ => Ok(VmState::Continue),
        });
        lua.sandbox(true).expect("Luau sandbox");
        Self {
            lua,
            shared,
            modules: HashMap::new(),
            instances: BTreeMap::new(),
            generation: 0,
        }
    }

    /// Brings the scripts and keys in line with `bindings`. `read` gives the source
    /// of a script by name. A script whose source changed is reloaded; its keys keep
    /// their `state`. New keys run `init` and tick at once.
    pub fn sync(
        &mut self,
        bindings: &[Binding],
        read: &dyn Fn(&str) -> Result<String, String>,
        visible: &[String],
    ) {
        let now = Instant::now();
        let mut reloaded = Vec::new();
        let mut used: Vec<&str> = bindings.iter().map(|b| b.script.as_str()).collect();
        used.sort();
        used.dedup();
        self.modules.retain(|name, _| used.contains(&name.as_str()));
        for name in used {
            let source = read(name);
            let current = self.modules.get(name);
            let unchanged = match (&source, current) {
                (Ok(s), Some(m)) => *s == m.source,
                (Err(e), Some(m)) => m.source.is_empty() && m.table.as_ref().err() == Some(e),
                (_, None) => false,
            };
            if unchanged {
                continue;
            }
            let module = match source {
                Ok(src) => {
                    let (table, button) = match self.compile(name, &src) {
                        Ok(t) => match types::read(&self.lua, &t) {
                            Ok(b) => (Ok(t), b),
                            Err(e) => (
                                Err(format!("{SCRIPTS_DIR}/{name}.{SCRIPT_EXT} : {e}")),
                                None,
                            ),
                        },
                        Err(e) => (Err(e), None),
                    };
                    Module {
                        source: src,
                        table,
                        button,
                    }
                }
                Err(e) => Module {
                    source: String::new(),
                    table: Err(e),
                    button: None,
                },
            };
            if let Err(e) = &module.table {
                tracing::warn!("{e}");
            }
            self.modules.insert(name.to_owned(), module);
            reloaded.push(name.to_owned());
            self.generation += 1;
        }

        let wanted: HashMap<(String, Pos), &Binding> = bindings
            .iter()
            .map(|b| ((b.layer.clone(), b.pos), b))
            .collect();
        let before = self.instances.len();
        self.instances
            .retain(|k, i| wanted.get(k).is_some_and(|b| b.script == i.script));
        if self.instances.len() != before {
            self.generation += 1;
        }
        *self.shared.visible.borrow_mut() = visible.to_vec();
        for (k, b) in wanted {
            let (effective, missing) = self.complete(&b.script, &b.params);
            match self.instances.get_mut(&k) {
                Some(inst) => {
                    inst.params = b.params.clone();
                    if reloaded.contains(&inst.script) {
                        inst.errors.clear();
                        inst.next_tick = Some(now);
                    }
                    if inst.effective != effective {
                        if let Ok(p) = self.lua.to_value(&effective) {
                            let _ = inst.key.raw_set("params", p);
                        }
                        inst.effective = effective;
                        inst.next_tick = Some(now);
                    }
                    if set_missing(inst, missing) {
                        self.generation += 1;
                    }
                }
                None => {
                    let Ok(key) = self.new_key(b, &effective) else {
                        continue;
                    };
                    let mut inst = Instance {
                        script: b.script.clone(),
                        params: b.params.clone(),
                        effective,
                        key,
                        overlay: Appearance::default(),
                        errors: BTreeMap::new(),
                        last_tick: now,
                        next_tick: Some(now),
                    };
                    set_missing(&mut inst, missing);
                    self.call(&mut inst, "init", None);
                    self.instances.insert(k, inst);
                    self.generation += 1;
                }
            }
        }
    }

    /// Runs the ticks that are due. Returns whether a key changed.
    pub fn tick(&mut self, now: Instant, visible: &[String]) -> bool {
        let generation = self.generation;
        *self.shared.visible.borrow_mut() = visible.to_vec();
        let due: Vec<(String, Pos)> = self
            .instances
            .iter()
            .filter(|(_, i)| i.next_tick.is_some_and(|t| t <= now))
            .map(|(k, _)| k.clone())
            .collect();
        for k in due {
            let mut inst = self.instances.remove(&k).expect("listed above");
            let dt = now.duration_since(inst.last_tick).as_secs_f64();
            inst.last_tick = now;
            self.call(&mut inst, "tick", Some(dt));
            self.instances.insert(k, inst);
        }
        self.generation != generation
    }

    /// The key at `pos` of `layer` was pressed.
    pub fn press(&mut self, layer: &str, pos: Pos, visible: &[String]) -> bool {
        self.event(layer, pos, "press", visible)
    }

    pub fn release(&mut self, layer: &str, pos: Pos, visible: &[String]) -> bool {
        self.event(layer, pos, "release", visible)
    }

    fn event(&mut self, layer: &str, pos: Pos, name: &str, visible: &[String]) -> bool {
        let k = (layer.to_owned(), pos);
        let Some(mut inst) = self.instances.remove(&k) else {
            return false;
        };
        *self.shared.visible.borrow_mut() = visible.to_vec();
        let generation = self.generation;
        self.call(&mut inst, name, None);
        self.instances.insert(k, inst);
        self.generation != generation
    }

    /// Actions the scripts asked for since the last call.
    pub fn take_effects(&self) -> Vec<Action> {
        std::mem::take(&mut self.shared.effects.borrow_mut())
    }

    /// What the script sets on top of the button's appearance.
    pub fn overlay(&self, layer: &str, pos: Pos) -> Option<&Appearance> {
        self.instances
            .get(&(layer.to_owned(), pos))
            .map(|i| &i.overlay)
    }

    /// Why the key at `pos` of `layer` is in error.
    pub fn error(&self, layer: &str, pos: Pos) -> Option<&str> {
        let inst = self.instances.get(&(layer.to_owned(), pos))?;
        match &self.modules.get(&inst.script)?.table {
            Err(e) => Some(e),
            Ok(_) => inst.errors.values().next().map(String::as_str),
        }
    }

    /// Every current problem, scripts that do not load first.
    pub fn errors(&self) -> Vec<ScriptError> {
        let mut out: Vec<ScriptError> = self
            .modules
            .iter()
            .filter_map(|(name, m)| {
                Some(ScriptError {
                    script: name.clone(),
                    key: None,
                    message: m.table.as_ref().err()?.clone(),
                })
            })
            .collect();
        out.sort_by(|a, b| a.script.cmp(&b.script));
        for ((layer, pos), inst) in &self.instances {
            if let Some(e) = inst.errors.values().next() {
                out.push(ScriptError {
                    script: inst.script.clone(),
                    key: Some((layer.clone(), *pos)),
                    message: e.clone(),
                });
            }
        }
        out
    }

    /// Makes every key tick at the next [`ScriptHost::tick`], e.g. because the
    /// visible layers changed.
    pub fn tick_all_soon(&mut self, now: Instant) {
        for i in self.instances.values_mut() {
            if i.next_tick.is_none_or(|t| t > now) {
                let has_tick = self
                    .modules
                    .get(&i.script)
                    .and_then(|m| m.table.as_ref().ok())
                    .is_some_and(|t| matches!(t.raw_get::<Value>("tick"), Ok(Value::Function(_))));
                if has_tick {
                    i.next_tick = Some(now);
                }
            }
        }
    }

    /// The window that now has the focus, for `deck.window()`.
    pub fn set_window(&self, w: Option<WindowInfo>) {
        *self.shared.window.borrow_mut() = w;
    }

    /// How `deck.volume()` reads the volume.
    pub fn set_volume_query(&self, q: VolumeQuery) {
        *self.shared.volume.borrow_mut() = Some(q);
    }

    /// When the next tick is due.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.instances.values().filter_map(|i| i.next_tick).min()
    }

    /// Recent `print` output, oldest first.
    pub fn log(&self) -> Vec<String> {
        self.shared.log.borrow().iter().cloned().collect()
    }

    pub fn clear_log(&self) {
        self.shared.log.borrow_mut().clear();
    }

    fn compile(&self, name: &str, source: &str) -> Result<Table, String> {
        let env = self.lua.create_table().map_err(|e| e.to_string())?;
        let meta = self.lua.create_table().map_err(|e| e.to_string())?;
        meta.raw_set("__index", self.lua.globals())
            .map_err(|e| e.to_string())?;
        env.set_metatable(Some(meta)).map_err(|e| e.to_string())?;
        *self.shared.current.borrow_mut() = name.to_owned();
        self.shared.deadline.set(Some(Instant::now() + CALL_BUDGET));
        let value = self
            .lua
            .load(source)
            .set_name(format!("@{SCRIPTS_DIR}/{name}.{SCRIPT_EXT}"))
            .set_environment(env)
            .eval::<Value>();
        self.shared.deadline.set(None);
        match value {
            Ok(Value::Table(t)) => Ok(t),
            Ok(other) => Err(format!(
                "{SCRIPTS_DIR}/{name}.{SCRIPT_EXT} : le script doit se terminer par « return {{ … }} » (il renvoie {})",
                other.type_name()
            )),
            Err(e) => Err(short_error(&e)),
        }
    }

    /// The button type `script` declares, once the script is loaded.
    pub fn button_type(&self, script: &str) -> Option<&ButtonType> {
        self.modules.get(script)?.button.as_ref()
    }

    /// Parameters with the type's defaults, and the required ones missing.
    fn complete(
        &self,
        script: &str,
        params: &BTreeMap<String, toml::Value>,
    ) -> (BTreeMap<String, toml::Value>, Vec<String>) {
        match self.button_type(script) {
            Some(t) => t.complete(params),
            None => (params.clone(), Vec::new()),
        }
    }

    fn new_key(&self, b: &Binding, params: &BTreeMap<String, toml::Value>) -> mlua::Result<Table> {
        let key = self.lua.create_table()?;
        key.raw_set("state", self.lua.create_table()?)?;
        key.raw_set("params", self.lua.to_value(params)?)?;
        key.raw_set("pos", b.pos.to_string())?;
        key.raw_set("layer", b.layer.as_str())?;
        Ok(key)
    }

    /// Calls `name` of the instance's script, if it has one, then reads back the
    /// key. `tick` also reschedules the next tick.
    fn call(&mut self, inst: &mut Instance, name: &str, dt: Option<f64>) {
        let Some(Ok(module)) = self.modules.get(&inst.script).map(|m| &m.table) else {
            inst.next_tick = None;
            return;
        };
        let module = module.clone();
        let func: Option<Function> = module.raw_get(name).ok().flatten_function();
        let mut error = None;
        if let Some(f) = func {
            *self.shared.current.borrow_mut() = inst.script.clone();
            self.shared.deadline.set(Some(Instant::now() + CALL_BUDGET));
            let r = match dt {
                Some(dt) => f.call::<()>((inst.key.clone(), dt)),
                None => f.call::<()>(inst.key.clone()),
            };
            self.shared.deadline.set(None);
            if let Err(e) = r {
                error = Some(short_error(&e));
            }
        }
        let (overlay, bad_field) = read_overlay(&inst.key);
        let before = inst.errors.clone();
        for (slot, e) in [(name, error), ("key", bad_field)] {
            match e {
                Some(e) => {
                    if before.get(slot) != Some(&e) {
                        tracing::warn!(
                            "touche {} du calque « {} » : {e}",
                            inst.key_pos(),
                            inst.key_layer()
                        );
                    }
                    inst.errors.insert(slot.to_owned(), e);
                }
                None => {
                    inst.errors.remove(slot);
                }
            }
        }
        if overlay != inst.overlay || inst.errors != before {
            self.generation += 1;
        }
        inst.overlay = overlay;
        // Scheduling: `tick` draws the key. It runs right after `init`, `press` and
        // `release`, then every `every` seconds if the script sets it.
        let has_tick = matches!(module.raw_get::<Value>("tick"), Ok(Value::Function(_)));
        let every = inst
            .key
            .raw_get::<Option<f64>>("every")
            .ok()
            .flatten()
            .or_else(|| module.raw_get::<Option<f64>>("every").ok().flatten())
            .map(|s| Duration::from_secs_f64(s.max(MIN_EVERY)));
        let now = Instant::now();
        inst.next_tick = match (has_tick, name, every) {
            (false, ..) => None,
            (true, "tick", Some(e)) => Some((inst.last_tick + e).max(now)),
            (true, "tick", None) => None,
            (true, ..) => Some(now),
        };
    }
}

/// Records the required parameters a key misses as its `params` error. Returns
/// whether that changed.
fn set_missing(inst: &mut Instance, missing: Vec<String>) -> bool {
    let error = match missing.as_slice() {
        [] => None,
        [one] => Some(format!("paramètre « {one} » manquant")),
        many => Some(format!("paramètres manquants : {}", many.join(", "))),
    };
    let before = inst.errors.get("params").cloned();
    match &error {
        Some(e) => {
            inst.errors.insert("params".into(), e.clone());
        }
        None => {
            inst.errors.remove("params");
        }
    }
    before != error
}

/// The button type a script declares, without running anything but its top
/// level: for the editor's palette.
pub fn describe(name: &str, source: &str) -> Result<Option<ButtonType>, String> {
    let host = ScriptHost::new();
    let table = host.compile(name, source)?;
    types::read(&host.lua, &table).map_err(|e| format!("{SCRIPTS_DIR}/{name}.{SCRIPT_EXT} : {e}"))
}

impl Default for ScriptHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Instance {
    fn key_pos(&self) -> String {
        self.key.raw_get::<String>("pos").unwrap_or_default()
    }
    fn key_layer(&self) -> String {
        self.key.raw_get::<String>("layer").unwrap_or_default()
    }
}

trait FlattenFunction {
    fn flatten_function(self) -> Option<Function>;
}

impl FlattenFunction for Option<Value> {
    fn flatten_function(self) -> Option<Function> {
        match self {
            Some(Value::Function(f)) => Some(f),
            _ => None,
        }
    }
}

/// The `deck` table and `print`.
fn install_api(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    let deck = lua.create_table()?;
    for (name, op) in [
        ("show", LayerOp::Show),
        ("hide", LayerOp::Hide),
        ("toggle", LayerOp::Toggle),
    ] {
        let s = shared.clone();
        deck.raw_set(
            name,
            lua.create_function(move |_, layer: String| {
                s.effects.borrow_mut().push(Action::Layer { op, layer });
                Ok(())
            })?,
        )?;
    }
    let s = shared.clone();
    deck.raw_set(
        "back_to",
        lua.create_function(move |_, (layer, included): (String, Option<bool>)| {
            s.effects.borrow_mut().push(Action::UnstackTo {
                layer,
                included: included.unwrap_or(false),
            });
            Ok(())
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "visible",
        lua.create_function(move |_, layer: String| Ok(s.visible.borrow().contains(&layer)))?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "launch",
        lua.create_function(move |_, (program, args): (String, Option<Vec<String>>)| {
            s.effects.borrow_mut().push(Action::Launch {
                program,
                args: args.unwrap_or_default(),
                mode: LaunchMode::Multiple,
                working_dir: None,
            });
            Ok(())
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "open",
        lua.create_function(move |_, target: String| {
            s.effects.borrow_mut().push(Action::Open { target });
            Ok(())
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "now",
        lua.create_function(move |_, ()| {
            Ok(s.started.get().map_or(0.0, |t| t.elapsed().as_secs_f64()))
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "keys",
        lua.create_function(move |_, keys: String| {
            s.effects.borrow_mut().push(Action::Keys { keys });
            Ok(())
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "type",
        lua.create_function(move |_, text: String| {
            s.effects.borrow_mut().push(Action::Type { text });
            Ok(())
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "set_volume",
        lua.create_function(move |_, (change, device): (String, Option<String>)| {
            let change: VolumeChange =
                change
                    .parse()
                    .map_err(|e: deckoder_model::ParseVolumeError| {
                        mlua::Error::RuntimeError(e.to_string())
                    })?;
            let device = audio_device(device.as_deref())?;
            s.effects
                .borrow_mut()
                .push(Action::Volume { device, change });
            Ok(())
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "volume",
        lua.create_function(move |_, device: Option<String>| {
            let device = audio_device(device.as_deref())?;
            let q = s.volume.borrow();
            Ok(match q.as_ref().and_then(|q| q(device)) {
                Some((level, muted)) => (Some(level), Some(muted)),
                None => (None, None),
            })
        })?,
    )?;
    let s = shared.clone();
    deck.raw_set(
        "window",
        lua.create_function(move |lua, ()| {
            let Some(w) = s.window.borrow().clone() else {
                return Ok(Value::Nil);
            };
            let t = lua.create_table()?;
            t.raw_set("class", w.class)?;
            t.raw_set("desktop_file", w.desktop_file)?;
            t.raw_set("title", w.title)?;
            t.raw_set("pid", w.pid)?;
            Ok(Value::Table(t))
        })?,
    )?;
    deck.set_readonly(true);
    lua.globals().raw_set("deck", deck)?;

    let s = shared.clone();
    lua.globals().raw_set(
        "print",
        lua.create_function(move |lua, args: mlua::MultiValue| {
            let mut parts = Vec::new();
            for v in args {
                parts.push(match lua.coerce_string(v.clone()) {
                    Ok(Some(s)) => s.to_string_lossy(),
                    _ => format!("{v:?}"),
                });
            }
            let line = format!("[{}] {}", s.current.borrow(), parts.join("\t"));
            tracing::info!("{line}");
            let mut log = s.log.borrow_mut();
            if log.len() == LOG_LINES {
                log.pop_front();
            }
            log.push_back(line);
            Ok(())
        })?,
    )?;
    Ok(())
}

fn audio_device(name: Option<&str>) -> mlua::Result<AudioDevice> {
    match name.unwrap_or("output") {
        "output" => Ok(AudioDevice::Output),
        "input" => Ok(AudioDevice::Input),
        other => Err(mlua::Error::RuntimeError(format!(
            "périphérique « {other} » : \"output\" ou \"input\" attendu"
        ))),
    }
}

/// The appearance fields of `key`; an invalid value is reported, not applied.
fn read_overlay(key: &Table) -> (Appearance, Option<String>) {
    let mut a = Appearance::default();
    let mut error = None;
    let get = |field: &str| key.raw_get::<Value>(field).unwrap_or(Value::Nil);

    match get("text") {
        Value::Nil => {}
        Value::String(s) => a.text = Some(s.to_string_lossy()),
        Value::Integer(n) => a.text = Some(n.to_string()),
        Value::Number(n) => a.text = Some(n.to_string()),
        v => bad(&mut error, "text", &v, "un texte"),
    }
    match get("icon") {
        Value::Nil => {}
        Value::String(s) => a.icon = Some(s.to_string_lossy()),
        v => bad(&mut error, "icon", &v, "un nom d'icône ou un chemin"),
    }
    for (field, slot) in [
        ("background", &mut a.background),
        ("text_color", &mut a.text_color),
    ] {
        match get(field) {
            Value::Nil => {}
            Value::String(s) => match s.to_string_lossy().parse::<Color>() {
                Ok(c) => *slot = Some(c),
                Err(e) => {
                    error.get_or_insert(format!("key.{field} : {e}"));
                }
            },
            v => bad(&mut error, field, &v, "une couleur \"#rrggbb\""),
        }
    }
    for (field, slot) in [
        ("icon_scale", &mut a.icon_scale),
        ("text_size", &mut a.text_size),
    ] {
        match get(field) {
            Value::Nil => {}
            Value::Integer(n) => *slot = Some(n as f32),
            Value::Number(n) => *slot = Some(n as f32),
            v => bad(&mut error, field, &v, "un nombre"),
        }
    }
    match get("bold") {
        Value::Nil => {}
        Value::Boolean(b) => a.bold = Some(b),
        v => bad(&mut error, "bold", &v, "un booléen"),
    }
    match get("text_position") {
        Value::Nil => {}
        Value::String(s) => match s.to_string_lossy().as_str() {
            "top" => a.text_position = Some(TextPosition::Top),
            "center" => a.text_position = Some(TextPosition::Center),
            "bottom" => a.text_position = Some(TextPosition::Bottom),
            other => {
                error.get_or_insert(format!(
                    "key.text_position : « {other} » ; top, center ou bottom attendu"
                ));
            }
        },
        v => bad(&mut error, "text_position", &v, "top, center ou bottom"),
    }
    (a, error)
}

fn bad(error: &mut Option<String>, field: &str, v: &Value, expected: &str) {
    error.get_or_insert(format!(
        "key.{field} : {expected} attendu, reçu {}",
        v.type_name()
    ));
}

/// The message of a Luau error, without the Rust-side wrapping and traceback.
fn short_error(e: &mlua::Error) -> String {
    match e {
        mlua::Error::CallbackError { cause, .. } => short_error(cause),
        // Luau appends the traceback to the message; the line is already in it.
        mlua::Error::RuntimeError(m) => {
            m.split("\nstack traceback:").next().unwrap_or(m).to_owned()
        }
        mlua::Error::SyntaxError { message, .. } => message.clone(),
        mlua::Error::MemoryError(m) => format!("mémoire épuisée : {m}"),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests;
