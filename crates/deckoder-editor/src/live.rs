//! Connection to a running `deckoderd`.

use std::sync::{Arc, Mutex};

use deckoder_ipc::{AppSummary, Client, Notice, Request};

#[derive(Clone, Debug, Default)]
pub struct LiveState {
    pub connected: bool,
    /// Model of the deck the daemon drives, if one is plugged in.
    pub device: Option<String>,
    /// Daemon's layer stack: order from bottom to top, visible layers.
    pub stack: Option<(Vec<String>, Vec<String>)>,
    /// Bumped on every stack notice, to apply each one once.
    pub stack_version: u64,
    /// Last reload report: success, message.
    pub profile: Option<(bool, String)>,
    /// Applications connected to the daemon through their plugin, every
    /// instance, by connection order.
    pub apps: Vec<AppSummary>,
}

impl LiveState {
    /// One instance per application, as the daemon picks it for its keys:
    /// the one that has the focus, else the latest connected.
    pub fn app_per_name(&self) -> Vec<AppSummary> {
        let mut out: Vec<AppSummary> = Vec::new();
        for a in &self.apps {
            match out.iter_mut().find(|o| o.app == a.app) {
                Some(o) if !o.focused => *o = a.clone(),
                Some(_) => {}
                None => out.push(a.clone()),
            }
        }
        out
    }
}

pub struct Live {
    client: Client,
    state: Arc<Mutex<LiveState>>,
}

impl Live {
    pub fn start(ctx: egui::Context) -> Self {
        Self::start_at(ctx, deckoder_ipc::socket_path())
    }

    /// Connects to the daemon listening at `socket`.
    pub fn start_at(ctx: egui::Context, socket: std::path::PathBuf) -> Self {
        let state: Arc<Mutex<LiveState>> = Arc::default();
        let shared = state.clone();
        let client = Client::start(socket, move |notice| {
            {
                let mut s = shared.lock().unwrap();
                match notice {
                    None => *s = LiveState::default(),
                    Some(Notice::Device { connected, model }) => {
                        s.connected = true;
                        s.device = if connected { model } else { None };
                    }
                    Some(Notice::Stack { order, visible }) => {
                        s.connected = true;
                        s.stack = Some((order, visible));
                        s.stack_version += 1;
                    }
                    Some(Notice::Profile { ok, message }) => {
                        s.connected = true;
                        s.profile = Some((ok, message));
                    }
                    Some(Notice::Apps { apps }) => {
                        s.connected = true;
                        s.apps = apps;
                    }
                }
            }
            ctx.request_repaint();
        });
        Self { client, state }
    }

    pub fn state(&self) -> LiveState {
        self.state.lock().unwrap().clone()
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    pub fn send(&self, req: &Request) -> bool {
        self.client.send(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(app: &str, pid: u32, focused: bool) -> AppSummary {
        AppSummary {
            app: app.into(),
            version: None,
            pid: Some(pid),
            focused,
            context: Default::default(),
            commands: Vec::new(),
        }
    }

    /// Two Blender windows: the focused one, else the latest; other
    /// applications keep their place.
    #[test]
    fn one_instance_per_application() {
        let pids = |apps: Vec<AppSummary>| apps.iter().map(|a| a.pid.unwrap()).collect::<Vec<_>>();
        let mut s = LiveState {
            apps: vec![
                summary("blender", 1, false),
                summary("freecad", 2, false),
                summary("blender", 3, false),
            ],
            ..Default::default()
        };
        assert_eq!(pids(s.app_per_name()), [3, 2]);
        s.apps[0].focused = true;
        assert_eq!(pids(s.app_per_name()), [1, 2]);
    }
}
