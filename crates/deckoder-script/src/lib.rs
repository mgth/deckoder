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

pub mod favicon;
mod generate;
mod net;
mod types;

pub use generate::generate_layer;
pub use types::{ButtonType, ParamKind, ParamSpec};

/// Type definitions of the scripting API for luau-lsp (`deckoderd luau-defs`).
pub const LUAU_DEFINITIONS: &str = include_str!("../../../assets/deckoder.d.luau");

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use deckoder_model::{
    Action, AppCommand, AppContext, Appearance, AudioDevice, Color, FocusedApp, LaunchMode,
    LayerOp, Pos, SCRIPT_EXT, SCRIPTS_DIR, TextPosition, VolumeChange, WindowInfo,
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
/// How often answers to network requests are looked for.
const NET_POLL: Duration = Duration::from_millis(50);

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
    /// The connected application that has the focus, and its commands.
    app: RefCell<Option<(FocusedApp, Vec<AppCommand>)>>,
    volume: RefCell<Option<VolumeQuery>>,
    /// Network requests asked for during the current call, with their callback.
    requests: RefCell<Vec<(net::Job, Function)>>,
}

/// Reads the volume (level, muted) of a device, for `deck.volume`.
/// Reads a secret of the keyring by name: `None` if there is none.
pub type SecretReader = Box<dyn Fn(&str) -> Result<Option<String>, String>>;

pub type VolumeQuery = Box<dyn Fn(AudioDevice) -> Option<(f32, bool)>>;

struct Module {
    source: String,
    /// The table the script returned, or why there is none.
    table: Result<Table, String>,
    /// The button type the script declares.
    button: Option<ButtonType>,
}

impl Module {
    fn has_tick(&self) -> bool {
        self.table
            .as_ref()
            .is_ok_and(|t| matches!(t.raw_get::<Value>("tick"), Ok(Value::Function(_))))
    }
}

/// An interval in seconds set on the key or else on the script: `None` when
/// neither sets it, `Some(None)` for `false` (never).
fn interval(key: &Table, module: &Table, field: &str) -> Option<Option<f64>> {
    let read = |t: &Table| match t.raw_get::<Value>(field) {
        Ok(Value::Number(n)) => Some(Some(n)),
        Ok(Value::Integer(n)) => Some(Some(n as f64)),
        Ok(Value::Boolean(false)) => Some(None),
        _ => None,
    };
    read(key).or_else(|| read(module))
}

struct Instance {
    /// Layer and position of the key.
    at: (String, Pos),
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
    net: net::Net,
    /// Requests in flight: the key that made them and its callback.
    waiting: HashMap<u64, ((String, Pos), Function)>,
    next_request: u64,
    /// Keys on the deck's screen; `None` until told, when all count as shown.
    shown: Option<HashSet<(String, Pos)>>,
    secret_reader: Option<SecretReader>,
    /// Secrets found, by name.
    secrets: HashMap<String, String>,
    /// Whether a key lacks a secret at the last [`ScriptHost::sync`].
    secrets_missing: bool,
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
            net: net::Net::new(),
            waiting: HashMap::new(),
            next_request: 0,
            shown: None,
            secret_reader: None,
            secrets: HashMap::new(),
            secrets_missing: false,
        }
    }

    /// Where `secret` parameters find their values.
    pub fn set_secret_reader(&mut self, r: SecretReader) {
        self.secret_reader = Some(r);
    }

    /// Forgets the secrets read: the next [`ScriptHost::sync`] reads them again.
    pub fn forget_secrets(&mut self) {
        self.secrets.clear();
    }

    /// Whether a key lacked a secret at the last [`ScriptHost::sync`], e.g.
    /// because the keyring was locked: worth trying again later.
    pub fn secrets_missing(&self) -> bool {
        self.secrets_missing
    }

    /// Replaces the names of the secrets in `params` by their values. A secret
    /// not found leaves its parameter out; returns why.
    fn resolve_secrets(
        &mut self,
        script: &str,
        params: &mut BTreeMap<String, toml::Value>,
    ) -> Option<String> {
        let names: Vec<String> = self
            .button_type(script)
            .map(|t| {
                t.params
                    .iter()
                    .filter(|p| p.kind == ParamKind::Secret)
                    .map(|p| p.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut errors = Vec::new();
        for param in names {
            let Some(v) = params.remove(&param) else {
                continue;
            };
            let Some(name) = v.as_str().filter(|s| !s.is_empty()).map(str::to_owned) else {
                errors.push(format!("« {param} » : nom de secret attendu"));
                continue;
            };
            let value = match self.secrets.get(&name) {
                Some(v) => Ok(Some(v.clone())),
                None => self.secret_reader.as_ref().map_or(Ok(None), |r| r(&name)),
            };
            match value {
                Ok(Some(v)) => {
                    params.insert(param, toml::Value::String(v.clone()));
                    self.secrets.insert(name, v);
                }
                Ok(None) => errors.push(format!("secret « {name} » absent du trousseau")),
                Err(e) => errors.push(format!("secret « {name} » : {e}")),
            }
        }
        if errors.is_empty() {
            None
        } else {
            self.secrets_missing = true;
            Some(errors.join(" ; "))
        }
    }

    /// The script keys actually on the deck: a hidden layer's keys, or keys
    /// covered by an upper layer, are not. Hidden keys tick at their
    /// `every_hidden` pace; keys that come into view tick at once.
    pub fn set_shown(&mut self, shown: HashSet<(String, Pos)>, now: Instant) {
        if self.shown.as_ref() == Some(&shown) {
            return;
        }
        for (at, inst) in &mut self.instances {
            let was = self.shown.as_ref().is_none_or(|s| s.contains(at));
            if shown.contains(at)
                && !was
                && self.modules.get(&inst.script).is_some_and(Module::has_tick)
            {
                inst.next_tick = Some(now);
            }
        }
        self.shown = Some(shown);
    }

    fn is_shown(&self, at: &(String, Pos)) -> bool {
        self.shown.as_ref().is_none_or(|s| s.contains(at))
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
        self.secrets_missing = false;
        for (k, b) in wanted {
            let (mut effective, missing) = self.complete(&b.script, &b.params);
            let secret_error = self.resolve_secrets(&b.script, &mut effective);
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
                    if set_missing(inst, missing) | set_error(inst, "secrets", secret_error) {
                        self.generation += 1;
                    }
                }
                None => {
                    let Ok(key) = self.new_key(b, &effective) else {
                        continue;
                    };
                    let mut inst = Instance {
                        at: k.clone(),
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
                    set_error(&mut inst, "secrets", secret_error);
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
        self.deliver();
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

    /// Makes every shown key tick at the next [`ScriptHost::tick`], e.g. because the
    /// visible layers changed.
    pub fn tick_all_soon(&mut self, now: Instant) {
        let shown = self.shown.as_ref();
        for (at, i) in &mut self.instances {
            // Hidden keys keep their own pace.
            if shown.is_some_and(|s| !s.contains(at)) {
                continue;
            }
            if i.next_tick.is_none_or(|t| t > now)
                && self.modules.get(&i.script).is_some_and(Module::has_tick)
            {
                i.next_tick = Some(now);
            }
        }
    }

    /// The window that now has the focus, for `deck.window()`.
    pub fn set_window(&self, w: Option<WindowInfo>) {
        *self.shared.window.borrow_mut() = w;
    }

    /// The connected application that now has the focus, and its commands, for
    /// `app.*`.
    pub fn set_app(&self, app: Option<(FocusedApp, Vec<AppCommand>)>) {
        *self.shared.app.borrow_mut() = app;
    }

    /// How `deck.volume()` reads the volume.
    pub fn set_volume_query(&self, q: VolumeQuery) {
        *self.shared.volume.borrow_mut() = Some(q);
    }

    /// When the next tick is due.
    pub fn next_deadline(&self) -> Option<Instant> {
        // Answers are collected by `tick`: look again soon while some are awaited.
        let answers = (!self.waiting.is_empty()).then(|| Instant::now() + NET_POLL);
        self.instances
            .values()
            .filter_map(|i| i.next_tick)
            .chain(answers)
            .min()
    }

    /// Calls the callbacks of the requests that got their answer.
    fn deliver(&mut self) {
        for (id, outcome) in self.net.poll() {
            let Some((at, callback)) = self.waiting.remove(&id) else {
                continue;
            };
            // The key may have gone, or changed script, in the meantime.
            let Some(mut inst) = self.instances.remove(&at) else {
                continue;
            };
            let module = self
                .modules
                .get(&inst.script)
                .and_then(|m| m.table.clone().ok());
            if let Some(module) = module {
                let error = match outcome_table(&self.lua, outcome) {
                    Ok(answer) => self.invoke(&inst, |key| callback.call::<()>((key, answer))),
                    Err(e) => Some(e.to_string()),
                };
                self.after_call(&mut inst, &module, "net", error);
            }
            self.instances.insert(at, inst);
        }
    }

    /// Starts the requests the current call asked for, on behalf of `inst`.
    fn dispatch_requests(&mut self, inst: &Instance) {
        let asked = std::mem::take(&mut *self.shared.requests.borrow_mut());
        for (job, callback) in asked {
            let id = self.next_request;
            self.next_request += 1;
            let mine = self
                .waiting
                .values()
                .filter(|(at, _)| *at == inst.at)
                .count();
            let refused = if mine >= net::MAX_PER_KEY {
                Some(format!(
                    "déjà {} requêtes en cours pour cette touche",
                    net::MAX_PER_KEY
                ))
            } else if self.net.in_flight() >= net::MAX_IN_FLIGHT {
                Some(format!("déjà {} requêtes en cours", net::MAX_IN_FLIGHT))
            } else {
                None
            };
            self.waiting.insert(id, (inst.at.clone(), callback));
            match refused {
                // Answered like a failed request, at the next tick.
                Some(e) => self.net.refuse(id, net::Outcome::failed(&job, e)),
                None => self.net.start(id, job),
            }
        }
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
        let error = func.and_then(|f| {
            self.invoke(inst, |key| match dt {
                Some(dt) => f.call::<()>((key, dt)),
                None => f.call::<()>(key),
            })
        });
        self.after_call(inst, &module, name, error);
    }

    /// Runs `f` with the key of `inst`, within the time budget; starts the network
    /// requests it made. Returns its error.
    fn invoke(
        &mut self,
        inst: &Instance,
        f: impl FnOnce(Table) -> mlua::Result<()>,
    ) -> Option<String> {
        *self.shared.current.borrow_mut() = inst.script.clone();
        self.shared.deadline.set(Some(Instant::now() + CALL_BUDGET));
        let r = f(inst.key.clone());
        self.shared.deadline.set(None);
        self.dispatch_requests(inst);
        r.err().map(|e| short_error(&e))
    }

    /// Reads back the key after a call of `name` that ended with `error`, and
    /// schedules the next tick.
    fn after_call(
        &mut self,
        inst: &mut Instance,
        module: &Table,
        name: &str,
        error: Option<String>,
    ) {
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
        // Scheduling: `tick` draws the key. It runs right after `init`, `press`,
        // `release` and a network answer, then every `every` seconds if the
        // script sets it.
        // A hidden key ticks every `every_hidden` seconds instead, or not at all
        // when it is `false`; without it, as when shown.
        let has_tick = matches!(module.raw_get::<Value>("tick"), Ok(Value::Function(_)));
        let every = interval(&inst.key, module, "every").flatten();
        let every = if self.is_shown(&inst.at) {
            every
        } else {
            interval(&inst.key, module, "every_hidden").unwrap_or(every)
        };
        let every = every.map(|s| Duration::from_secs_f64(s.max(MIN_EVERY)));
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
    set_error(inst, "params", error)
}

/// Sets or clears the error of `slot`; returns whether it changed.
fn set_error(inst: &mut Instance, slot: &str, error: Option<String>) -> bool {
    let before = inst.errors.get(slot).cloned();
    match &error {
        Some(e) => {
            inst.errors.insert(slot.to_owned(), e.clone());
        }
        None => {
            inst.errors.remove(slot);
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

/// The `net` table: requests run elsewhere, their callback comes later.
fn install_net(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    let bad = |m: String| mlua::Error::RuntimeError(m);
    let net_t = lua.create_table()?;
    let s = shared.clone();
    net_t.raw_set(
        "http",
        lua.create_function(
            move |_, (url, options, callback): (String, Value, Option<Function>)| {
                // net.http(url, callback) leaves the options out.
                let (options, callback) = match (options, callback) {
                    (Value::Function(f), None) => (None, f),
                    (Value::Table(t), Some(f)) => (Some(t), f),
                    (Value::Nil, Some(f)) => (None, f),
                    _ => return Err(bad("net.http(url, options?, callback) attendu".into())),
                };
                let lower = url.to_ascii_lowercase();
                if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                    return Err(bad(format!(
                        "« {url} » : adresse http:// ou https:// attendue"
                    )));
                }
                let mut method = "GET".to_owned();
                let mut headers = Vec::new();
                let mut body = None;
                let mut timeout = net::DEFAULT_TIMEOUT;
                if let Some(o) = options {
                    if let Some(m) = o.raw_get::<Option<String>>("method")? {
                        let m = m.to_ascii_uppercase();
                        if !net::METHODS.contains(&m.as_str()) {
                            return Err(bad(format!(
                                "méthode « {m} » : {} attendue",
                                net::METHODS.join(", ")
                            )));
                        }
                        method = m;
                    }
                    if let Some(h) = o.raw_get::<Option<Table>>("headers")? {
                        for pair in h.pairs::<String, String>() {
                            headers.push(pair?);
                        }
                    }
                    body = o.raw_get::<Option<String>>("body")?;
                    if let Some(t) = o.raw_get::<Option<f64>>("timeout")? {
                        timeout =
                            Duration::from_secs_f64(t.clamp(0.1, net::MAX_TIMEOUT.as_secs_f64()));
                    }
                }
                s.requests.borrow_mut().push((
                    net::Job::Http {
                        url,
                        method,
                        headers,
                        body,
                        timeout,
                    },
                    callback,
                ));
                Ok(())
            },
        )?,
    )?;
    let s = shared.clone();
    net_t.raw_set(
        "tcp",
        lua.create_function(
            move |_, (host, port, data, callback): (String, u16, String, Function)| {
                s.requests
                    .borrow_mut()
                    .push((net::Job::Tcp { host, port, data }, callback));
                Ok(())
            },
        )?,
    )?;
    net_t.raw_set(
        "json_decode",
        lua.create_function(|lua, text: String| {
            let v: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| mlua::Error::RuntimeError(format!("JSON invalide : {e}")))?;
            lua.to_value_with(
                &v,
                mlua::serde::SerializeOptions::new()
                    .serialize_none_to_null(false)
                    .serialize_unit_to_null(false),
            )
        })?,
    )?;
    net_t.raw_set(
        "json_encode",
        lua.create_function(|lua, v: Value| {
            let v: serde_json::Value = lua.from_value(v)?;
            Ok(v.to_string())
        })?,
    )?;
    net_t.set_readonly(true);
    lua.globals().raw_set("net", net_t)
}

/// What a callback receives.
fn outcome_table(lua: &Lua, outcome: net::Outcome) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    match outcome {
        net::Outcome::Http {
            status,
            body,
            headers,
            error,
        } => {
            t.raw_set("status", status)?;
            t.raw_set("body", body)?;
            let h = lua.create_table()?;
            for (k, v) in headers {
                h.raw_set(k, v)?;
            }
            t.raw_set("headers", h)?;
            t.raw_set("error", error)?;
        }
        net::Outcome::Tcp { data, error } => {
            t.raw_set("data", data)?;
            t.raw_set("error", error)?;
        }
    }
    Ok(t)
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
        lua.create_function(move |_, (target, browser): (String, Option<Vec<String>>)| {
            s.effects.borrow_mut().push(Action::Open {
                target,
                browser: browser.unwrap_or_default(),
            });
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
    install_net(lua, shared)?;
    install_app(lua, shared)?;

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

/// The `app` table: the connected application that has the focus.
fn install_app(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<()> {
    let app = lua.create_table()?;
    let s = shared.clone();
    app.raw_set(
        "context",
        lua.create_function(move |lua, ()| match &*s.app.borrow() {
            Some((a, _)) => lua.to_value(&a.context),
            None => Ok(Value::Nil),
        })?,
    )?;
    let s = shared.clone();
    app.raw_set(
        "commands",
        lua.create_function(move |lua, ()| {
            let list = lua.create_table()?;
            if let Some((_, commands)) = &*s.app.borrow() {
                for c in commands {
                    list.raw_push(command_table(lua, c)?)?;
                }
            }
            Ok(list)
        })?,
    )?;
    let s = shared.clone();
    app.raw_set(
        "command",
        lua.create_function(move |lua, id: String| {
            let app = s.app.borrow();
            match app
                .as_ref()
                .and_then(|(_, cs)| cs.iter().find(|c| c.id == id))
            {
                Some(c) => Ok(Value::Table(command_table(lua, c)?)),
                None => Ok(Value::Nil),
            }
        })?,
    )?;
    let s = shared.clone();
    app.raw_set(
        "invoke",
        lua.create_function(move |lua, (command, args): (String, Option<Value>)| {
            let Some(name) = s.app.borrow().as_ref().map(|(a, _)| a.name.clone()) else {
                return Err(mlua::Error::RuntimeError(
                    "app.invoke : aucune application connectée n'a le focus".into(),
                ));
            };
            let args: AppContext = match args {
                None | Some(Value::Nil) => AppContext::new(),
                Some(v) => lua
                    .from_value::<AppContext>(v)
                    .map_err(|e| {
                        mlua::Error::RuntimeError(format!("app.invoke : arguments invalides ({e})"))
                    })?
                    .into_iter()
                    .map(|(k, v)| (k, v.normalized()))
                    .collect(),
            };
            s.effects.borrow_mut().push(Action::App {
                app: name,
                command,
                args,
            });
            Ok(())
        })?,
    )?;
    app.set_readonly(true);
    lua.globals().raw_set("app", app)
}

fn command_table(lua: &Lua, c: &AppCommand) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.raw_set("id", c.id.as_str())?;
    t.raw_set("label", c.label.as_str())?;
    t.raw_set("tooltip", c.tooltip.as_str())?;
    t.raw_set("icon", c.icon.clone())?;
    t.raw_set("enabled", c.enabled)?;
    t.raw_set("checked", c.checked)?;
    Ok(t)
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
