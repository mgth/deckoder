//! Scripted keys, in Luau.
//!
//! A script is a file `scripts/<name>.luau` returning a table:
//!
//! ```lua
//! return {
//!     every = 1,                        -- seconds between two `tick` calls
//!     init = function(key) end,         -- when the key is created, and again
//!                                       -- when its script or parameters change
//!     tick = function(key, dt) end,     -- draws the key: after init, press,
//!                                       -- release, a layer change, and every
//!                                       -- `every` seconds
//!     press = function(key) end,
//!     release = function(key) end,
//!     cancel = function(key) end,       -- instead of `release`, when the press
//!                                       -- is called off (deck lost, lock)
//! }
//! ```
//!
//! Each button using the script gets its own `key` table. The script sets its
//! appearance (`key.text`, `key.icon`, `key.background`…), keeps its data in
//! `key.state` (kept when the script is edited) and reads `key.params` from the
//! profile. The `deck` table changes layers and launches programs.
//!
//! `key.hidden` tells whether the key is off the deck's screen (a hidden
//! layer, or covered by an upper one), when it ticks at its `every_hidden` pace.
//!
//! When its script is reloaded or its parameters change, a key is rebuilt: the
//! fields the script set are cleared, `key.params`, `key.pos` and `key.layer`
//! are set again from the profile, and `init` runs again, `key.state` kept.
//! The callbacks of requests still in flight are never called: `init` forgets
//! what `key.state` keeps of them. A press held gets no `release`: the old
//! code gets `cancel` first, as when its key goes away.
//!
//! Every call runs under a time budget and the whole VM under a memory limit: a
//! faulty script marks its key in error, it never blocks the deck.

pub mod favicon;
mod generate;
mod net;
mod types;

pub use generate::generate_layer;
pub use net::Network;
pub use types::{ButtonType, ParamKind, ParamSpec};

/// Type definitions of the scripting API for luau-lsp (`deckoderd luau-defs`).
pub const LUAU_DEFINITIONS: &str = include_str!("../../../assets/deckoder.d.luau");

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use deckoder_model::{
    Action, AppCommand, AppContext, Appearance, AudioDevice, Color, FocusedApp, LaunchMode,
    LayerOp, Pos, SCRIPT_EXT, SCRIPTS_DIR, SleepInhibitor, TextPosition, VolumeChange, WindowInfo,
};
use mlua::{Function, Lua, LuaSerdeExt, LuaString, Table, Value, VmState};

/// Longest a single script call may run.
pub const CALL_BUDGET: Duration = Duration::from_millis(250);
/// Memory of the whole Luau VM.
const MEMORY_LIMIT: usize = 64 << 20;
/// Shortest interval between two ticks of a key.
const MIN_EVERY: f64 = 0.02;
/// Longest interval between two ticks of a key: a year.
const MAX_EVERY: f64 = 365.0 * 86400.0;
/// Fields the host sets on every key; the others are the script's and start
/// again empty when the script is reloaded.
const HOST_FIELDS: [&str; 5] = ["state", "params", "pos", "layer", "hidden"];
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
    sleep: RefCell<Option<SleepQuery>>,
    /// Network requests asked for during the current call, with their callback.
    requests: RefCell<Vec<(Asked, Function)>>,
    /// What the current call may still ask of the network.
    net_budget: RefCell<NetBudget>,
}

/// A network request as the script asked for it.
enum Asked {
    Start(net::Job),
    /// Over the limits: answered with this failure, without running.
    Refuse(net::Outcome),
}

/// The requests a call may still start, and refuse with an answer; past both,
/// asking is an error of the script. Outside a key's call there is none.
#[derive(Default)]
struct NetBudget {
    start: usize,
    refuse: usize,
    /// Why requests are refused.
    reason: String,
    /// Set when only safe requests may start: why the others are refused.
    read_only: Option<String>,
}

impl Shared {
    /// Takes a request from the budget: `Ok(None)` if it may start, `Ok(Some(why))`
    /// if it is answered with a refusal.
    /// `safe`: an HTTP GET or HEAD, or a bare connection (`net.connect`), which
    /// a read-only network still sends.
    fn reserve_request(&self, safe: bool) -> mlua::Result<Option<String>> {
        let mut b = self.net_budget.borrow_mut();
        if let (false, Some(why)) = (safe, b.read_only.clone()) {
            return if b.refuse > 0 {
                b.refuse -= 1;
                Ok(Some(why))
            } else {
                Err(mlua::Error::RuntimeError(format!(
                    "{why} : trop de requêtes refusées en attente"
                )))
            };
        }
        if b.start > 0 {
            b.start -= 1;
            Ok(None)
        } else if b.refuse > 0 {
            b.refuse -= 1;
            Ok(Some(b.reason.clone()))
        } else if b.reason.is_empty() {
            Err(mlua::Error::RuntimeError(
                "net : seulement depuis une fonction de la touche".into(),
            ))
        } else {
            Err(mlua::Error::RuntimeError(format!(
                "{} : trop de requêtes refusées en attente",
                b.reason
            )))
        }
    }
}

/// A request in flight, or refused and not answered yet.
struct Waiting {
    at: (String, Pos),
    /// [`Instance::id`] of the key that asked: an answer for an older binding
    /// is dropped.
    instance: u64,
    callback: Function,
    refused: bool,
}

/// Reads the volume (level, muted) of a device, for `deck.volume`.
/// Reads a secret of the keyring by name: `None` if there is none.
pub type SecretReader = Box<dyn Fn(&str) -> Result<Option<String>, String>>;

pub type VolumeQuery = Box<dyn Fn(AudioDevice) -> Option<(f32, bool)>>;

/// Reads what keeps the computer from going to sleep, for
/// `deck.sleep_inhibitors`: `None` while unknown.
pub type SleepQuery = Box<dyn Fn() -> Option<Vec<SleepInhibitor>>>;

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
/// neither sets it, `Some(None)` for `false` (never). Kept between
/// [`MIN_EVERY`] and [`MAX_EVERY`]; NaN or an infinity is an error.
fn interval(key: &Table, module: &Table, field: &str) -> Result<Option<Option<Duration>>, String> {
    let read = |t: &Table| match t.raw_get::<Value>(field) {
        Ok(Value::Number(n)) => Some(pace(n, field).map(Some)),
        Ok(Value::Integer(n)) => Some(pace(n as f64, field).map(Some)),
        Ok(Value::Boolean(false)) => Some(Ok(None)),
        _ => None,
    };
    read(key).or_else(|| read(module)).transpose()
}

fn pace(seconds: f64, field: &str) -> Result<Duration, String> {
    if !seconds.is_finite() {
        return Err(format!(
            "{field} : durée en secondes attendue, reçu {seconds}"
        ));
    }
    Ok(Duration::from_secs_f64(seconds.clamp(MIN_EVERY, MAX_EVERY)))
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
    /// Changes with the binding (script, parameters): answers to requests made
    /// for another binding are dropped.
    id: u64,
    /// A tick is owed, to draw the key after an event.
    owed: bool,
    /// The key got `press` and not yet `release`.
    held: bool,
}

pub struct ScriptHost {
    lua: Lua,
    shared: Rc<Shared>,
    modules: HashMap<String, Module>,
    instances: BTreeMap<(String, Pos), Instance>,
    /// Bumped when an overlay or an error changes.
    generation: u64,
    net: net::Net,
    /// Requests in flight, or refused and not answered yet.
    waiting: HashMap<u64, Waiting>,
    next_request: u64,
    /// The next [`Instance::id`].
    next_instance: u64,
    /// Keys on the deck's screen; `None` until told, when all count as shown.
    shown: Option<HashSet<(String, Pos)>>,
    /// Whether requests are sent, or answered here (see [`ScriptHost::set_network`]).
    network: Network,
    secret_reader: Option<SecretReader>,
    /// Secrets found, by name.
    secrets: HashMap<String, String>,
    /// Whether a key lacks a secret at the last [`ScriptHost::sync`].
    secrets_missing: bool,
    /// The current call is a `cancel`: the requests it asks for are dropped.
    discard_requests: bool,
    /// Set when the program stops (see [`ScriptHost::set_stop`]).
    stop: Option<Arc<AtomicBool>>,
}

impl ScriptHost {
    pub fn new() -> Self {
        let lua = Lua::new();
        let shared = Rc::new(Shared::default());
        shared.started.set(Some(Instant::now()));
        // mlua installs a `require` that reads files: scripts have no use for it.
        lua.globals()
            .raw_set("require", Value::Nil)
            .expect("globals are writable before the sandbox");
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
        // The sandbox gives the thread a writable table in front of the read-only
        // globals; every script reads through it, so no script may write to it.
        lua.globals().set_readonly(true);
        Self {
            lua,
            shared,
            modules: HashMap::new(),
            instances: BTreeMap::new(),
            generation: 0,
            net: net::Net::new(),
            waiting: HashMap::new(),
            next_request: 0,
            next_instance: 0,
            shown: None,
            network: Network::Online,
            secret_reader: None,
            secrets: HashMap::new(),
            secrets_missing: false,
            discard_requests: false,
            stop: None,
        }
    }

    /// Once `stop` is set, no script function runs any more (`init`, `tick`,
    /// a press, a callback) and no request starts. It is looked at before
    /// each call: a stop asked meanwhile, e.g. while [`ScriptHost::sync`]
    /// waits for the keyring, keeps the `init` that follows from acting.
    pub fn set_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = Some(stop);
    }

    fn stopping(&self) -> bool {
        self.stop.as_ref().is_some_and(|s| s.load(Ordering::SeqCst))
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
        let before = self.shown.replace(shown);
        let changed: Vec<(String, Pos)> = self
            .instances
            .keys()
            .filter(|at| before.as_ref().is_none_or(|s| s.contains(*at)) != self.is_shown(at))
            .cloned()
            .collect();
        for at in changed {
            let appears = self.is_shown(&at);
            let inst = self.instances.get_mut(&at).expect("listed above");
            if appears {
                inst.owed = true;
            }
            let (next, _) = self.schedule(&self.instances[&at], now);
            self.instances.get_mut(&at).expect("listed above").next_tick = next;
        }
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
        // The code replaced or dropped here, by script (`None` if it did not
        // load): a press it got and still holds is called off by it (see
        // `call_off`).
        let mut previous: HashMap<String, Option<Table>> = HashMap::new();
        self.modules.retain(|name, m| {
            let keep = used.contains(&name.as_str());
            if !keep {
                previous.insert(name.clone(), m.table.as_ref().ok().cloned());
            }
            keep
        });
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
            if let Some(old) = self.modules.insert(name.to_owned(), module) {
                previous.insert(name.to_owned(), old.table.ok());
            }
            reloaded.push(name.to_owned());
            self.generation += 1;
        }

        let wanted: HashMap<(String, Pos), &Binding> = bindings
            .iter()
            .map(|b| ((b.layer.clone(), b.pos), b))
            .collect();
        *self.shared.visible.borrow_mut() = visible.to_vec();
        let gone: Vec<(String, Pos)> = self
            .instances
            .iter()
            .filter(|(k, i)| wanted.get(*k).is_none_or(|b| b.script != i.script))
            .map(|(k, _)| k.clone())
            .collect();
        for k in gone {
            let inst = self.instances.remove(&k).expect("listed above");
            self.call_off(&inst, &previous);
            self.generation += 1;
        }
        self.secrets_missing = false;
        for (k, b) in wanted {
            let (mut effective, missing) = self.complete(&b.script, &b.params);
            let secret_error = self.resolve_secrets(&b.script, &mut effective);
            match self.instances.remove(&k) {
                Some(mut inst) => {
                    inst.params = b.params.clone();
                    let reloaded = reloaded.contains(&inst.script);
                    let new_params = inst.effective != effective;
                    inst.effective = effective;
                    let rebuild = reloaded || new_params;
                    if rebuild {
                        // Rebuilt from its state alone by the new code or
                        // parameters: what the old ones set goes, the host's
                        // fields are set again (the script may have changed
                        // them), `init` sets its fields again and `tick` draws
                        // the key. Answers to the old binding's requests are
                        // dropped, and a press held goes with the old binding:
                        // the old code calls it off, the new one never got it,
                        // so it gets no release.
                        self.call_off(&inst, &previous);
                        inst.id = self.new_instance_id();
                        inst.held = false;
                        inst.errors.clear();
                        reset_key(&inst.key);
                        if let Err(e) = host_fields(&self.lua, &inst.key, b, &inst.effective) {
                            tracing::warn!("touche {} du calque « {} » : {e}", b.pos, b.layer);
                        }
                        inst.overlay = Appearance::default();
                        inst.owed = true;
                        self.generation += 1;
                    }
                    if set_missing(&mut inst, missing)
                        | set_error(&mut inst, "secrets", secret_error)
                    {
                        self.generation += 1;
                    }
                    if rebuild {
                        self.call(&mut inst, "init", None);
                    } else {
                        inst.next_tick = self.schedule(&inst, now).0;
                    }
                    self.instances.insert(k, inst);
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
                        next_tick: None,
                        id: self.new_instance_id(),
                        owed: true,
                        held: false,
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

    fn new_instance_id(&mut self) -> u64 {
        self.next_instance += 1;
        self.next_instance
    }

    /// Calls off the press `inst` holds, if any, as it goes (a rebuild, a
    /// binding removed): the code that got the press, `previous` if it was
    /// replaced, runs its `cancel` with the key as it was, so that `key.state`
    /// keeps nothing of the press (a long-press mark). As for any `cancel`,
    /// what it asks of the deck is ignored and its requests are dropped; its
    /// error is only logged, the key being rebuilt or gone.
    fn call_off(&mut self, inst: &Instance, previous: &HashMap<String, Option<Table>>) {
        if !inst.held {
            return;
        }
        let module = match previous.get(&inst.script) {
            Some(old) => old.clone(),
            None => self
                .modules
                .get(&inst.script)
                .and_then(|m| m.table.as_ref().ok().cloned()),
        };
        let Some(module) = module else {
            return;
        };
        let Some(f) = module.raw_get("cancel").ok().flatten_function() else {
            return;
        };
        let effects = self.shared.effects.borrow().len();
        self.discard_requests = true;
        let error = self.invoke(inst, |key| f.call::<()>(key));
        self.discard_requests = false;
        self.shared.effects.borrow_mut().truncate(effects);
        if let Some(e) = error {
            tracing::warn!(
                "touche {} du calque « {} » : cancel : {e}",
                inst.key_pos(),
                inst.key_layer()
            );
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
        let Some(inst) = self.instances.get_mut(&(layer.to_owned(), pos)) else {
            return false;
        };
        inst.held = true;
        self.event(layer, pos, "press", visible)
    }

    /// The key at `pos` of `layer` was released. Only a key that got the press
    /// gets the release: not one that replaced it in the meantime.
    pub fn release(&mut self, layer: &str, pos: Pos, visible: &[String]) -> bool {
        match self.instances.get_mut(&(layer.to_owned(), pos)) {
            Some(inst) if inst.held => inst.held = false,
            _ => return false,
        }
        self.event(layer, pos, "release", visible)
    }

    /// Calls off the press of the key at `pos` of `layer`, e.g. because the deck
    /// went away or the session locked: the key gets `cancel` instead of
    /// `release`, to forget the press without acting on it. What `cancel`
    /// asks of the deck is ignored, and the requests it asks for are dropped
    /// unsent, their callback never called.
    pub fn cancel(&mut self, layer: &str, pos: Pos, visible: &[String]) -> bool {
        match self.instances.get_mut(&(layer.to_owned(), pos)) {
            Some(inst) if inst.held => inst.held = false,
            _ => return false,
        }
        let effects = self.shared.effects.borrow().len();
        self.discard_requests = true;
        let changed = self.event(layer, pos, "cancel", visible);
        self.discard_requests = false;
        self.shared.effects.borrow_mut().truncate(effects);
        changed
    }

    /// Whether the scripts' requests are sent. Offline, every request, whatever
    /// asks it (`init`, `tick`, a press, a callback), is answered with a
    /// failure instead: for a simulation, or a preview of keys that a deck
    /// runs for real, so that each request is sent only once.
    pub fn set_network(&mut self, network: Network) {
        self.network = network;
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

    /// Whether the key at `pos` of `layer` got `press` and has had neither
    /// `release` nor `cancel` since; a press called off by a rebuild or a
    /// removal of its binding is no longer held.
    pub fn is_held(&self, layer: &str, pos: Pos) -> bool {
        self.instances
            .get(&(layer.to_owned(), pos))
            .is_some_and(|i| i.held)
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
            if self.modules.get(&i.script).is_some_and(Module::has_tick) {
                i.owed = true;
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

    /// How `deck.sleep_inhibitors()` reads what keeps the computer awake.
    pub fn set_sleep_query(&self, q: SleepQuery) {
        *self.shared.sleep.borrow_mut() = Some(q);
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
            let Some(Waiting {
                at,
                instance,
                callback,
                ..
            }) = self.waiting.remove(&id)
            else {
                continue;
            };
            // The key may have gone, or changed script or parameters, in the
            // meantime: the answer is for a binding that is no more.
            if self.instances.get(&at).is_none_or(|i| i.id != instance) {
                continue;
            }
            let mut inst = self.instances.remove(&at).expect("checked above");
            if self
                .modules
                .get(&inst.script)
                .is_some_and(|m| m.table.is_ok())
            {
                let error = match outcome_table(&self.lua, outcome) {
                    Ok(answer) => self.invoke(&inst, |key| callback.call::<()>((key, answer))),
                    Err(e) => Some(e.to_string()),
                };
                self.after_call(&mut inst, "net", error);
            }
            self.instances.insert(at, inst);
        }
    }

    /// What a call of `inst` may ask of the network: the limits apply as the
    /// script asks, before anything is copied out of the VM.
    fn net_budget(&self, inst: &Instance) -> NetBudget {
        let (mut running, mut refused) = (0, 0);
        for w in self.waiting.values().filter(|w| w.at == inst.at) {
            if w.refused {
                refused += 1;
            } else {
                running += 1;
            }
        }
        if let Network::Offline(why) = &self.network {
            // Nothing starts; as many as online are answered with the reason.
            return NetBudget {
                start: 0,
                refuse: (net::MAX_PER_KEY + net::MAX_REFUSED).saturating_sub(running + refused),
                reason: why.clone(),
                read_only: None,
            };
        }
        let mine = net::MAX_PER_KEY.saturating_sub(running);
        let all = net::MAX_IN_FLIGHT.saturating_sub(self.net.in_flight());
        NetBudget {
            start: mine.min(all),
            refuse: net::MAX_REFUSED.saturating_sub(refused),
            reason: if mine <= all {
                format!(
                    "déjà {} requêtes en cours pour cette touche",
                    net::MAX_PER_KEY
                )
            } else {
                format!("déjà {} requêtes en cours", net::MAX_IN_FLIGHT)
            },
            read_only: match &self.network {
                Network::ReadOnly(why) => Some(why.clone()),
                _ => None,
            },
        }
    }

    /// Starts the requests the current call asked for, on behalf of `inst`.
    fn dispatch_requests(&mut self, inst: &Instance) {
        let asked = std::mem::take(&mut *self.shared.requests.borrow_mut());
        if self.discard_requests || self.stopping() {
            return;
        }
        for (asked, callback) in asked {
            let id = self.next_request;
            self.next_request += 1;
            let refused = matches!(asked, Asked::Refuse(_));
            self.waiting.insert(
                id,
                Waiting {
                    at: inst.at.clone(),
                    instance: inst.id,
                    callback,
                    refused,
                },
            );
            match asked {
                Asked::Start(job) => self.net.start(id, job),
                // Answered like a failed request, at the next tick.
                Asked::Refuse(outcome) => self.net.refuse(id, outcome),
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
        // Neither readable nor changeable by the script.
        meta.raw_set("__metatable", false)
            .map_err(|e| e.to_string())?;
        meta.set_readonly(true);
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
        host_fields(&self.lua, &key, b, params)?;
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
        self.after_call(inst, name, error);
    }

    /// Runs `f` with the key of `inst`, within the time budget; starts the network
    /// requests it made. Returns its error.
    fn invoke(
        &mut self,
        inst: &Instance,
        f: impl FnOnce(Table) -> mlua::Result<()>,
    ) -> Option<String> {
        // A stop asked before this call, e.g. during a blocking secret lookup
        // that comes before an `init`: the script does not run.
        if self.stopping() {
            return None;
        }
        // Whether the key is off the deck's screen, as of this call.
        let _ = inst.key.raw_set("hidden", !self.is_shown(&inst.at));
        *self.shared.current.borrow_mut() = inst.script.clone();
        *self.shared.net_budget.borrow_mut() = self.net_budget(inst);
        self.shared.deadline.set(Some(Instant::now() + CALL_BUDGET));
        let r = f(inst.key.clone());
        self.shared.deadline.set(None);
        *self.shared.net_budget.borrow_mut() = NetBudget::default();
        self.dispatch_requests(inst);
        r.err().map(|e| short_error(&e))
    }

    /// Reads back the key after a call of `name` that ended with `error`, and
    /// schedules the next tick.
    fn after_call(&mut self, inst: &mut Instance, name: &str, error: Option<String>) {
        let (overlay, bad_field) = read_overlay(&inst.key);
        // Scheduling: `tick` draws the key. It runs right after `init`, `press`,
        // `release` and a network answer, then every `every` seconds if the
        // script sets it.
        inst.owed = name != "tick";
        let now = Instant::now();
        let (next_tick, bad_pace) = self.schedule(inst, now);
        inst.next_tick = next_tick;
        let bad_field = bad_field.or(bad_pace);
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
    }

    /// When `inst` ticks next, and why its interval is invalid. An owed tick
    /// runs at once, else every `every` seconds. A hidden key ticks every
    /// `every_hidden` seconds instead, or not at all when it is `false`, even
    /// owed: it ticks once shown; without `every_hidden`, as when shown.
    fn schedule(&self, inst: &Instance, now: Instant) -> (Option<Instant>, Option<String>) {
        let Some(Ok(module)) = self.modules.get(&inst.script).map(|m| &m.table) else {
            return (None, None);
        };
        if !matches!(module.raw_get::<Value>("tick"), Ok(Value::Function(_))) {
            return (None, None);
        }
        let mut error = None;
        let mut read = |field: &str| {
            interval(&inst.key, module, field).unwrap_or_else(|e| {
                error.get_or_insert(e);
                None
            })
        };
        let every = read("every").flatten();
        let hidden = if self.is_shown(&inst.at) {
            None
        } else {
            read("every_hidden")
        };
        let next = if inst.owed {
            (hidden != Some(None)).then_some(now)
        } else {
            hidden
                .unwrap_or(every)
                .and_then(|e| inst.last_tick.checked_add(e))
                .map(|t| t.max(now))
        };
        (next, error)
    }
}

/// Sets the fields the host gives a key from its binding: a fresh
/// `key.params` from the effective parameters, `key.pos` and `key.layer`.
fn host_fields(
    lua: &Lua,
    key: &Table,
    b: &Binding,
    params: &BTreeMap<String, toml::Value>,
) -> mlua::Result<()> {
    key.raw_set("params", lua.to_value(params)?)?;
    key.raw_set("pos", b.pos.to_string())?;
    key.raw_set("layer", b.layer.as_str())?;
    Ok(())
}

/// Clears the fields the script set on `key`, all but [`HOST_FIELDS`].
fn reset_key(key: &Table) {
    let theirs: Vec<Value> = key
        .pairs::<Value, Value>()
        .filter_map(Result::ok)
        .map(|(k, _)| k)
        .filter(|k| match k {
            Value::String(s) => !HOST_FIELDS.contains(&s.to_string_lossy().as_str()),
            _ => true,
        })
        .collect();
    for k in theirs {
        let _ = key.raw_set(k, Value::Nil);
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
            move |_, (url, options, callback): (LuaString, Value, Option<Function>)| {
                // net.http(url, callback) leaves the options out.
                let (options, callback) = match (options, callback) {
                    (Value::Function(f), None) => (None, f),
                    (Value::Table(t), Some(f)) => (Some(t), f),
                    (Value::Nil, Some(f)) => (None, f),
                    _ => return Err(bad("net.http(url, options?, callback) attendu".into())),
                };
                // Everything is checked on the script's own strings: nothing is
                // copied out of the VM before the limits apply.
                let size = url.as_bytes().len();
                if size > net::MAX_URL {
                    return Err(bad(format!(
                        "adresse trop longue : {size} octets, {} au plus",
                        net::MAX_URL
                    )));
                }
                let url = url.to_str()?;
                let web = |scheme: &str| {
                    url.get(..scheme.len())
                        .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
                };
                if !(web("http://") || web("https://")) {
                    return Err(bad(format!(
                        "« {} » : adresse http:// ou https:// attendue",
                        &*url
                    )));
                }
                let mut method = "GET";
                let mut timeout = net::DEFAULT_TIMEOUT;
                let mut headers = Vec::new();
                let mut body = None;
                if let Some(o) = &options {
                    if let Some(m) = o.raw_get::<Option<LuaString>>("method")? {
                        let m = m.as_bytes();
                        method = net::METHODS
                            .into_iter()
                            .find(|known| known.as_bytes().eq_ignore_ascii_case(&m[..]))
                            .ok_or_else(|| {
                                bad(format!(
                                    "méthode « {} » : {} attendue",
                                    String::from_utf8_lossy(&m[..m.len().min(16)]),
                                    net::METHODS.join(", ")
                                ))
                            })?;
                    }
                    if let Some(t) = o.raw_get::<Option<f64>>("timeout")? {
                        if t.is_nan() {
                            return Err(bad("timeout : durée en secondes attendue".into()));
                        }
                        timeout =
                            Duration::from_secs_f64(t.clamp(0.1, net::MAX_TIMEOUT.as_secs_f64()));
                    }
                    if let Some(h) = o.raw_get::<Option<Table>>("headers")? {
                        let mut bytes = 0;
                        for pair in h.pairs::<LuaString, LuaString>() {
                            let (k, v) = pair?;
                            if headers.len() == net::MAX_HEADERS {
                                return Err(bad(format!("plus de {} en-têtes", net::MAX_HEADERS)));
                            }
                            bytes += k.as_bytes().len() + v.as_bytes().len();
                            if bytes > net::MAX_HEADER_BYTES {
                                return Err(bad(format!(
                                    "en-têtes trop longs : plus de {} octets",
                                    net::MAX_HEADER_BYTES
                                )));
                            }
                            headers.push((k, v));
                        }
                    }
                    if let Some(b) = o.raw_get::<Option<LuaString>>("body")? {
                        check_sent(&b)?;
                        body = Some(b);
                    }
                }
                let safe = method == "GET" || method == "HEAD";
                if let Some(why) = s.reserve_request(safe)? {
                    s.requests
                        .borrow_mut()
                        .push((Asked::Refuse(net::Outcome::http_failed(why)), callback));
                    return Ok(());
                }
                let headers = headers
                    .iter()
                    .map(|(k, v)| Ok((k.to_str()?.to_owned(), v.to_str()?.to_owned())))
                    .collect::<mlua::Result<_>>()?;
                s.requests.borrow_mut().push((
                    Asked::Start(net::Job::Http {
                        url: (*url).to_owned(),
                        method: method.to_owned(),
                        headers,
                        body: body.map(|b| b.as_bytes().to_vec()),
                        timeout,
                    }),
                    callback,
                ));
                Ok(())
            },
        )?,
    )?;
    let check_host = move |host: &LuaString| -> mlua::Result<String> {
        let size = host.as_bytes().len();
        if size > net::MAX_HOST {
            return Err(bad(format!(
                "nom d'hôte trop long : {size} octets, {} au plus",
                net::MAX_HOST
            )));
        }
        Ok((*host.to_str()?).to_owned())
    };
    let s = shared.clone();
    net_t.raw_set(
        "tcp",
        lua.create_function(
            move |_, (host, port, data, callback): (LuaString, u16, LuaString, Function)| {
                let host = check_host(&host)?;
                check_sent(&data)?;
                let asked = match s.reserve_request(false)? {
                    Some(why) => Asked::Refuse(net::Outcome::tcp_failed(why)),
                    None => Asked::Start(net::Job::Tcp {
                        host,
                        port,
                        data: data.as_bytes().to_vec(),
                    }),
                };
                s.requests.borrow_mut().push((asked, callback));
                Ok(())
            },
        )?,
    )?;
    // A bare connection sends nothing: it is safe, like an HTTP GET.
    let s = shared.clone();
    net_t.raw_set(
        "connect",
        lua.create_function(
            move |_, (host, port, callback): (LuaString, u16, Function)| {
                let host = check_host(&host)?;
                let asked = match s.reserve_request(true)? {
                    Some(why) => Asked::Refuse(net::Outcome::tcp_failed(why)),
                    None => Asked::Start(net::Job::Connect { host, port }),
                };
                s.requests.borrow_mut().push((asked, callback));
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

/// Checks that a script sends at most [`net::MAX_BODY`] bytes.
fn check_sent(s: &LuaString) -> mlua::Result<()> {
    let size = s.as_bytes().len();
    if size as u64 > net::MAX_BODY {
        return Err(mlua::Error::RuntimeError(format!(
            "données trop longues : {size} octets, {} au plus",
            net::MAX_BODY
        )));
    }
    Ok(())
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
            t.raw_set("body", lua.create_string(&body)?)?;
            let h = lua.create_table()?;
            for (k, v) in headers {
                h.raw_set(k, v)?;
            }
            t.raw_set("headers", h)?;
            t.raw_set("error", error)?;
        }
        net::Outcome::Tcp { data, error } => {
            t.raw_set("data", lua.create_string(&data)?)?;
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
        "sleep_inhibitors",
        lua.create_function(move |lua, ()| {
            let q = s.sleep.borrow();
            let Some(list) = q.as_ref().and_then(|q| q()) else {
                return Ok(Value::Nil);
            };
            let t = lua.create_table()?;
            for i in list {
                let e = lua.create_table()?;
                e.raw_set("app", i.app)?;
                e.raw_set("reason", i.reason)?;
                t.raw_push(e)?;
            }
            Ok(Value::Table(t))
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
