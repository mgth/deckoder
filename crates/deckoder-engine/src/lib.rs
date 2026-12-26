//! The engine: holds the profile and the layer stack, runs the actions of pressed
//! keys and works out which key images changed.
//!
//! It knows nothing about the device: it takes key indices in and hands images out,
//! so the daemon, tests and a future editor drive it the same way.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use deckoder_model::{
    Action, AppCommand, AppContext, Appearance, Cell, FocusedApp, LAYERS_DIR, LaunchMode, Layer,
    LayerOp, LayerStack, MAX_WAIT_SECONDS, Pos, Profile, SCRIPT_EXT, SCRIPTS_DIR, Typed,
    WindowInfo, context_matches, is_web_url, typed_parts, valid_layer_name,
};
use deckoder_platform::{LaunchRequest, Platform};
use deckoder_render::Renderer;
pub use deckoder_script::ScriptError;

/// What pressed a key: the deck, or a client of the daemon (an editor's test
/// mode) by its connection number. A press ends with its own input's release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Input {
    Deck,
    Client(u64),
}

/// How often finished icon downloads are looked for.
const FAVICON_POLL: Duration = Duration::from_millis(200);
/// How long before looking again for secrets the keyring did not give.
const SECRETS_RETRY: Duration = Duration::from_secs(30);
pub use deckoder_script::Network;
pub use deckoder_script::favicon::{self, FaviconStatus, Favicons};
use deckoder_script::{Binding, ScriptHost};
use image::{Rgba, RgbaImage};

/// A command of a connected application that a key ran; the daemon sends it to
/// the application.
#[derive(Clone, Debug, PartialEq)]
pub struct AppInvocation {
    pub app: String,
    pub command: String,
    pub args: AppContext,
}

/// Size of the deck being driven.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub rows: u8,
    pub cols: u8,
    pub key_size: u32,
}

impl Grid {
    /// Stream Deck XL, the deck Automation was written for.
    pub const XL: Grid = Grid {
        rows: 4,
        cols: 8,
        key_size: 96,
    };

    pub fn key_count(&self) -> usize {
        self.rows as usize * self.cols as usize
    }
}

/// A key held down: the button of `layer` that got the press, and the input
/// that pressed it.
struct Held {
    layer: String,
    /// The button's script, which gets the release or `cancel`.
    scripted: bool,
    /// The action it ran: a key without a script is the same key as long as
    /// it runs the same action.
    action: Option<Action>,
    input: Input,
}

pub struct Engine {
    /// The profile with its generated layers filled in.
    profile: Profile,
    /// The profile as it was handed over, generated layers empty.
    given: Profile,
    stack: LayerStack,
    renderer: Renderer,
    platform: Arc<dyn Platform>,
    grid: Grid,
    /// Rendered images by hash of (appearance, size).
    cache: HashMap<u64, RgbaImage>,
    /// Hash of the image last handed out for each key; `None` forces a redraw.
    shown: Vec<Option<u64>>,
    /// Program → icon name, found in desktop entries once per program.
    program_icons: RefCell<HashMap<String, Option<String>>>,
    scripts: ScriptHost,
    /// Script sources used instead of the files, e.g. an editor's unsaved text.
    script_sources: HashMap<String, String>,
    /// Visible layers at the last tick: scripts redraw when they change.
    ticked_visible: Vec<String>,
    /// When to look again for missing secrets.
    secrets_retry: Option<Instant>,
    /// The window that has the focus, as reported by the desktop.
    window: Option<WindowInfo>,
    /// Layers the focus rules want shown: hidden when they stop matching. One
    /// that the user hides (directly or through a group) leaves the set; one
    /// that the rules' own group hides stays, and comes back when the layer
    /// that hid it goes.
    focus_shown: BTreeSet<String>,
    /// The layers the focus rules matched last time: only those that start
    /// matching are shown, so that one the user hid stays hidden while the
    /// application's context changes.
    focus_matched: BTreeSet<String>,
    /// The session is locked: keys do nothing, and nothing is launched or typed.
    locked: bool,
    /// Keys are rendered for the deck's screen (LUT, ClearType).
    device_colors: bool,
    /// Why the colour correction could not be loaded.
    color_errors: Vec<String>,
    /// Generated layers by name: the source and grid they were made from, and
    /// the layer or why there is none.
    generated: HashMap<String, (String, Grid, Result<Layer, String>)>,
    /// The rest of sequences paused by a `wait`, and when to resume them.
    waiting: Vec<(Instant, VecDeque<Action>)>,
    /// Keys held down, by position: the key that got the press, which gets
    /// the release even if another layer covers it meanwhile, and the input
    /// that pressed it, whose release alone ends the press.
    pressed: HashMap<Pos, Held>,
    /// Icons of the sites that keys without an icon open.
    favicons: Rc<Favicons>,
    /// Set when the program stops: nothing more is launched, opened or typed.
    stop: Option<Arc<AtomicBool>>,
    /// The connected application whose window has the focus.
    app: Option<FocusedApp>,
    /// Commands of the applications, by application; kept after they leave,
    /// for the icons of their keys.
    app_commands: HashMap<String, Vec<AppCommand>>,
    /// Application commands run since the daemon last took them.
    invocations: Vec<AppInvocation>,
}

impl Engine {
    pub fn new(profile: Profile, grid: Grid, platform: Box<dyn Platform>) -> Self {
        Self::with_network(profile, grid, platform, Network::Online)
    }

    /// An engine whose scripts reach the network as `network` says, from their
    /// first `init` on: [`Network::Offline`] for a simulation (a preview, a
    /// check), whose requests must not go out next to the deck's.
    pub fn with_network(
        profile: Profile,
        grid: Grid,
        platform: Box<dyn Platform>,
        network: Network,
    ) -> Self {
        Self::with_window(profile, grid, platform, network, None)
    }

    /// An engine started as the desktop is: `window` has the focus. The layers
    /// its focus shows are in the stack, and the keys of `grid` on the deck's
    /// screen, before the scripts' first `init`: a script that acts only when
    /// its key is shown sees whether it is, on the deck that is connected.
    pub fn with_window(
        profile: Profile,
        grid: Grid,
        platform: Box<dyn Platform>,
        network: Network,
        window: Option<WindowInfo>,
    ) -> Self {
        Self::build(profile, grid, platform, network, window, None)
    }

    /// [`Engine::new`] for a program that may be told to stop while the
    /// engine starts: once `stop` is set, no script runs any more and no
    /// action reaches the platform. It is looked at before each script's
    /// `init`, after the blocking work that comes before it (a secret read
    /// from the keyring), and before each action.
    pub fn with_stop(
        profile: Profile,
        grid: Grid,
        platform: Box<dyn Platform>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self::build(profile, grid, platform, Network::Online, None, Some(stop))
    }

    fn build(
        profile: Profile,
        grid: Grid,
        platform: Box<dyn Platform>,
        network: Network,
        window: Option<WindowInfo>,
        stop: Option<Arc<AtomicBool>>,
    ) -> Self {
        let stack = LayerStack::new(&profile);
        let renderer = Renderer::new(profile.settings.render.clone());
        let platform: Arc<dyn Platform> = Arc::from(platform);
        let mut scripts = ScriptHost::new();
        scripts.set_network(network);
        scripts.set_window(window.clone());
        let p = platform.clone();
        scripts.set_volume_query(Box::new(move |d| p.volume(d).map(|v| (v.level, v.muted))));
        let p = platform.clone();
        scripts.set_sleep_query(Box::new(move || p.sleep_inhibitors()));
        let p = platform.clone();
        scripts.set_secret_reader(Box::new(move |name| p.secret(name)));
        if let Some(stop) = &stop {
            scripts.set_stop(stop.clone());
        }
        let mut engine = Self {
            given: profile.clone(),
            profile,
            stack,
            renderer,
            platform,
            grid,
            cache: HashMap::new(),
            shown: vec![None; grid.key_count()],
            program_icons: RefCell::default(),
            scripts,
            script_sources: HashMap::new(),
            ticked_visible: Vec::new(),
            secrets_retry: None,
            window,
            focus_shown: BTreeSet::new(),
            focus_matched: BTreeSet::new(),
            locked: false,
            device_colors: false,
            color_errors: Vec::new(),
            generated: HashMap::new(),
            waiting: Vec::new(),
            pressed: HashMap::new(),
            favicons: Rc::default(),
            stop,
            app: None,
            app_commands: HashMap::new(),
            invocations: Vec::new(),
        };
        // As in a reload: generation, focus rules, then the scripts.
        engine.generate_layers();
        engine.apply_focus_rules();
        engine.bind_scripts();
        engine
    }

    /// The profile in use, generated layers included.
    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// Whether `p` is the profile last handed to the engine.
    pub fn uses_profile(&self, p: &Profile) -> bool {
        self.given == *p
    }

    pub fn stack(&self) -> &LayerStack {
        &self.stack
    }

    pub fn grid(&self) -> Grid {
        self.grid
    }

    /// Switches to another deck geometry; every key is redrawn.
    pub fn set_grid(&mut self, grid: Grid) {
        self.grid = grid;
        // The layers are generated again for this grid; the focus rules are
        // not applied again here (the stack, and the user's choices in it,
        // stay as they are): a generated layer whose `focus` depends on the
        // grid follows it at the next change of the active window.
        self.sync_scripts();
        self.invalidate();
    }

    /// Renders keys for the deck's screen, with the profile's LUT and ClearType
    /// (the daemon), or for a monitor (the editor). Every key is redrawn.
    pub fn set_device_colors(&mut self, on: bool) {
        self.device_colors = on;
        self.load_colors();
        self.cache.clear();
        self.invalidate();
    }

    fn load_colors(&mut self) {
        let dir = self.profile.dir.clone();
        self.color_errors = self
            .renderer
            .set_device_colors(self.device_colors.then_some(dir.as_path()));
        for e in &self.color_errors {
            tracing::warn!("{e}");
        }
    }

    /// Problems with the LUT or the ClearType pattern.
    pub fn color_errors(&self) -> &[String] {
        &self.color_errors
    }

    /// Forces every key to be handed out again by [`Engine::updates`].
    pub fn invalidate(&mut self) {
        self.shown = vec![None; self.grid.key_count()];
    }

    /// Replaces the profile, keeping the stack state of the layers that still exist.
    /// Icons are read again.
    pub fn reload(&mut self, profile: Profile) {
        if profile.settings.render != self.profile.settings.render {
            self.renderer = Renderer::new(profile.settings.render.clone());
            if let Some(dir) = self.favicons.dir() {
                self.renderer.set_downloads_dir(Some(dir.to_owned()));
            }
        } else {
            self.renderer.clear_cache();
        }
        self.stack.sync_with(&profile);
        self.given = profile.clone();
        self.profile = profile;
        self.load_colors();
        self.cache.clear();
        // Generators may list files that changed.
        self.generated.clear();
        self.program_icons.borrow_mut().clear();
        // The focus rules of generated layers are known once they are made,
        // and the scripts' `init` sees the layers they show.
        self.generate_layers();
        self.apply_focus_rules();
        self.bind_scripts();
        self.invalidate();
    }

    /// Replaces the profile after an edit made in memory: rendered images stay
    /// cached, since the files they come from did not change.
    pub fn set_profile(&mut self, profile: Profile) {
        let render_changed = profile.settings.render != self.profile.settings.render;
        if render_changed {
            self.renderer = Renderer::new(profile.settings.render.clone());
            self.cache.clear();
        }
        self.stack.sync_with(&profile);
        self.given = profile.clone();
        self.profile = profile;
        if render_changed {
            self.load_colors();
        }
        self.generate_layers();
        self.apply_focus_rules();
        self.bind_scripts();
    }

    /// The window that has the focus changed: layers linked to applications
    /// follow, scripts redraw.
    pub fn set_active_window(&mut self, window: Option<WindowInfo>) {
        let app = self.app.clone();
        self.set_focus(window, app);
    }

    /// The focused window and the connected application that owns it, applied
    /// together: the focus rules never see the new window with the previous
    /// application's context, which could show a layer for an instant and
    /// hide the other layers of its exclusive groups for good.
    pub fn set_focus(&mut self, window: Option<WindowInfo>, app: Option<FocusedApp>) {
        let (window_changed, app_changed) = (window != self.window, app != self.app);
        if !window_changed && !app_changed {
            return;
        }
        if window_changed {
            if let Some(w) = &window {
                tracing::debug!("focus : {} ({})", w.class, w.title);
            }
            self.window = window;
            self.scripts.set_window(self.window.clone());
        }
        if app_changed {
            if let Some(a) = &app {
                tracing::debug!("contexte de {} : {:?}", a.name, a.context);
            }
            self.app = app;
            self.share_app();
        }
        self.apply_focus_rules();
        self.scripts.tick_all_soon(Instant::now());
    }

    /// The connected application that owns the focused window, and what it
    /// reports: layers with a `context` follow, scripts redraw.
    pub fn set_focused_app(&mut self, app: Option<FocusedApp>) {
        let window = self.window.clone();
        self.set_focus(window, app);
    }

    pub fn focused_app(&self) -> Option<&FocusedApp> {
        self.app.as_ref()
    }

    /// The commands an application offers now. Keys that run one of them show
    /// its icon.
    pub fn set_app_commands(&mut self, app: &str, commands: Vec<AppCommand>) {
        if self.app_commands.get(app) == Some(&commands) {
            return;
        }
        self.app_commands.insert(app.to_owned(), commands);
        if self.app.as_ref().is_some_and(|a| a.name == app) {
            self.share_app();
            self.scripts.tick_all_soon(Instant::now());
        }
    }

    /// The commands of `app` known so far.
    pub fn app_commands(&self, app: &str) -> &[AppCommand] {
        self.app_commands.get(app).map_or(&[], Vec::as_slice)
    }

    /// Application commands that keys ran since the last call.
    pub fn take_app_invocations(&mut self) -> Vec<AppInvocation> {
        std::mem::take(&mut self.invocations)
    }

    /// Hands the focused application to the scripts, for `app.*`.
    fn share_app(&mut self) {
        let shared = self.app.as_ref().map(|a| {
            let commands = self.app_commands.get(&a.name).cloned().unwrap_or_default();
            (a.clone(), commands)
        });
        self.scripts.set_app(shared);
    }

    /// While the session is locked, keys are ignored and scripts cannot launch,
    /// open or type anything: nothing reaches the lock screen. Keys held are
    /// released.
    pub fn set_locked(&mut self, locked: bool) {
        if locked != self.locked {
            tracing::info!(
                "session {}",
                if locked {
                    "verrouillée : touches inactives"
                } else {
                    "déverrouillée"
                }
            );
            self.locked = locked;
        }
        if locked {
            self.release_all();
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn active_window(&self) -> Option<&WindowInfo> {
        self.window.as_ref()
    }

    /// Shows the layers whose `focus` names the active application and whose
    /// `context` its plugin's state meets; hides those it showed once they stop
    /// matching. Among the layers shown together, the narrowest go on top.
    fn apply_focus_rules(&mut self) {
        let matching = self.focus_matching();
        let gone: Vec<String> = self
            .focus_shown
            .iter()
            .filter(|n| !matching.contains(*n))
            .cloned()
            .collect();
        for name in gone {
            self.focus_shown.remove(&name);
            self.stack.apply(&self.profile, LayerOp::Hide, &name);
        }
        // Only the layers that start matching are shown: one the user hid while
        // it matched stays hidden, however often the application's context
        // changes, until it stops matching. `matching` goes from the broadest
        // to the narrowest: from the broadest newcomer on, the narrower layers
        // that are already shown go back above it.
        let specificity = |name: &str| {
            self.profile
                .layers
                .get(name)
                .map_or((0, 0), Layer::focus_specificity)
        };
        let fresh: Vec<&String> = matching
            .iter()
            .filter(|n| !self.focus_matched.contains(*n))
            .collect();
        let floor = fresh.first().map(|n| specificity(n));
        // A layer that starts matching while shown by hand stays the user's.
        let wanted: Vec<bool> = matching
            .iter()
            .map(|n| {
                self.focus_shown.contains(n) || (fresh.contains(&n) && !self.stack.is_visible(n))
            })
            .collect();
        for (i, name) in matching.iter().enumerate() {
            if !wanted[i] {
                if floor.is_some_and(|f| specificity(name) > f) {
                    self.stack.raise(name);
                }
                continue;
            }
            self.focus_shown.insert(name.clone());
            // A narrower wanted layer of one of its exclusive groups wins: this
            // one waits, hidden, and shows again once that one goes.
            let outranked = matching[i + 1..]
                .iter()
                .zip(&wanted[i + 1..])
                .any(|(other, w)| *w && self.shares_group(name, other));
            if outranked {
                continue;
            }
            if !self.stack.is_visible(name) {
                self.stack.apply(&self.profile, LayerOp::Show, name);
            } else if floor.is_some_and(|f| specificity(name) > f) {
                self.stack.raise(name);
            }
        }
        self.focus_matched = matching.into_iter().collect();
    }

    /// The layers whose `focus` names the active window and whose `context`
    /// the focused application meets, the narrowest last.
    fn focus_matching(&self) -> Vec<String> {
        let (window, app) = (self.window.as_ref(), self.app.as_ref());
        let mut matching: Vec<&Layer> = self
            .profile
            .layers
            .values()
            .filter(|l| {
                l.follows_focus()
                    && (l.focus.is_empty()
                        || window.is_some_and(|w| l.focus.iter().any(|p| w.matches(p))))
                    && (l.context.is_empty()
                        || app.is_some_and(|a| context_matches(&l.context, &a.context)))
            })
            .collect();
        matching.sort_by_key(|l| l.focus_specificity());
        matching.into_iter().map(|l| l.name.clone()).collect()
    }

    /// Uses `sources` instead of the script files of the same name (an editor's
    /// unsaved text); the other scripts are read from the profile.
    pub fn set_script_sources(&mut self, sources: HashMap<String, String>) {
        if sources != self.script_sources {
            self.script_sources = sources;
            self.sync_scripts();
        }
    }

    /// Fills the generated layers by running their scripts (`layers/<name>.luau`),
    /// again only when the source or the grid changed.
    fn generate_layers(&mut self) {
        let names: Vec<String> = self
            .profile
            .layers
            .values()
            .filter(|l| l.generated)
            .map(|l| l.name.clone())
            .collect();
        self.generated.retain(|n, _| names.contains(n));
        for name in names {
            let key = format!("{LAYERS_DIR}/{name}");
            let source = match self.script_sources.get(&key) {
                Some(s) => Ok(s.clone()),
                None => std::fs::read_to_string(self.profile.layer_script_path(&name))
                    .map_err(|e| format!("{key}.{SCRIPT_EXT} : {e}")),
            };
            let source = match source {
                Ok(s) => s,
                Err(e) => {
                    self.generated
                        .insert(name.clone(), (String::new(), self.grid, Err(e)));
                    continue;
                }
            };
            let fresh = self
                .generated
                .get(&name)
                .is_none_or(|(s, g, _)| *s != source || *g != self.grid);
            if fresh {
                let result = deckoder_script::generate_layer(
                    &name,
                    &source,
                    &self.profile.dir,
                    self.grid.rows,
                    self.grid.cols,
                );
                match &result {
                    Ok(l) => {
                        tracing::debug!("calque « {name} » généré : {} touches", l.buttons.len())
                    }
                    Err(e) => tracing::warn!("{e}"),
                }
                self.generated
                    .insert(name.clone(), (source, self.grid, result));
            }
            let content = match &self.generated[&name].2 {
                Ok(l) => l.clone(),
                Err(_) => Layer {
                    name: name.clone(),
                    generated: true,
                    ..Default::default()
                },
            };
            self.profile.layers.insert(name, content);
        }
    }

    /// The button type a script declares, once a button uses it.
    pub fn button_type(&self, script: &str) -> Option<&deckoder_script::ButtonType> {
        self.scripts.button_type(script)
    }

    /// Loads the scripts the buttons use, reloading those whose source changed.
    /// Generated layers are made first: their buttons may use scripts too.
    pub fn sync_scripts(&mut self) {
        self.generate_layers();
        self.bind_scripts();
    }

    /// [`Engine::sync_scripts`] once the layers are generated. The scripts
    /// learn which keys are on the deck's screen before any `init` runs: an
    /// `init` reads `key.hidden` of the stack and profile in use, not of the
    /// previous ones.
    fn bind_scripts(&mut self) {
        self.update_shown(Instant::now());
        let bindings: Vec<Binding> = self
            .profile
            .layers
            .values()
            .flat_map(|l| {
                l.buttons.iter().filter_map(|(pos, b)| {
                    Some(Binding {
                        layer: l.name.clone(),
                        pos: *pos,
                        script: b.script.clone()?,
                        params: b.params.clone(),
                    })
                })
            })
            .collect();
        let (profile, sources) = (&self.profile, &self.script_sources);
        let read = |name: &str| -> Result<String, String> {
            if !valid_layer_name(name) {
                return Err(format!("nom de script invalide : « {name} »"));
            }
            if let Some(s) = sources.get(name) {
                return Ok(s.clone());
            }
            std::fs::read_to_string(profile.script_path(name))
                .map_err(|e| format!("{SCRIPTS_DIR}/{name}.{SCRIPT_EXT} : {e}"))
        };
        let visible = self.stack.visible();
        self.scripts.sync(&bindings, &read, &visible);
        self.forget_gone_presses();
        // A secret not found, e.g. in a locked keyring, is looked for again later.
        self.secrets_retry = self
            .scripts
            .secrets_missing()
            .then(|| Instant::now() + SECRETS_RETRY);
        self.apply_script_effects();
    }

    /// Tells the scripts which of their keys are on the deck's screen.
    fn update_shown(&mut self, now: Instant) {
        let shown = (0..self.grid.key_count())
            .map(|i| Pos::from_index(i, self.grid.cols))
            .filter_map(|pos| match self.stack.resolve(&self.profile, pos) {
                Cell::Button { layer, button } if button.script.is_some() => {
                    Some((layer.name.clone(), pos))
                }
                _ => None,
            })
            .collect();
        self.scripts.set_shown(shown, now);
    }

    /// Runs the script ticks that are due. Returns whether a key may have changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        if self.secrets_retry.is_some_and(|t| t <= now) {
            self.sync_scripts();
        }
        let visible = self.stack.visible();
        if visible != self.ticked_visible {
            self.update_shown(now);
            self.scripts.tick_all_soon(now);
            self.ticked_visible = visible.clone();
        }
        let changed = self.scripts.tick(now, &visible);
        let resumed = self.resume_sequences(now);
        // A site's icon may replace an older file of the same name.
        let icons = self.favicons.poll();
        if icons {
            self.renderer.clear_cache();
            self.cache.clear();
            self.invalidate();
        }
        self.apply_script_effects() || changed || resumed || icons
    }

    /// Runs the sequences whose `wait` is over; true if there were any.
    fn resume_sequences(&mut self, now: Instant) -> bool {
        let (due, later) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition::<Vec<_>, _>(|(at, _)| *at <= now);
        self.waiting = later;
        let any = !due.is_empty();
        for (_, steps) in due {
            self.run_steps(steps, now);
        }
        any
    }

    /// Runs `steps` in order, until a `wait` puts the rest aside. A nested
    /// sequence runs in its place: its `wait` pauses what follows it too.
    fn run_steps(&mut self, mut steps: VecDeque<Action>, now: Instant) {
        while let Some(action) = steps.pop_front() {
            match action {
                Action::Sequence { actions } => {
                    for a in actions.into_iter().rev() {
                        steps.push_front(a);
                    }
                }
                Action::Wait { seconds } => {
                    let Some(at) = wait_until(now, seconds) else {
                        tracing::warn!("attente de {seconds} s invalide : fin de la séquence");
                        return;
                    };
                    self.waiting.push((at, steps));
                    return;
                }
                action => self.run(&action),
            }
        }
    }

    /// When [`Engine::tick`] has work to do next.
    pub fn next_tick(&self) -> Option<Instant> {
        let waits = self.waiting.iter().map(|(at, _)| *at);
        let icons = self.favicons.busy().then(|| Instant::now() + FAVICON_POLL);
        self.scripts
            .next_deadline()
            .into_iter()
            .chain(waits)
            .chain(icons)
            .chain(self.secrets_retry)
            .min()
    }

    /// Current script problems.
    pub fn script_errors(&self) -> Vec<ScriptError> {
        let mut out: Vec<ScriptError> = self
            .generated
            .iter()
            .filter_map(|(name, (_, _, r))| {
                Some(ScriptError {
                    script: format!("{LAYERS_DIR}/{name}"),
                    key: None,
                    message: r.as_ref().err()?.clone(),
                })
            })
            .collect();
        out.sort_by(|a, b| a.script.cmp(&b.script));
        out.extend(self.scripts.errors());
        out
    }

    /// Recent `print` output of the scripts.
    pub fn script_log(&self) -> Vec<String> {
        self.scripts.log()
    }

    pub fn clear_script_log(&self) {
        self.scripts.clear_log();
    }

    /// Runs the actions scripts asked for; true if there were any.
    fn apply_script_effects(&mut self) -> bool {
        let effects = self.scripts.take_effects();
        for a in &effects {
            self.run(a);
        }
        !effects.is_empty()
    }

    fn shares_group(&self, a: &str, b: &str) -> bool {
        self.profile
            .groups_of(a)
            .any(|members| members.iter().any(|m| m == b))
    }

    /// After the user changed the stack (`before`: the layers visible until
    /// then): those it hid, directly or through a group, are no more the
    /// focus rules' to show again. One that was waiting hidden already, behind
    /// a narrower layer of its group, still waits, and shows at once if the
    /// user just hid that narrower layer; unless the user just showed another
    /// layer of that group: their choice wins.
    fn user_changed_stack(&mut self, before: &[String]) {
        let shown_now: Vec<String> = self
            .stack
            .visible()
            .into_iter()
            .filter(|n| !before.contains(n))
            .collect();
        let wanted: Vec<String> = self.focus_shown.iter().cloned().collect();
        for n in wanted {
            let visible = self.stack.is_visible(&n);
            let hidden_by_user = !visible && before.contains(&n);
            let replaced = !visible && shown_now.iter().any(|s| self.shares_group(&n, s));
            if hidden_by_user || replaced {
                self.focus_shown.remove(&n);
            }
        }
        self.apply_focus_rules();
    }

    pub fn stack_mut(&mut self) -> &mut LayerStack {
        &mut self.stack
    }

    /// Changes the visibility of a layer, as a `layer` action would.
    pub fn layer_op(&mut self, op: LayerOp, name: &str) {
        let before = self.stack.visible();
        self.stack.apply(&self.profile, op, name);
        self.user_changed_stack(&before);
    }

    /// Takes the layer stack reported by another engine (the daemon).
    pub fn restore_stack(&mut self, order: &[String], visible: &[String]) {
        let before = self.stack.visible();
        self.stack.restore(&self.profile, order, visible);
        self.user_changed_stack(&before);
    }

    /// Name of the layer that shows `pos`, if any.
    pub fn layer_at(&self, pos: Pos) -> Option<&str> {
        match self.stack.resolve(&self.profile, pos) {
            Cell::Empty => None,
            Cell::Blank { layer } | Cell::Button { layer, .. } => Some(&layer.name),
        }
    }

    /// Renders an appearance outside the deck, e.g. for an editor's palette.
    pub fn render(&mut self, appearance: &Appearance) -> RgbaImage {
        let hash = self.hash(&Some(appearance.clone()), false);
        self.image_for(hash, Some(appearance), false).clone()
    }

    /// Forgets the presses of keys that are no longer the ones pressed: a
    /// script key whose binding was rebuilt or removed (its press was called
    /// off by the scripts' sync), a key without a script removed, given a
    /// script or another action. The key is free for any input; the release of
    /// the input that pressed it ends nothing.
    fn forget_gone_presses(&mut self) {
        let (profile, scripts) = (&self.profile, &self.scripts);
        self.pressed.retain(|pos, held| {
            if held.scripted {
                return scripts.is_held(&held.layer, *pos);
            }
            profile
                .layers
                .get(&held.layer)
                .and_then(|l| l.buttons.get(pos))
                .is_some_and(|b| b.script.is_none() && b.action == held.action)
        });
    }

    /// A key of the deck went down, by device index.
    pub fn key_down(&mut self, index: usize) {
        if index < self.grid.key_count() {
            self.press_from(Input::Deck, Pos::from_index(index, self.grid.cols));
        }
    }

    /// A key of the deck went up, by device index.
    pub fn key_up(&mut self, index: usize) {
        if index < self.grid.key_count() {
            self.release_from(Input::Deck, Pos::from_index(index, self.grid.cols));
        }
    }

    /// [`Engine::press_from`] the deck.
    pub fn press(&mut self, pos: Pos) {
        self.press_from(Input::Deck, pos);
    }

    /// [`Engine::release_from`] the deck.
    pub fn release(&mut self, pos: Pos) {
        self.release_from(Input::Deck, pos);
    }

    /// Runs the action of the key shown at `pos`, then its script's `press`;
    /// the press is `input`'s until it releases it, script or not. While
    /// another input holds the key at `pos`, its presses there are ignored:
    /// the key is already down, and only the input holding it ends that
    /// press. The same input pressing again without its release (a key-up
    /// lost) calls off the key it pressed first, whatever is shown there now.
    pub fn press_from(&mut self, input: Input, pos: Pos) {
        if self.locked {
            return;
        }
        if let Some(held) = self.pressed.get(&pos)
            && held.input != input
        {
            tracing::debug!(
                "touche {pos} déjà tenue par {:?} : appui de {input:?} ignoré",
                held.input
            );
            return;
        }
        // No release was seen: the earlier press is called off, not released.
        self.cancel_where(|i| i == input, Some(pos));
        let held = match self.stack.resolve(&self.profile, pos) {
            Cell::Button { button, layer } => {
                tracing::debug!("touche {pos} → calque « {} »", layer.name);
                Some(Held {
                    layer: layer.name.clone(),
                    scripted: button.script.is_some(),
                    action: button.action.clone(),
                    input,
                })
            }
            _ => None,
        };
        let Some(held) = held else {
            return;
        };
        let (layer, scripted, action) = (held.layer.clone(), held.scripted, held.action.clone());
        self.pressed.insert(pos, held);
        if let Some(action) = action {
            self.run(&action);
        }
        if scripted {
            let visible = self.stack.visible();
            self.scripts.press(&layer, pos, &visible);
            self.apply_script_effects();
        }
    }

    /// `input` released `pos`: calls the `release` of the script whose key got
    /// its press there, even if another layer shows there now. Nothing if the
    /// press there is another input's, e.g. the editor's while the deck's own
    /// press of that key was ignored.
    pub fn release_from(&mut self, input: Input, pos: Pos) {
        match self.pressed.get(&pos) {
            Some(held) if held.input == input => {}
            _ => return,
        }
        let held = self.pressed.remove(&pos).expect("checked above");
        if held.scripted {
            let visible = self.stack.visible();
            self.scripts.release(&held.layer, pos, &visible);
            self.apply_script_effects();
        }
    }

    /// Calls off the presses `input` holds, e.g. because the editor that made
    /// them went away or the deck was unplugged: their scripts get `cancel`
    /// instead of `release`. Other inputs keep theirs.
    pub fn cancel_from(&mut self, input: Input) {
        self.cancel_where(|i| i == input, None);
    }

    /// Calls off every press held, e.g. when the session locks: no script stays
    /// in a long press, and none acts as if its key were released; each gets
    /// `cancel` instead of `release`.
    pub fn release_all(&mut self) {
        self.cancel_where(|_| true, None);
    }

    /// Calls off the presses held by an input `owned` accepts, at `only` or
    /// everywhere: their scripts get `cancel`.
    fn cancel_where(&mut self, owned: impl Fn(Input) -> bool, only: Option<Pos>) {
        let mut held: Vec<Pos> = self
            .pressed
            .iter()
            .filter(|(pos, h)| owned(h.input) && only.is_none_or(|p| p == **pos))
            .map(|(pos, _)| *pos)
            .collect();
        held.sort();
        let visible = self.stack.visible();
        let mut cancelled = false;
        for pos in held {
            let h = self.pressed.remove(&pos).expect("listed above");
            if h.scripted {
                self.scripts.cancel(&h.layer, pos, &visible);
                cancelled = true;
            }
        }
        if cancelled {
            self.apply_script_effects();
        }
    }

    /// The script problem of the key shown at `pos`.
    pub fn script_error(&self, pos: Pos) -> Option<&str> {
        match self.stack.resolve(&self.profile, pos) {
            Cell::Button { button, layer } if button.script.is_some() => {
                self.scripts.error(&layer.name, pos)
            }
            _ => None,
        }
    }

    /// Whether the program asked to stop (see [`Engine::with_stop`]).
    pub fn stopping(&self) -> bool {
        self.stop.as_ref().is_some_and(|s| s.load(Ordering::SeqCst))
    }

    fn run(&mut self, action: &Action) {
        if self.stopping() {
            tracing::info!("arrêt demandé : action ignorée");
            return;
        }
        if self.locked
            && !matches!(
                action,
                Action::Layer { .. }
                    | Action::UnstackTo { .. }
                    | Action::Volume { .. }
                    | Action::Wait { .. }
            )
        {
            tracing::info!("session verrouillée : action ignorée");
            return;
        }
        match action {
            Action::Launch {
                program,
                args,
                mode,
                working_dir,
            } => {
                let req = LaunchRequest {
                    program: program.clone(),
                    args: args.clone(),
                    mode: *mode,
                    working_dir: working_dir.clone(),
                };
                if let Err(e) = self.platform.launch(&req) {
                    tracing::warn!("{e}");
                }
            }
            Action::Open { target, browser } => {
                let browser = match browser.as_slice() {
                    [] => self.profile.settings.browser.as_slice(),
                    own => own,
                };
                let r = match browser.split_first() {
                    Some((program, args)) if is_web_url(target) => {
                        self.platform.launch(&LaunchRequest {
                            program: program.clone(),
                            args: args.iter().cloned().chain([target.clone()]).collect(),
                            mode: LaunchMode::Multiple,
                            working_dir: None,
                        })
                    }
                    _ => self.platform.open(target),
                };
                if let Err(e) = r {
                    tracing::warn!("{e}");
                }
            }
            Action::Layer { op, layer } => {
                let before = self.stack.visible();
                self.stack.apply(&self.profile, *op, layer);
                self.user_changed_stack(&before);
            }
            Action::UnstackTo { layer, included } => {
                let before = self.stack.visible();
                self.stack.unstack_to(layer, *included);
                self.user_changed_stack(&before);
            }
            Action::Keys { keys } => {
                if let Err(e) = self.platform.keys(keys) {
                    tracing::warn!("{e}");
                }
            }
            Action::Type { text } => {
                for part in typed_parts(text) {
                    let r = match &part {
                        Typed::Text(t) => self.platform.type_text(t),
                        Typed::Keys(k) => self.platform.keys(k),
                    };
                    if let Err(e) = r {
                        tracing::warn!("{e}");
                        break;
                    }
                }
            }
            Action::Volume { device, change } => {
                if let Err(e) = self.platform.set_volume(*device, *change) {
                    tracing::warn!("{e}");
                }
            }
            Action::Sequence { actions } => {
                self.run_steps(actions.iter().cloned().collect(), Instant::now())
            }
            Action::Wait { .. } => {}
            Action::App { app, command, args } => self.invocations.push(AppInvocation {
                app: app.clone(),
                command: command.clone(),
                args: args.clone(),
            }),
        }
    }

    /// Looks for the icons of web sites in `dir`, downloading the missing ones.
    pub fn enable_favicons(&mut self, dir: PathBuf) {
        // Downloaded SVGs may not read local files, wherever they are stored.
        self.renderer.set_downloads_dir(Some(dir.clone()));
        self.favicons = Rc::new(Favicons::new(Some(dir)));
        self.invalidate();
    }

    /// The icons of web sites, shared with the editor's widgets.
    pub fn favicons(&self) -> Rc<Favicons> {
        self.favicons.clone()
    }

    /// Whether the scripts' requests are sent from now on; offline, every one
    /// (`init`, `tick`, presses, callbacks) is answered with a failure. For
    /// the editor's preview while the deck runs the same keys for real.
    pub fn set_network(&mut self, network: Network) {
        self.scripts.set_network(network);
    }

    /// Reads the secrets of the keyring again, e.g. after the editor stored one.
    pub fn forget_secrets(&mut self) {
        self.scripts.forget_secrets();
        self.sync_scripts();
    }

    /// Downloads the icon of `url`'s site again; the keys follow once it is there.
    pub fn refresh_favicon(&mut self, url: &str) {
        self.favicons.refresh(url);
        self.favicons.take_requested();
    }

    /// Appearance of `pos` after composition, with automatic icons: a launcher
    /// without an icon shows its program's icon, a web page its site's icon,
    /// else a browser icon.
    pub fn appearance(&self, pos: Pos) -> Option<Appearance> {
        let mut a = self.stack.appearance(&self.profile, pos)?;
        if let Cell::Button { button, layer } = self.stack.resolve(&self.profile, pos)
            && button.script.is_some()
            && let Some(over) = self.scripts.overlay(&layer.name, pos)
        {
            a = a.overlay(over);
        }
        if a.icon.is_none()
            && let Cell::Button { button, .. } = self.stack.resolve(&self.profile, pos)
        {
            a.icon = match &button.action {
                Some(Action::Launch { program, .. }) => self.program_icon(program),
                Some(Action::Open { target, .. }) if target.contains("://") => {
                    Some(self.favicons.icon(target).map_or_else(
                        || "internet-web-browser".into(),
                        |p| p.display().to_string(),
                    ))
                }
                Some(Action::App { app, command, .. }) => self
                    .app_commands(app)
                    .iter()
                    .find(|c| c.id == *command)
                    .and_then(|c| c.icon.clone()),
                _ => None,
            };
        }
        Some(a)
    }

    /// Icon of a program from its desktop entry, else its executable name.
    fn program_icon(&self, program: &str) -> Option<String> {
        let mut icons = self.program_icons.borrow_mut();
        icons
            .entry(program.to_owned())
            .or_insert_with(|| {
                deckoder_platform::program_icon(program).or_else(|| {
                    Path::new(program)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_owned)
                })
            })
            .clone()
    }

    /// Image of the key at `pos`; transparent where nothing covers it.
    pub fn key_image(&mut self, pos: Pos) -> RgbaImage {
        let appearance = self.appearance(pos);
        let marked = self.script_error(pos).is_some();
        let hash = self.hash(&appearance, marked);
        self.image_for(hash, appearance.as_ref(), marked).clone()
    }

    /// Keys whose image changed since the last call, by device index.
    pub fn updates(&mut self) -> Vec<(usize, RgbaImage)> {
        let mut out = Vec::new();
        for i in 0..self.grid.key_count() {
            let pos = Pos::from_index(i, self.grid.cols);
            let appearance = self.appearance(pos);
            let marked = self.script_error(pos).is_some();
            let hash = self.hash(&appearance, marked);
            if self.shown[i] != Some(hash) {
                self.shown[i] = Some(hash);
                out.push((i, self.image_for(hash, appearance.as_ref(), marked).clone()));
            }
        }
        out
    }

    /// The whole deck as one picture, keys on a dark panel.
    pub fn snapshot(&mut self) -> RgbaImage {
        let k = self.grid.key_size;
        let gap = (k / 6).max(2);
        let w = self.grid.cols as u32 * (k + gap) + gap;
        let h = self.grid.rows as u32 * (k + gap) + gap;
        let mut panel = RgbaImage::from_pixel(w, h, Rgba([32, 32, 36, 255]));
        for row in 0..self.grid.rows {
            for col in 0..self.grid.cols {
                let pos = Pos::new(row, col);
                let x = gap + col as u32 * (k + gap);
                let y = gap + row as u32 * (k + gap);
                let img = if self.appearance(pos).is_some() {
                    self.key_image(pos)
                } else {
                    RgbaImage::from_pixel(k, k, Rgba([0, 0, 0, 255]))
                };
                image::imageops::overlay(&mut panel, &img, x as i64, y as i64);
            }
        }
        panel
    }

    /// Images kept rendered before the cache is trimmed.
    fn max_cached(&self) -> usize {
        self.grid.key_count() * 4 + 32
    }

    fn hash(&self, a: &Option<Appearance>, marked: bool) -> u64 {
        let mut h = DefaultHasher::new();
        a.hash(&mut h);
        marked.hash(&mut h);
        self.grid.key_size.hash(&mut h);
        h.finish()
    }

    fn image_for(&mut self, hash: u64, a: Option<&Appearance>, marked: bool) -> &RgbaImage {
        // Keys that change often (clocks, scripts) would fill the cache: past a
        // few images per key, only the ones on the keys stay.
        if !self.cache.contains_key(&hash) && self.cache.len() >= self.max_cached() {
            let shown: BTreeSet<u64> = self.shown.iter().flatten().copied().collect();
            self.cache.retain(|h, _| shown.contains(h));
        }
        let size = self.grid.key_size;
        let (renderer, dir) = (&mut self.renderer, &self.profile.dir);
        self.cache.entry(hash).or_insert_with(|| match a {
            None => RgbaImage::new(size, size),
            Some(a) => {
                let r = renderer.render_marked(a, dir, size, marked);
                for w in r.warnings {
                    tracing::warn!("{w}");
                }
                r.image
            }
        })
    }
}

/// When a `wait` of `seconds` started at `now` ends, at most
/// [`MAX_WAIT_SECONDS`] later; `None` for NaN or an infinity.
fn wait_until(now: Instant, seconds: f64) -> Option<Instant> {
    if !seconds.is_finite() {
        return None;
    }
    now.checked_add(Duration::from_secs_f64(
        seconds.clamp(0.0, MAX_WAIT_SECONDS),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deckoder_model::{Button, DeckSettings, Layer, LayerOp};
    use deckoder_platform::RecordingPlatform;
    use std::sync::Arc;

    struct Shared(Arc<RecordingPlatform>);

    impl Platform for Shared {
        fn launch(&self, req: &LaunchRequest) -> Result<(), deckoder_platform::PlatformError> {
            self.0.launch(req)
        }
        fn open(&self, target: &str) -> Result<(), deckoder_platform::PlatformError> {
            self.0.open(target)
        }
        fn keys(&self, spec: &str) -> Result<(), deckoder_platform::PlatformError> {
            self.0.keys(spec)
        }
        fn type_text(&self, text: &str) -> Result<(), deckoder_platform::PlatformError> {
            self.0.type_text(text)
        }
        fn set_volume(
            &self,
            device: deckoder_model::AudioDevice,
            change: deckoder_model::VolumeChange,
        ) -> Result<(), deckoder_platform::PlatformError> {
            self.0.set_volume(device, change)
        }
        fn volume(&self, device: deckoder_model::AudioDevice) -> Option<deckoder_platform::Volume> {
            self.0.volume(device)
        }
        fn secret(&self, name: &str) -> Result<Option<String>, String> {
            self.0.secret(name)
        }
    }

    fn button(action: Action) -> Button {
        Button {
            action: Some(action),
            ..Default::default()
        }
    }

    fn profile() -> Profile {
        let mut main = Layer {
            name: "Main".into(),
            fill: vec!["1,1-3,8".parse().unwrap()],
            ..Default::default()
        };
        main.buttons.insert(
            "1,1".parse().unwrap(),
            button(Action::Launch {
                program: "kate".into(),
                args: vec![],
                mode: Default::default(),
                working_dir: None,
            }),
        );
        let mut menu = Layer {
            name: "Menu".into(),
            fill: vec!["4,1-4,8".parse().unwrap()],
            ..Default::default()
        };
        menu.buttons.insert(
            "4,2".parse().unwrap(),
            button(Action::Layer {
                op: LayerOp::Toggle,
                layer: "Dev".into(),
            }),
        );
        let mut dev = Layer {
            name: "Dev".into(),
            fill: vec!["2,1-2,8".parse().unwrap()],
            ..Default::default()
        };
        dev.buttons.insert(
            "2,1".parse().unwrap(),
            button(Action::Open {
                target: "https://example.org".into(),
                browser: vec![],
            }),
        );
        Profile {
            dir: ".".into(),
            settings: DeckSettings {
                stack: vec!["Main".into(), "Menu".into()],
                ..Default::default()
            },
            layers: [main, menu, dev]
                .into_iter()
                .map(|l| (l.name.clone(), l))
                .collect(),
        }
    }

    fn engine() -> (Engine, Arc<RecordingPlatform>) {
        let rec = Arc::new(RecordingPlatform::default());
        let grid = Grid {
            rows: 4,
            cols: 8,
            key_size: 24,
        };
        (
            Engine::new(profile(), grid, Box::new(Shared(rec.clone()))),
            rec,
        )
    }

    #[test]
    fn first_update_draws_every_key_then_only_changes() {
        let (mut e, _) = engine();
        assert_eq!(e.updates().len(), 32);
        assert!(e.updates().is_empty());
        // Menu 4,2 toggles Dev, which only covers row 2.
        e.key_down(Pos::new(3, 1).index(8));
        assert!(e.stack().is_visible("Dev"));
        let changed: Vec<usize> = e.updates().into_iter().map(|(i, _)| i).collect();
        assert_eq!(
            changed,
            vec![8],
            "only 2,1 changes: Dev's button replaces a blank"
        );
    }

    #[test]
    fn actions_reach_the_platform() {
        let (mut e, rec) = engine();
        e.press("1,1".parse().unwrap());
        assert_eq!(rec.launched.lock().unwrap()[0].program, "kate");
        e.press("4,2".parse().unwrap());
        e.press("2,1".parse().unwrap());
        assert_eq!(
            rec.opened.lock().unwrap().as_slice(),
            ["https://example.org"]
        );
        // Empty and blank keys do nothing.
        e.press("3,3".parse().unwrap());
        e.press("1,8".parse().unwrap());
    }

    #[test]
    fn launcher_without_icon_uses_program_icon() {
        let (e, _) = engine();
        let a = e.appearance("1,1".parse().unwrap()).unwrap();
        assert_eq!(a.icon.as_deref(), Some("kate"));
        assert!(
            e.appearance("4,8".parse().unwrap()).is_some(),
            "blank in fill"
        );
        let mut p = profile();
        p.settings.stack = vec!["Menu".into()];
        let e2 = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        assert!(
            e2.appearance("1,1".parse().unwrap()).is_none(),
            "nothing covers it"
        );
    }

    #[test]
    fn reload_keeps_visible_layers_and_redraws_all() {
        let (mut e, _) = engine();
        e.updates();
        e.press("4,2".parse().unwrap());
        e.reload(profile());
        assert!(e.stack().is_visible("Dev"));
        assert_eq!(e.updates().len(), 32);
    }

    #[test]
    fn generated_layers_come_from_their_script() {
        let mut p = profile();
        p.layers.insert(
            "Pavé".into(),
            Layer {
                name: "Pavé".into(),
                generated: true,
                ..Default::default()
            },
        );
        p.settings.stack.push("Pavé".into());
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        assert!(e.script_errors()[0].script == "layers/Pavé", "file missing");
        e.set_script_sources(HashMap::from([(
            "layers/Pavé".to_string(),
            r#"local b = {}
            for c = 1, layer.cols do
                b[pos(2, c)] = { text = tostring(c), action = { type = "keys", keys = tostring(c % 10) } }
            end
            return { buttons = b }"#
                .to_string(),
        )]));
        assert!(e.script_errors().is_empty(), "{:?}", e.script_errors());
        assert_eq!(e.profile().layers["Pavé"].buttons.len(), 8);
        e.press("2,3".parse().unwrap());
        assert_eq!(rec.keys.lock().unwrap().as_slice(), ["3"]);
        // An edit of the profile in memory keeps the generated content.
        let mut p2 = e.profile().clone();
        p2.layers.get_mut("Pavé").unwrap().buttons.clear();
        e.set_profile(p2);
        assert_eq!(e.profile().layers["Pavé"].buttons.len(), 8);
    }

    /// A `secret` parameter holds a name; the script sees the keyring's value,
    /// or nothing and an error while the keyring lacks it.
    #[test]
    fn secret_params_come_from_the_keyring() {
        let mut p = profile();
        let at: Pos = "2,2".parse().unwrap();
        let mut b = Button {
            script: Some("s".into()),
            ..Default::default()
        };
        b.params
            .insert("jeton".into(), toml::Value::String("pve".into()));
        p.layers.get_mut("Main").unwrap().buttons.insert(at, b);
        let rec = Arc::new(RecordingPlatform::default());
        *rec.secrets.lock().unwrap() = Some(HashMap::new());
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        e.set_script_sources(HashMap::from([(
            "s".to_string(),
            r#"return {
                button = { label = "S", params = { { name = "jeton", kind = "secret" } } },
                tick = function(key) key.text = key.params.jeton or "aucun" end,
            }"#
            .to_string(),
        )]));
        let text = |e: &Engine| e.scripts.overlay("Main", at).and_then(|a| a.text.clone());
        e.tick(Instant::now());
        assert_eq!(text(&e).as_deref(), Some("aucun"));
        let errors = e.script_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .message
                .contains("secret « pve » absent du trousseau")
        );
        assert!(e.next_tick().is_some(), "looked for again later");
        // Stored in the keyring: the editor says so.
        rec.secrets
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .insert("pve".into(), "abc".into());
        e.forget_secrets();
        e.tick(Instant::now());
        assert_eq!(text(&e).as_deref(), Some("abc"));
        assert!(e.script_errors().is_empty(), "{:?}", e.script_errors());
        assert!(e.secrets_retry.is_none());
    }

    /// A script key on a hidden layer, or covered by another layer, keeps the
    /// hidden pace of its script, here a pause; it ticks again once shown.
    #[test]
    fn hidden_script_keys_pause() {
        let mut p = profile();
        let at: Pos = "2,2".parse().unwrap();
        let b = Button {
            script: Some("n".into()),
            ..Default::default()
        };
        p.layers.get_mut("Dev").unwrap().buttons.insert(at, b);
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        e.set_script_sources(HashMap::from([(
            "n".to_string(),
            "return { every = 0.05, every_hidden = false,
                tick = function(key) key.state.n = (key.state.n or 0) + 1; key.text = tostring(key.state.n) end }"
                .to_string(),
        )]));
        let text = |e: &Engine| {
            e.scripts
                .overlay("Dev", at)
                .and_then(|a| a.text.clone())
                .unwrap_or_default()
        };
        // Dev is hidden from the start: no tick at all.
        let now = Instant::now();
        e.tick(now);
        e.tick(now + Duration::from_millis(100));
        let paused = text(&e);
        assert_eq!(paused, "", "never ticked while hidden");
        assert!(e.next_tick().is_none(), "nothing left to tick");
        e.tick(now + Duration::from_secs(1));
        assert_eq!(text(&e), paused);
        // Shown: it ticks again, at its own pace.
        e.layer_op(LayerOp::Show, "Dev");
        e.tick(Instant::now());
        assert_ne!(text(&e), paused);
        assert!(e.next_tick().is_some());
    }

    #[test]
    fn scripted_key_draws_reacts_and_reports_errors() {
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            "1,2".parse().unwrap(),
            Button {
                script: Some("bascule".into()),
                ..Default::default()
            },
        );
        let rec = Arc::new(RecordingPlatform::default());
        let grid = Grid {
            rows: 4,
            cols: 8,
            key_size: 24,
        };
        let mut e = Engine::new(p, grid, Box::new(Shared(rec)));
        let key: Pos = "1,2".parse().unwrap();
        assert!(
            e.script_errors()[0]
                .message
                .contains("scripts/bascule.luau")
        );
        assert!(e.script_error(key).is_some());

        e.set_script_sources(HashMap::from([(
            "bascule".to_string(),
            r#"return {
                tick = function(key)
                    key.text = if deck.visible("Dev") then "Dev" else "—"
                end,
                press = function(key) deck.toggle("Dev"); key.text = "…" end,
            }"#
            .to_string(),
        )]));
        assert!(e.script_errors().is_empty());
        e.updates();
        e.tick(Instant::now());
        assert_eq!(e.appearance(key).unwrap().text.as_deref(), Some("—"));
        assert_eq!(e.updates().len(), 1, "only the scripted key changed");

        e.press(key);
        assert!(e.stack().is_visible("Dev"), "deck.toggle ran");
        e.tick(Instant::now());
        assert_eq!(e.appearance(key).unwrap().text.as_deref(), Some("Dev"));
        // Another key hides Dev: the script redraws.
        e.press("4,2".parse().unwrap());
        e.tick(Instant::now());
        assert_eq!(e.appearance(key).unwrap().text.as_deref(), Some("—"));

        e.set_script_sources(HashMap::from([(
            "bascule".to_string(),
            "return { tick = function(key) error('cassé') end }".to_string(),
        )]));
        e.updates();
        e.tick(Instant::now());
        assert!(e.script_error(key).unwrap().contains("cassé"));
        assert_eq!(e.updates().len(), 1, "the error mark redraws the key");
    }

    /// `init` reads `key.hidden` of the stack in use: at startup (Dev hidden),
    /// after a profile change (a new key on a shown layer), and with the layers
    /// the focus shows.
    #[test]
    fn init_sees_the_keys_on_the_deck() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(SCRIPTS_DIR)).unwrap();
        std::fs::write(
            dir.path().join(SCRIPTS_DIR).join("v.luau"),
            "return { init = function(key) key.state.vu = key.hidden end,
                tick = function(key) key.text = tostring(key.state.vu) end }",
        )
        .unwrap();
        let script = || Button {
            script: Some("v".into()),
            ..Default::default()
        };
        let mut p = profile();
        p.dir = dir.path().to_owned();
        p.layers
            .get_mut("Main")
            .unwrap()
            .buttons
            .insert("2,3".parse().unwrap(), script());
        p.layers
            .get_mut("Dev")
            .unwrap()
            .buttons
            .insert("2,2".parse().unwrap(), script());
        let mut e = Engine::new(p.clone(), Grid::XL, Box::new(RecordingPlatform::default()));
        let seen = |e: &mut Engine, layer: &str, at: &str| {
            e.tick(Instant::now());
            e.scripts
                .overlay(layer, at.parse().unwrap())
                .and_then(|a| a.text.clone())
        };
        assert!(e.script_errors().is_empty(), "{:?}", e.script_errors());
        assert_eq!(seen(&mut e, "Main", "2,3").as_deref(), Some("false"));
        assert_eq!(seen(&mut e, "Dev", "2,2").as_deref(), Some("true"));
        // A new key of a shown layer, in a changed profile.
        p.layers
            .get_mut("Main")
            .unwrap()
            .buttons
            .insert("2,4".parse().unwrap(), script());
        e.set_profile(p.clone());
        assert_eq!(seen(&mut e, "Main", "2,4").as_deref(), Some("false"));
        // A layer the focus shows, in a changed profile: on the deck.
        e.set_active_window(Some(WindowInfo {
            class: "kate".into(),
            ..Default::default()
        }));
        let dev = p.layers.get_mut("Dev").unwrap();
        dev.focus = vec!["kate".into()];
        dev.buttons.insert("2,5".parse().unwrap(), script());
        e.reload(p);
        assert!(e.stack().is_visible("Dev"));
        assert_eq!(seen(&mut e, "Dev", "2,5").as_deref(), Some("false"));
    }

    /// Started on a small deck with an application in front: `init` sees the
    /// keys off that deck and those the application's layer covers as hidden,
    /// so a script acting only when shown does nothing from them.
    #[test]
    fn init_sees_the_deck_and_focus_it_starts_with() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(SCRIPTS_DIR)).unwrap();
        std::fs::write(
            dir.path().join(SCRIPTS_DIR).join("v.luau"),
            "return { init = function(key)
                    if not key.hidden then deck.keys(key.params.k) end
                end }",
        )
        .unwrap();
        let script = |k: &str| Button {
            script: Some("v".into()),
            params: [("k".to_string(), toml::Value::from(k))].into(),
            ..Default::default()
        };
        let mut p = profile();
        p.dir = dir.path().to_owned();
        let main = p.layers.get_mut("Main").unwrap();
        main.buttons.insert("1,1".parse().unwrap(), script("a"));
        main.buttons.insert("1,8".parse().unwrap(), script("b"));
        main.buttons.insert("3,2".parse().unwrap(), script("c"));
        let dev = p.layers.get_mut("Dev").unwrap();
        dev.focus = vec!["kate".into()];
        dev.buttons
            .insert("1,1".parse().unwrap(), Button::default());
        let small = Grid {
            rows: 3,
            cols: 5,
            key_size: 72,
        };
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::with_window(
            p,
            small,
            Box::new(Shared(rec.clone())),
            Network::Online,
            Some(WindowInfo {
                class: "kate".into(),
                ..Default::default()
            }),
        );
        e.tick(Instant::now());
        assert!(e.script_errors().is_empty(), "{:?}", e.script_errors());
        assert!(e.stack().is_visible("Dev"));
        assert_eq!(rec.keys.lock().unwrap().as_slice(), ["c"]);
    }

    /// The example profile with Kate in front shows Dev; Music chosen by hand
    /// replaces it (exclusive group). A deck of another size connecting
    /// changes neither the window nor Dev's rule: Music stays, Dev does not
    /// come back.
    #[test]
    fn a_grid_change_keeps_the_layer_chosen_by_hand() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/profile");
        let p = Profile::load(&dir).unwrap();
        let rec = Arc::new(RecordingPlatform::default());
        // No keyring of the machine running the tests.
        *rec.secrets.lock().unwrap() = Some(HashMap::new());
        let mut e = Engine::with_window(
            p,
            Grid::XL,
            Box::new(Shared(rec)),
            Network::Offline("test".into()),
            Some(WindowInfo {
                class: "org.kde.kate".into(),
                ..Default::default()
            }),
        );
        assert!(e.stack().is_visible("Dev"));
        // The Music entry of the menu, row 4.
        let music: Pos = "4,4".parse().unwrap();
        e.press(music);
        e.release(music);
        assert!(e.stack().is_visible("Music") && !e.stack().is_visible("Dev"));
        e.set_grid(Grid {
            rows: 3,
            cols: 5,
            key_size: 72,
        });
        assert!(e.stack().is_visible("Music"), "kept on the new deck");
        assert!(!e.stack().is_visible("Dev"), "not brought back");
        // The focus moving still hides and shows Dev by its rule.
        e.set_active_window(Some(WindowInfo {
            class: "firefox".into(),
            ..Default::default()
        }));
        e.set_active_window(Some(WindowInfo {
            class: "kate".into(),
            ..Default::default()
        }));
        assert!(e.stack().is_visible("Dev"));
    }

    #[test]
    fn focus_shows_linked_layers_and_hides_them_after() {
        let mut p = profile();
        p.layers.get_mut("Dev").unwrap().focus = vec!["kate".into()];
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        let w = |class: &str| WindowInfo {
            class: class.into(),
            ..Default::default()
        };
        e.set_active_window(Some(w("org.kde.kate")));
        assert!(e.stack().is_visible("Dev"));
        e.set_active_window(Some(w("firefox")));
        assert!(!e.stack().is_visible("Dev"), "hidden again with the focus");
        // A layer shown by hand stays when the focus moves.
        e.layer_op(LayerOp::Show, "Dev");
        e.set_active_window(Some(w("kate")));
        e.set_active_window(None);
        assert!(e.stack().is_visible("Dev"));
    }

    fn freecad(context: &str) -> Option<FocusedApp> {
        Some(FocusedApp::new("freecad", toml::from_str(context).unwrap()))
    }

    /// Layers follow the state the focused application's plugin reports; the
    /// narrowest of those shown together goes on top.
    #[test]
    fn context_layers_follow_the_focused_application() {
        let mut p = profile();
        let mut cad = Layer {
            name: "CAO".into(),
            focus: vec!["freecad".into()],
            ..Default::default()
        };
        cad.buttons
            .insert("2,1".parse().unwrap(), Button::default());
        let mut sketch = Layer {
            name: "Esquisse".into(),
            context: toml::from_str(
                r#"app = "freecad"
                edit = true"#,
            )
            .unwrap(),
            ..Default::default()
        };
        sketch
            .buttons
            .insert("2,1".parse().unwrap(), Button::default());
        p.layers.insert("CAO".into(), cad);
        p.layers.insert("Esquisse".into(), sketch);
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        e.set_active_window(Some(WindowInfo {
            class: "org.freecad.FreeCAD".into(),
            ..Default::default()
        }));
        assert!(e.stack().is_visible("CAO"));
        assert!(!e.stack().is_visible("Esquisse"), "no plugin yet");

        e.set_focused_app(freecad(r#"workbench = "PartDesignWorkbench""#));
        assert!(!e.stack().is_visible("Esquisse"));
        e.set_focused_app(freecad(r#"edit = "Sketch001""#));
        assert!(e.stack().is_visible("Esquisse"));
        assert_eq!(e.layer_at("2,1".parse().unwrap()), Some("Esquisse"));

        // Both shown at once: the narrower on top, whatever their names.
        e.set_active_window(None);
        e.set_focused_app(None);
        assert!(!e.stack().is_visible("CAO") && !e.stack().is_visible("Esquisse"));
        e.set_active_window(Some(WindowInfo {
            class: "org.freecad.FreeCAD".into(),
            ..Default::default()
        }));
        e.set_focused_app(freecad(r#"edit = "Sketch001""#));
        assert_eq!(e.layer_at("2,1".parse().unwrap()), Some("Esquisse"));
        e.set_focused_app(freecad(""));
        assert!(!e.stack().is_visible("Esquisse"), "edit is over");
        assert_eq!(e.layer_at("2,1".parse().unwrap()), Some("CAO"));
    }

    /// A layer that its exclusive group's narrower layer hid comes back when
    /// that one stops matching; one the user hid does not.
    #[test]
    fn layers_hidden_by_their_group_come_back() {
        let mut p = profile();
        p.settings.groups.insert(
            "cao".into(),
            vec!["CAO".into(), "Esquisse".into(), "Dev".into()],
        );
        for (name, focus, context) in [
            ("CAO", vec!["freecad".to_string()], ""),
            ("Esquisse", vec![], "edit = true"),
            ("Contraintes", vec![], ""),
        ] {
            p.layers.insert(
                name.into(),
                Layer {
                    name: name.into(),
                    focus,
                    context: toml::from_str(context).unwrap(),
                    ..Default::default()
                },
            );
        }
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        let fc = Some(WindowInfo {
            class: "org.freecad.FreeCAD".into(),
            ..Default::default()
        });
        let shown = |e: &Engine| {
            (
                e.stack().is_visible("CAO"),
                e.stack().is_visible("Esquisse"),
            )
        };
        e.set_focus(fc.clone(), freecad(""));
        assert_eq!(shown(&e), (true, false));
        e.set_focused_app(freecad(r#"edit = "Sketch""#));
        assert_eq!(shown(&e), (false, true), "the sketch replaces CAO");
        e.set_focused_app(freecad(
            r#"edit = "Sketch"
            selection = ["Edge"]"#,
        ));
        assert_eq!(shown(&e), (false, true), "still editing");
        // A layer of no group opened and closed during the edit: CAO still
        // waits.
        e.layer_op(LayerOp::Show, "Contraintes");
        e.layer_op(LayerOp::Hide, "Contraintes");
        e.set_focused_app(freecad(""));
        assert_eq!(shown(&e), (true, false), "CAO back after the edit");
        // The user closes the sketch layer during an edit: CAO at once.
        e.set_focused_app(freecad(r#"edit = "Sketch""#));
        e.layer_op(LayerOp::Hide, "Esquisse");
        assert_eq!(shown(&e), (true, false), "CAO when the sketch layer closes");
        e.set_focused_app(freecad(
            r#"edit = "Sketch"
            selection = ["Edge"]"#,
        ));
        assert_eq!(shown(&e), (true, false), "the sketch layer stays closed");
        e.set_focused_app(freecad(""));
        // During an edit the user shows Dev, of the same group: Dev stays,
        // through the edit and after it.
        e.set_focused_app(freecad(r#"edit = "Sketch""#));
        assert_eq!(shown(&e), (false, true));
        e.layer_op(LayerOp::Show, "Dev");
        assert!(e.stack().is_visible("Dev"), "the user's choice");
        assert_eq!(shown(&e), (false, false));
        e.set_focused_app(freecad(
            r#"edit = "Sketch"
            selection = ["Edge"]"#,
        ));
        e.set_focused_app(freecad(""));
        assert!(e.stack().is_visible("Dev"));
        assert_eq!(shown(&e), (false, false));
        e.layer_op(LayerOp::Hide, "Dev");
        e.set_focus(None, None);
        e.set_focus(fc.clone(), freecad(""));
        // Hidden by the user: stays hidden through edits.
        e.layer_op(LayerOp::Hide, "CAO");
        e.set_focused_app(freecad(r#"edit = "Sketch""#));
        e.set_focused_app(freecad(""));
        assert_eq!(shown(&e), (false, false));
    }

    /// With as many conditions, a layer on the context goes before one on the
    /// window, whatever their names.
    #[test]
    fn context_outranks_window_at_equal_count() {
        for window_layer in ["Atelier", "Pièce"] {
            let mut p = profile();
            p.settings
                .groups
                .insert("cao".into(), vec![window_layer.into(), "Esquisse".into()]);
            for (name, focus, context) in [
                (window_layer, vec!["freecad".to_string()], ""),
                ("Esquisse", vec![], "edit = true"),
            ] {
                p.layers.insert(
                    name.into(),
                    Layer {
                        name: name.into(),
                        focus,
                        context: toml::from_str(context).unwrap(),
                        ..Default::default()
                    },
                );
            }
            let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
            let fc = Some(WindowInfo {
                class: "org.freecad.FreeCAD".into(),
                ..Default::default()
            });
            e.set_focus(fc, freecad(r#"edit = "Sketch""#));
            assert!(e.stack().is_visible("Esquisse"), "{window_layer}");
            assert!(!e.stack().is_visible(window_layer), "{window_layer}");
            e.set_focused_app(freecad(""));
            assert!(e.stack().is_visible(window_layer), "{window_layer}");
        }
    }

    /// Switching from FreeCAD in an edit to Blender out of one: the layer for
    /// Blender's edits never shows, even for an instant, so the other layer
    /// of its exclusive group stays shown.
    #[test]
    fn window_and_application_change_together() {
        let mut p = profile();
        p.settings.stack = vec!["Outils".into()];
        p.settings
            .groups
            .insert("outils".into(), vec!["Outils".into(), "BlenderEdit".into()]);
        p.layers.insert(
            "Outils".into(),
            Layer {
                name: "Outils".into(),
                ..Default::default()
            },
        );
        p.layers.insert(
            "BlenderEdit".into(),
            Layer {
                name: "BlenderEdit".into(),
                focus: vec!["blender".into()],
                context: toml::from_str("edit = true").unwrap(),
                ..Default::default()
            },
        );
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        let window = |class: &str| {
            Some(WindowInfo {
                class: class.into(),
                ..Default::default()
            })
        };
        e.set_focus(window("org.freecad.FreeCAD"), freecad(r#"edit = "Sketch""#));
        assert!(e.stack().is_visible("Outils"));
        let blender = Some(FocusedApp::new("blender", AppContext::new()));
        e.set_focus(window("blender"), blender);
        assert!(!e.stack().is_visible("BlenderEdit"));
        assert!(e.stack().is_visible("Outils"), "never hidden by its group");
    }

    /// A layer the user hides while it matches stays hidden when the
    /// application's context changes; it comes back once it matched no more.
    #[test]
    fn hidden_focus_layers_stay_hidden_while_the_context_changes() {
        let mut p = profile();
        for (name, focus, context) in [
            ("CAO", vec!["freecad".to_string()], ""),
            ("Esquisse", vec![], "edit = true"),
        ] {
            p.layers.insert(
                name.into(),
                Layer {
                    name: name.into(),
                    focus,
                    context: toml::from_str(context).unwrap(),
                    ..Default::default()
                },
            );
        }
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        let fc = Some(WindowInfo {
            class: "org.freecad.FreeCAD".into(),
            ..Default::default()
        });
        e.set_active_window(fc.clone());
        e.set_focused_app(freecad(r#"edit = "Sketch001""#));
        assert!(e.stack().is_visible("CAO") && e.stack().is_visible("Esquisse"));
        e.layer_op(LayerOp::Hide, "CAO");
        e.layer_op(LayerOp::Hide, "Esquisse");
        e.set_focused_app(freecad(
            r#"edit = "Sketch001"
            selection = ["Edge"]"#,
        ));
        assert!(!e.stack().is_visible("CAO"), "hidden by the user");
        assert!(!e.stack().is_visible("Esquisse"), "hidden by the user");
        // The edit ends, then starts again: the layer comes back.
        e.set_focused_app(freecad(""));
        e.set_focused_app(freecad(r#"edit = "Sketch002""#));
        assert!(e.stack().is_visible("Esquisse"));
        assert!(!e.stack().is_visible("CAO"), "still matching all along");
    }

    /// A broader layer that starts matching later does not go above a
    /// narrower one already shown.
    #[test]
    fn narrower_layers_stay_above_broader_newcomers() {
        let mut p = profile();
        let at: Pos = "2,1".parse().unwrap();
        for (name, context) in [
            (
                "Edit",
                r#"app = "freecad"
                edit = true"#,
            ),
            ("Part", r#"workbench = "PartDesignWorkbench""#),
        ] {
            let mut l = Layer {
                name: name.into(),
                context: toml::from_str(context).unwrap(),
                ..Default::default()
            };
            l.buttons.insert(at, Button::default());
            p.layers.insert(name.into(), l);
        }
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        e.set_active_window(Some(WindowInfo {
            class: "org.freecad.FreeCAD".into(),
            ..Default::default()
        }));
        e.set_focused_app(freecad(
            r#"workbench = "SketcherWorkbench"
            edit = "Sketch001""#,
        ));
        assert_eq!(e.layer_at(at), Some("Edit"));
        e.set_focused_app(freecad(
            r#"workbench = "PartDesignWorkbench"
            edit = "Sketch001""#,
        ));
        assert!(e.stack().is_visible("Part"));
        assert_eq!(e.layer_at(at), Some("Edit"), "the narrower stays on top");
    }

    /// An `app` key hands its command to the daemon, shows the command's icon,
    /// and does nothing while the session is locked.
    #[test]
    fn app_keys_run_commands_of_the_application() {
        let mut p = profile();
        let at: Pos = "1,2".parse().unwrap();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            button(Action::App {
                app: "freecad".into(),
                command: "Std_ViewFitAll".into(),
                args: Default::default(),
            }),
        );
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        assert_eq!(e.appearance(at).unwrap().icon, None, "catalog unknown yet");
        e.set_app_commands(
            "freecad",
            vec![AppCommand {
                id: "Std_ViewFitAll".into(),
                label: "Tout afficher".into(),
                icon: Some("/cache/fit.png".into()),
                ..Default::default()
            }],
        );
        assert_eq!(
            e.appearance(at).unwrap().icon.as_deref(),
            Some("/cache/fit.png")
        );
        e.press(at);
        assert_eq!(
            e.take_app_invocations(),
            [AppInvocation {
                app: "freecad".into(),
                command: "Std_ViewFitAll".into(),
                args: Default::default(),
            }]
        );
        assert!(e.take_app_invocations().is_empty());
        e.set_locked(true);
        e.press(at);
        assert!(e.take_app_invocations().is_empty());
    }

    /// The example layers for Firefox and Thunderbird follow the context, and
    /// their scripts show the state of a command.
    #[test]
    fn example_layers_follow_firefox_and_thunderbird() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/profile");
        let p = Profile::load(&dir).unwrap();
        // The profile's other scripts reach neither the network nor the
        // machine's keyring.
        let rec = Arc::new(RecordingPlatform::default());
        *rec.secrets.lock().unwrap() = Some(HashMap::new());
        let network = Network::Offline("test".into());
        let mut e = Engine::with_window(p, Grid::XL, Box::new(Shared(rec)), network, None);
        let app = |name: &str, context: &str| {
            Some(FocusedApp::new(name, toml::from_str(context).unwrap()))
        };
        let command = |id: &str, enabled, checked| AppCommand {
            id: id.into(),
            label: id.to_uppercase(),
            enabled,
            checked,
            ..Default::default()
        };
        e.set_app_commands(
            "firefox",
            vec![
                command("reader", false, None),
                command("pin", true, Some(true)),
            ],
        );
        e.set_focused_app(app("firefox", "page = \"web\"\nsound_tabs = 0"));
        e.tick(Instant::now());
        assert!(e.stack().is_visible("Firefox"));
        assert!(!e.stack().is_visible("Firefox son"));
        let reader = e.appearance("2,4".parse().unwrap()).unwrap();
        assert_eq!(reader.text.as_deref(), Some("READER"));
        assert!(reader.text_color.is_some(), "greyed: nothing to do");
        let pin = e.appearance("2,6".parse().unwrap()).unwrap();
        assert!(pin.background.is_some(), "active");
        e.press("2,6".parse().unwrap());
        assert_eq!(e.take_app_invocations()[0].command, "pin");

        e.set_focused_app(app("firefox", "page = \"web\"\nsound_tabs = 1"));
        assert!(e.stack().is_visible("Firefox son"));
        // A private window: the add-on says nothing of it.
        e.set_focused_app(app("firefox", ""));
        assert!(!e.stack().is_visible("Firefox"));

        e.set_focused_app(app("thunderbird", "unread = 2\nselected = 1"));
        e.tick(Instant::now());
        assert!(e.stack().is_visible("Thunderbird message"));
        let unread = e.appearance("2,1".parse().unwrap()).unwrap();
        assert_eq!(unread.text.as_deref(), Some("2 non lus"));
        e.set_focused_app(app("thunderbird", "unread = 2\nview = \"compose\""));
        assert!(!e.stack().is_visible("Thunderbird message"));
        assert!(e.stack().is_visible("Thunderbird rédaction"));
    }

    /// Scripts read the focused application's context and commands, and run
    /// its commands.
    #[test]
    fn scripts_see_the_focused_application() {
        let mut p = profile();
        let at: Pos = "1,2".parse().unwrap();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            Button {
                script: Some("cao".into()),
                ..Default::default()
            },
        );
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        e.set_script_sources(HashMap::from([(
            "cao".to_string(),
            r#"return {
                tick = function(key)
                    local c = app.context()
                    if c == nil then key.text = "—" return end
                    local line = app.command("Sketcher_ToggleConstruction")
                    key.text = c.app .. " " .. tostring(c.dof) .. " " .. #app.commands()
                        .. (if line and line.checked then " C" else "")
                end,
                press = function(key) app.invoke("Sketcher_Trim", { count = 2 }) end,
            }"#
            .to_string(),
        )]));
        let text = |e: &Engine| e.appearance(at).unwrap().text.unwrap_or_default();
        e.tick(Instant::now());
        assert_eq!(text(&e), "—");
        e.set_app_commands(
            "freecad",
            vec![AppCommand {
                id: "Sketcher_ToggleConstruction".into(),
                checked: Some(true),
                enabled: true,
                ..Default::default()
            }],
        );
        e.set_focused_app(freecad("dof = 3"));
        e.tick(Instant::now());
        assert_eq!(text(&e), "freecad 3 1 C");
        e.press(at);
        let inv = e.take_app_invocations();
        assert_eq!(inv.len(), 1);
        assert_eq!(inv[0].command, "Sketcher_Trim");
        assert_eq!(
            inv[0].args["count"],
            deckoder_model::ContextValue::Int(2),
            "whole numbers stay whole"
        );
        // Nothing focused: invoke fails, the key says so.
        e.set_focused_app(None);
        e.press(at);
        assert!(e.take_app_invocations().is_empty());
        assert!(e.script_error(at).unwrap().contains("aucune application"));
    }

    #[test]
    fn locked_session_ignores_keys_and_script_effects() {
        let rec = Arc::new(RecordingPlatform::default());
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            "1,2".parse().unwrap(),
            button(Action::Keys {
                keys: "ctrl+c".into(),
            }),
        );
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        e.set_locked(true);
        e.press("1,2".parse().unwrap());
        e.run(&Action::Type { text: "x".into() });
        assert!(rec.keys.lock().unwrap().is_empty());
        e.set_locked(false);
        e.press("1,2".parse().unwrap());
        assert_eq!(rec.keys.lock().unwrap().len(), 1);
    }

    #[test]
    fn desktop_actions_reach_the_platform() {
        let rec = Arc::new(RecordingPlatform::default());
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            "1,2".parse().unwrap(),
            button(Action::Sequence {
                actions: vec![
                    Action::Keys {
                        keys: "ctrl+c".into(),
                    },
                    Action::Volume {
                        device: deckoder_model::AudioDevice::Output,
                        change: deckoder_model::VolumeChange::Up(5),
                    },
                ],
            }),
        );
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        e.press("1,2".parse().unwrap());
        assert_eq!(rec.keys.lock().unwrap().as_slice(), ["ctrl+c"]);
        assert_eq!(rec.volume_changes.lock().unwrap().len(), 1);
    }

    #[test]
    fn sequences_wait_without_blocking() {
        let rec = Arc::new(RecordingPlatform::default());
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            "1,2".parse().unwrap(),
            button(Action::Sequence {
                actions: vec![
                    Action::Keys {
                        keys: "ctrl+c".into(),
                    },
                    Action::Wait { seconds: 0.5 },
                    Action::Keys {
                        keys: "ctrl+v".into(),
                    },
                ],
            }),
        );
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        let t0 = Instant::now();
        e.press("1,2".parse().unwrap());
        assert_eq!(rec.keys.lock().unwrap().as_slice(), ["ctrl+c"]);
        let resume = e.next_tick().expect("the rest is scheduled");
        assert!(resume >= t0 + Duration::from_millis(500));
        e.tick(resume - Duration::from_millis(10));
        assert_eq!(rec.keys.lock().unwrap().len(), 1, "not yet");
        assert!(e.tick(resume));
        assert_eq!(rec.keys.lock().unwrap().as_slice(), ["ctrl+c", "ctrl+v"]);
        assert_eq!(e.next_tick(), None);
    }

    /// A `wait` inside a nested sequence pauses the outer one too.
    #[test]
    fn nested_waits_pause_the_whole_sequence() {
        let rec = Arc::new(RecordingPlatform::default());
        let mut p = profile();
        let keys = |k: &str| Action::Keys { keys: k.into() };
        p.layers.get_mut("Main").unwrap().buttons.insert(
            "1,2".parse().unwrap(),
            button(Action::Sequence {
                actions: vec![
                    Action::Sequence {
                        actions: vec![Action::Wait { seconds: 0.2 }, keys("A")],
                    },
                    keys("B"),
                ],
            }),
        );
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        e.press("1,2".parse().unwrap());
        assert!(rec.keys.lock().unwrap().is_empty());
        let resume = e.next_tick().unwrap();
        e.tick(resume);
        assert_eq!(rec.keys.lock().unwrap().as_slice(), ["A", "B"]);
    }

    /// A NaN or infinite `wait` ends its sequence instead of panicking.
    #[test]
    fn invalid_waits_end_the_sequence() {
        for seconds in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
            let rec = Arc::new(RecordingPlatform::default());
            let mut p = profile();
            p.layers.get_mut("Main").unwrap().buttons.insert(
                "1,2".parse().unwrap(),
                button(Action::Sequence {
                    actions: vec![
                        Action::Keys { keys: "A".into() },
                        Action::Wait { seconds },
                        Action::Keys { keys: "B".into() },
                    ],
                }),
            );
            let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
            e.press("1,2".parse().unwrap());
            assert_eq!(rec.keys.lock().unwrap().as_slice(), ["A"], "{seconds}");
            if seconds.is_finite() {
                let at = e.next_tick().unwrap();
                assert!(at <= Instant::now() + Duration::from_secs_f64(MAX_WAIT_SECONDS));
            } else {
                assert_eq!(e.next_tick(), None, "{seconds}");
            }
        }
    }

    /// A press belongs to the input that made it: the deck's key-up does not
    /// end an editor's press, an unplugged deck calls off only its own presses,
    /// an editor that leaves only its own.
    #[test]
    fn presses_belong_to_their_input() {
        let (a, b): (Pos, Pos) = ("1,2".parse().unwrap(), "1,3".parse().unwrap());
        let mut p = profile();
        for at in [a, b] {
            p.layers.get_mut("Main").unwrap().buttons.insert(
                at,
                Button {
                    script: Some("s".into()),
                    ..Default::default()
                },
            );
        }
        let mut e = Engine::new(p, Grid::XL, Box::new(RecordingPlatform::default()));
        e.set_script_sources(HashMap::from([(
            "s".to_string(),
            "return { init = function(key) key.state.p, key.state.r, key.state.c = 0, 0, 0 end,
                press = function(key) key.state.p += 1 end,
                release = function(key) key.state.r += 1 end,
                cancel = function(key) key.state.c += 1 end,
                tick = function(key)
                    key.text = string.format('%d %d %d', key.state.p, key.state.r, key.state.c)
                end }"
                .to_string(),
        )]));
        // Presses, releases and calls-off each key got.
        let seen = |e: &mut Engine, at: Pos| {
            e.tick(Instant::now());
            e.scripts
                .overlay("Main", at)
                .and_then(|o| o.text.clone())
                .unwrap_or_default()
        };
        let (deck, editor) = (Input::Deck, Input::Client(1));
        // The editor's press of a key the deck holds is ignored: its release
        // ends nothing, the deck's key-up ends the deck's press.
        e.press_from(deck, a);
        e.press_from(editor, a);
        assert_eq!(seen(&mut e, a), "1 0 0");
        e.release_from(editor, a);
        assert_eq!(seen(&mut e, a), "1 0 0", "the deck still holds it");
        e.release_from(deck, a);
        assert_eq!(seen(&mut e, a), "1 1 0");
        // The deck unplugged: its press is called off, the editor's stays.
        e.press_from(deck, a);
        e.press_from(editor, b);
        e.cancel_from(deck);
        assert_eq!(seen(&mut e, a), "2 1 1");
        assert_eq!(seen(&mut e, b), "1 0 0");
        // Another editor leaving does not touch it; its own leaving does.
        e.cancel_from(Input::Client(2));
        assert_eq!(seen(&mut e, b), "1 0 0");
        e.cancel_from(editor);
        assert_eq!(seen(&mut e, b), "1 0 1");
        e.release_from(editor, b);
        assert_eq!(seen(&mut e, b), "1 0 1", "nothing left to release");
    }

    /// Two inputs pressing the same key (the supplied volume script): the
    /// second press is ignored, so nothing acts before the key that was
    /// pressed first is released, and then only once. The same input pressing
    /// again without its release (a key-up lost) calls the first press off.
    #[test]
    fn overlapping_presses_do_not_release_the_held_key() {
        let at: Pos = "1,2".parse().unwrap();
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            Button {
                script: Some("volume".into()),
                ..Default::default()
            },
        );
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        e.set_script_sources(HashMap::from([(
            "volume".to_string(),
            include_str!("../../../examples/profile/scripts/volume.luau").to_string(),
        )]));
        let changes = |rec: &RecordingPlatform| rec.volume_changes.lock().unwrap().len();
        let (deck, editor) = (Input::Deck, Input::Client(1));
        // Deck then editor: neither press acts.
        e.press_from(deck, at);
        e.press_from(editor, at);
        assert_eq!(changes(&rec), 0, "a press does not toggle the mute");
        e.release_from(editor, at);
        assert_eq!(changes(&rec), 0, "the editor's press was ignored");
        e.release_from(deck, at);
        assert_eq!(changes(&rec), 1, "the deck's release toggles it once");
        // Editor then deck: the same the other way round.
        e.press_from(editor, at);
        e.press_from(deck, at);
        e.release_from(deck, at);
        assert_eq!(changes(&rec), 1);
        e.release_from(editor, at);
        assert_eq!(changes(&rec), 2);
        // The deck pressing twice without its key-up: the first press is
        // called off, not released.
        e.press(at);
        e.press(at);
        assert_eq!(changes(&rec), 2);
        e.release(at);
        assert_eq!(changes(&rec), 3);
    }

    /// A key without a script is held too: while the deck holds a launcher,
    /// the editor's press of it launches nothing; once released, it does.
    #[test]
    fn held_launchers_belong_to_their_input() {
        let (mut e, rec) = engine();
        let at: Pos = "1,1".parse().unwrap();
        let launched = |rec: &RecordingPlatform| rec.launched.lock().unwrap().len();
        let (deck, editor) = (Input::Deck, Input::Client(1));
        e.press_from(deck, at);
        assert_eq!(launched(&rec), 1);
        e.press_from(editor, at);
        e.release_from(editor, at);
        assert_eq!(launched(&rec), 1, "the deck holds it");
        e.release_from(deck, at);
        e.press_from(editor, at);
        assert_eq!(launched(&rec), 2, "free again");
        // The other way round.
        e.press_from(deck, at);
        assert_eq!(launched(&rec), 2, "the editor holds it");
        e.release_from(editor, at);
        e.press_from(deck, at);
        assert_eq!(launched(&rec), 3);
    }

    /// The deck pressing again without its key-up where its first press showed
    /// a layer with a plain key: the script key under it, which got the first
    /// press, has it called off; the key-up reaches the plain key it pressed
    /// the second time, not the script.
    #[test]
    fn repeats_call_off_the_press_under_an_overlay() {
        let at: Pos = "1,2".parse().unwrap();
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            Button {
                script: Some("bas".into()),
                ..Default::default()
            },
        );
        let mut top = Layer {
            name: "Haut".into(),
            ..Default::default()
        };
        top.buttons.insert(
            at,
            Button {
                appearance: Appearance {
                    text: Some("H".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        p.layers.insert("Haut".into(), top);
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        e.set_script_sources(HashMap::from([(
            "bas".to_string(),
            r#"return {
                init = function(key) key.state.c = 0 end,
                press = function(key) deck.show("Haut") end,
                release = function(key) deck.keys("ctrl+v") end,
                cancel = function(key) key.state.c += 1 end,
                tick = function(key) key.text = tostring(key.state.c) end,
            }"#
            .to_string(),
        )]));
        e.press(at);
        assert!(e.stack().is_visible("Haut"));
        e.press(at);
        e.release(at);
        e.tick(Instant::now());
        assert!(rec.keys.lock().unwrap().is_empty(), "no release of bas");
        assert_eq!(
            e.scripts
                .overlay("Main", at)
                .and_then(|o| o.text.clone())
                .as_deref(),
            Some("1"),
            "its press was called off"
        );
    }

    /// A held script key whose binding goes (new code, or another button in
    /// its place) has its press called off: the key is free, the editor's
    /// press of the new key acts and is its own to release.
    #[test]
    fn replaced_held_keys_are_free() {
        let at: Pos = "1,2".parse().unwrap();
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            Button {
                script: Some("s".into()),
                ..Default::default()
            },
        );
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(p.clone(), Grid::XL, Box::new(Shared(rec.clone())));
        let src = |n: u32| {
            format!(
                "return {{ press = function(key) deck.keys('p{n}') end, \
                 release = function(key) deck.keys('r{n}') end }}"
            )
        };
        let keys = |rec: &RecordingPlatform| rec.keys.lock().unwrap().clone();
        let (deck, editor) = (Input::Deck, Input::Client(1));
        e.set_script_sources(HashMap::from([("s".to_string(), src(1))]));
        e.press_from(deck, at);
        e.set_script_sources(HashMap::from([("s".to_string(), src(2))]));
        e.press_from(editor, at);
        e.release_from(deck, at);
        e.release_from(editor, at);
        assert_eq!(keys(&rec), ["p1", "p2", "r2"]);
        // Replaced by a launcher.
        e.press_from(deck, at);
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            button(Action::Launch {
                program: "kate".into(),
                args: vec![],
                mode: Default::default(),
                working_dir: None,
            }),
        );
        e.reload(p);
        e.press_from(editor, at);
        assert_eq!(rec.launched.lock().unwrap().len(), 1, "the launcher acts");
        e.release_from(deck, at);
        assert_eq!(keys(&rec), ["p1", "p2", "r2", "p2"]);
    }

    /// The release goes to the script key that got the press, even when the
    /// press showed another layer over it; locking the session releases it.
    #[test]
    fn releases_go_to_the_pressed_key() {
        let at: Pos = "1,2".parse().unwrap();
        let mut p = profile();
        let scripted = |s: &str| Button {
            script: Some(s.into()),
            ..Default::default()
        };
        p.layers
            .get_mut("Main")
            .unwrap()
            .buttons
            .insert(at, scripted("bas"));
        let mut top = Layer {
            name: "Haut".into(),
            ..Default::default()
        };
        top.buttons.insert(at, scripted("haut"));
        p.layers.insert("Haut".into(), top);
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        e.set_script_sources(HashMap::from([
            (
                "bas".to_string(),
                r#"return {
                    press = function(key) key.state.held = true; deck.show("Haut") end,
                    release = function(key)
                        key.state.held = false
                        deck.keys("ctrl+v")
                        deck.set_volume("toggle_mute")
                    end,
                    cancel = function(key) key.state.held = false end,
                    tick = function(key) key.text = if key.state.held then "tenu" else "libre" end,
                }"#
                .to_string(),
            ),
            (
                "haut".to_string(),
                r#"return { release = function(key) key.text = "relâché sans appui" end }"#
                    .to_string(),
            ),
        ]));
        let text = |e: &Engine, layer: &str| {
            e.scripts
                .overlay(layer, at)
                .and_then(|a| a.text.clone())
                .unwrap_or_default()
        };
        e.press(at);
        assert!(e.stack().is_visible("Haut"));
        e.tick(Instant::now());
        assert_eq!(text(&e, "Main"), "tenu");
        e.release(at);
        e.tick(Instant::now());
        assert_eq!(text(&e, "Main"), "libre");
        assert_eq!(text(&e, "Haut"), "");
        assert_eq!(rec.keys.lock().unwrap().len(), 1);
        assert_eq!(rec.volume_changes.lock().unwrap().len(), 1);
        // Locking, or losing the deck, calls off a key held: it is no longer
        // held, and what its release does (even the volume, allowed while
        // locked) does not happen.
        for lock in [true, false] {
            e.layer_op(LayerOp::Hide, "Haut");
            e.press(at);
            e.tick(Instant::now());
            assert_eq!(text(&e, "Main"), "tenu");
            if lock {
                e.set_locked(true);
            } else {
                e.release_all();
            }
            e.tick(Instant::now());
            assert_eq!(text(&e, "Main"), "libre", "lock: {lock}");
            assert_eq!(rec.keys.lock().unwrap().len(), 1, "lock: {lock}");
            assert_eq!(rec.volume_changes.lock().unwrap().len(), 1, "lock: {lock}");
            e.set_locked(false);
            e.release(at);
            assert_eq!(rec.volume_changes.lock().unwrap().len(), 1, "lock: {lock}");
            assert_eq!(text(&e, "Haut"), "");
        }
        // The presses of an editor that went away: the same.
        e.layer_op(LayerOp::Hide, "Haut");
        e.press_from(Input::Client(1), at);
        e.cancel_from(Input::Client(1));
        e.tick(Instant::now());
        assert_eq!(text(&e, "Main"), "libre");
        e.release_from(Input::Client(1), at);
        assert_eq!(rec.keys.lock().unwrap().len(), 1);
        assert_eq!(rec.volume_changes.lock().unwrap().len(), 1);
    }

    /// A key rebuilt while held (new source, new parameters) never got the
    /// press: the release does not reach it.
    #[test]
    fn rebuilt_keys_get_no_release() {
        let at: Pos = "1,2".parse().unwrap();
        let mut p = profile();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            Button {
                script: Some("s".into()),
                ..Default::default()
            },
        );
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(p.clone(), Grid::XL, Box::new(Shared(rec.clone())));
        let src = |n: u32| {
            format!(
                "-- version {n}\nreturn {{ press = function(key) end, \
                 release = function(key) deck.keys('ctrl+v') end }}"
            )
        };
        e.set_script_sources(HashMap::from([("s".to_string(), src(1))]));
        e.press(at);
        e.set_script_sources(HashMap::from([("s".to_string(), src(2))]));
        e.release(at);
        assert!(rec.keys.lock().unwrap().is_empty(), "new source");
        e.press(at);
        p.layers
            .get_mut("Main")
            .unwrap()
            .buttons
            .get_mut(&at)
            .unwrap()
            .params
            .insert("x".into(), toml::Value::Integer(1));
        e.reload(p);
        e.release(at);
        assert!(rec.keys.lock().unwrap().is_empty(), "new parameters");
        // A press of the rebuilt key is released as usual.
        e.press(at);
        e.release(at);
        assert_eq!(rec.keys.lock().unwrap().len(), 1);
    }

    /// An offline engine sends nothing, from the first `init` on.
    #[test]
    fn offline_engines_send_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        // Read by `init`, before any source can be given.
        let dir = std::env::temp_dir().join(format!("deckoder-offline-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::write(
            dir.join("scripts/s.luau"),
            format!(
                r#"return {{
                    init = function(key)
                        net.tcp("127.0.0.1", {port}, "", function(key, r) key.state.e = r.error end)
                    end,
                    tick = function(key) key.text = key.state.e or "…" end,
                }}"#
            ),
        )
        .unwrap();
        let at: Pos = "1,2".parse().unwrap();
        let mut p = profile();
        p.dir = dir.clone();
        p.layers.get_mut("Main").unwrap().buttons.insert(
            at,
            Button {
                script: Some("s".into()),
                ..Default::default()
            },
        );
        let mut e = Engine::with_network(
            p,
            Grid::XL,
            Box::new(RecordingPlatform::default()),
            Network::Offline("simulation".into()),
        );
        e.tick(Instant::now());
        e.tick(Instant::now());
        let shown = e.scripts.overlay("Main", at).and_then(|a| a.text.clone());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(shown.as_deref(), Some("simulation"));
        assert!(listener.accept().is_err(), "nothing reached the server");
    }

    /// A web key without an icon shows its site's icon once it is in the
    /// cache, and a browser icon until then.
    #[test]
    fn web_keys_show_their_site_icon() {
        let dir = std::env::temp_dir().join(format!("deckoder-favicons-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let icon = dir.join("example.org.png");
        std::fs::write(&icon, b"png").unwrap();
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(profile(), Grid::XL, Box::new(Shared(rec)));
        // Layer Dev, key 2,1 opens https://example.org.
        e.layer_op(LayerOp::Show, "Dev");
        let at = "2,1".parse().unwrap();
        let shown = |e: &Engine| e.appearance(at).unwrap().icon.unwrap();
        assert_eq!(shown(&e), "internet-web-browser");
        e.enable_favicons(dir.clone());
        assert_eq!(shown(&e), icon.display().to_string());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A key whose text keeps changing does not grow the image cache forever.
    #[test]
    fn image_cache_stays_bounded() {
        let mut p = profile();
        let mut e = Engine::new(p.clone(), Grid::XL, Box::new(RecordingPlatform::default()));
        let at: Pos = "1,2".parse().unwrap();
        for i in 0..200 {
            let mut b = Button::default();
            b.appearance.text = Some(i.to_string());
            p.layers.get_mut("Main").unwrap().buttons.insert(at, b);
            e.set_profile(p.clone());
            e.updates();
        }
        assert!(e.cache.len() <= e.max_cached(), "{}", e.cache.len());
    }

    #[test]
    fn typed_text_presses_the_keys_in_braces() {
        let rec = Arc::new(RecordingPlatform::default());
        let mut e = Engine::new(profile(), Grid::XL, Box::new(Shared(rec.clone())));
        e.run(&Action::Type {
            text: "{ctrl+a}{Suppr}bonjour{Entrée}".into(),
        });
        assert_eq!(
            rec.keys.lock().unwrap().as_slice(),
            ["ctrl+a", "Suppr", "type:bonjour", "Entrée"]
        );
    }

    #[test]
    fn web_pages_open_in_the_chosen_browser() {
        let rec = Arc::new(RecordingPlatform::default());
        let mut p = profile();
        p.settings.browser = vec!["firefox".into(), "-P".into(), "default".into()];
        let main = p.layers.get_mut("Main").unwrap();
        for (pos, target, browser) in [
            ("1,2", "https://example.org", vec![]),
            (
                "1,3",
                "https://vpn.example",
                vec!["firefox".into(), "-P".into(), "vpn".into()],
            ),
            ("1,4", "~/Documents/plan.pdf", vec![]),
        ] {
            main.buttons.insert(
                pos.parse().unwrap(),
                button(Action::Open {
                    target: target.into(),
                    browser,
                }),
            );
        }
        let mut e = Engine::new(p, Grid::XL, Box::new(Shared(rec.clone())));
        for pos in ["1,2", "1,3", "1,4"] {
            e.press(pos.parse().unwrap());
        }
        let launched: Vec<Vec<String>> = rec
            .launched
            .lock()
            .unwrap()
            .iter()
            .map(|r| {
                [r.program.clone()]
                    .into_iter()
                    .chain(r.args.clone())
                    .collect()
            })
            .collect();
        assert_eq!(
            launched,
            [
                ["firefox", "-P", "default", "https://example.org"],
                ["firefox", "-P", "vpn", "https://vpn.example"],
            ]
        );
        // Not a web page: the desktop's default application.
        assert_eq!(
            rec.opened.lock().unwrap().as_slice(),
            ["~/Documents/plan.pdf"]
        );
    }

    #[test]
    fn snapshot_has_panel_size() {
        let (mut e, _) = engine();
        let img = e.snapshot();
        assert_eq!(img.dimensions(), (8 * (24 + 4) + 4, 4 * (24 + 4) + 4));
    }
}
