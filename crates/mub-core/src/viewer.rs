//! Own the renderer child and its control pipes. World traffic bypasses this module.
use crate::{manhattan::ManhattanSettings, paths::AppPaths};
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc as async_queue;
use viewer_protocol::{Command as Action, Open};

pub fn executable_path() -> io::Result<std::path::PathBuf> {
    Ok(std::env::current_exe()?
        .with_file_name(format!("manhattan-viewer{}", std::env::consts::EXE_SUFFIX)))
}

struct Renderer {
    child: Child,
    commands: mpsc::SyncSender<Action>,
    events: mpsc::Receiver<String>,
    port: Option<u16>,
    started: Instant,
}
impl Renderer {
    fn start() -> io::Result<Self> {
        let exe = executable_path()?;
        let mut cmd = Command::new(&exe);
        crate::fs_util::configure_background_std_command(&mut cmd);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| {
                let mut message = format!("{}: {error}", exe.display());
                if error.kind() == io::ErrorKind::NotFound {
                    message.push_str(" Extract the full ModsUndBots release archive and keep the launcher and viewer in the same folder.");
                }
                io::Error::new(error.kind(), message)
            })?;
        let (commands, rx) = mpsc::sync_channel(64);
        let (tx, events) = mpsc::channel();
        let mut input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for action in rx {
                if viewer_protocol::send(&mut input, &action).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            commands,
            events,
            port: None,
            started: Instant::now(),
        })
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.commands.try_send(Action::Quit);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
#[derive(Default)]
pub struct Viewers {
    renderer: Option<Renderer>,
    open: HashMap<String, Open>,
    pending: Vec<String>,
    external: Option<(Vec<String>, Arc<AtomicBool>, async_queue::Sender<String>)>,
    pub errors: Vec<String>,
}
impl Viewers {
    pub fn external(
        &mut self,
        names: Vec<String>,
    ) -> (Arc<AtomicBool>, async_queue::Receiver<String>) {
        self.stop_external();
        let cap = Arc::new(AtomicBool::new(false));
        let (tx, rx) = async_queue::channel(32);
        self.external = Some((names, cap.clone(), tx));
        (cap, rx)
    }
    pub fn supports(&self, name: &str) -> Option<bool> {
        self.external.as_ref().and_then(|(names, cap, tx)| {
            (!tx.is_closed() && names.iter().any(|n| n == name))
                .then(|| cap.load(Ordering::Acquire))
        })
    }
    pub fn show(
        &mut self,
        id: &str,
        name: &str,
        ext: bool,
        settings: &ManhattanSettings,
        paths: &AppPaths,
    ) {
        let key = format!("{}-{id}", if ext { "ext" } else { "bot" });
        if self.open.contains_key(&key) {
            self.command(Action::Focus(key));
            return;
        }
        if self.renderer.is_none() {
            match Renderer::start() {
                Ok(r) => self.renderer = Some(r),
                Err(e) => {
                    self.errors
                        .push(format!("Could not start manhattan-viewer. {e}"));
                    return;
                }
            }
        }
        let o = Open {
            key: key.clone(),
            name: name.into(),
            nonce: viewer_protocol::token(),
            radius: settings.view_radius.clamp(1, 12),
            fps: settings.view_fps.clamp(1, 144),
            background: settings.view_background.clamp(1, 60),
            versions: paths.versions_dir(),
        };
        self.pending.push(key.clone());
        self.open.insert(key, o);
    }
    fn command(&mut self, cmd: Action) {
        if let Some(r) = &self.renderer {
            if r.commands.try_send(cmd).is_err() {
                self.fail("Renderer control connection lost");
            }
        }
    }
    fn fail(&mut self, msg: &str) {
        self.renderer = None;
        self.open.clear();
        self.pending.clear();
        self.errors.push(msg.into());
    }
    fn close(&mut self, key: String) {
        self.open.remove(&key);
        self.command(Action::Close(key));
    }
    pub fn stop_external(&mut self) {
        self.external = None;
        for k in self
            .open
            .keys()
            .filter(|k| k.starts_with("ext-"))
            .cloned()
            .collect::<Vec<_>>()
        {
            self.close(k)
        }
    }
    pub fn poll(&mut self, mgr: &manhattan_engine::ManhattanManager) -> bool {
        let Some(r) = &mut self.renderer else {
            return false;
        };
        for msg in r.events.try_iter() {
            if let Some(port) = msg.strip_prefix("ready ") {
                r.port = port.parse().ok()
            }
            if let Some(key) = msg.strip_prefix("closed ") {
                self.open.remove(key);
            }
            if let Some(key) = msg.strip_prefix("failed ") {
                if let Some(o) = self.open.remove(key) {
                    let detail = key
                        .strip_prefix("bot-")
                        .and_then(|id| mgr.snapshot(id))
                        .map(|s| s.last_message)
                        .unwrap_or_default();
                    self.errors
                        .push(format!("{} lost the viewer connection. {detail}", o.name));
                }
            }
        }
        if self.open.is_empty() {
            self.renderer = None;
            return false;
        }
        if r.child.try_wait().ok().flatten().is_some()
            || r.port.is_none() && r.started.elapsed() > Duration::from_secs(30)
        {
            self.fail("Renderer exited or failed to start. Bots are still independent.");
            return false;
        }
        let Some(port) = r.port else { return true };
        for key in std::mem::take(&mut self.pending) {
            let Some(o) = self.open.get(&key).cloned() else {
                continue;
            };
            self.command(Action::Open(o.clone()));
            let ok = if key.starts_with("ext-") {
                self.external.as_ref().is_some_and(|(_, _, tx)| {
                    tx.try_send(format!("{} {port} {}\n", o.name, o.nonce))
                        .is_ok()
                })
            } else {
                viewer_protocol::attach(&key[4..], port, o.nonce).is_ok()
            };
            if !ok {
                self.errors.push(format!(
                    "{} is unavailable. Try again after it connects.",
                    o.name
                ));
                self.close(key);
            }
        }
        if self
            .external
            .as_ref()
            .is_some_and(|(_, _, tx)| tx.is_closed())
        {
            if self.open.keys().any(|k| k.starts_with("ext-")) {
                self.errors
                    .push("External worker exited. See the Manhattan log for details.".into());
            }
            self.stop_external();
        }
        for key in self.open.keys().cloned().collect::<Vec<_>>() {
            if let Some(id) = key.strip_prefix("bot-") {
                if mgr.is_running(id) {
                    continue;
                }
                if let Some(s) = mgr.snapshot(id) {
                    if !s.state.is_active() {
                        if matches!(s.state, manhattan_engine::BotRunState::Error) {
                            self.errors
                                .push(format!("{} stopped. {}", s.username, s.last_message));
                        }
                        self.close(key);
                    }
                }
            }
        }
        true
    }
}
