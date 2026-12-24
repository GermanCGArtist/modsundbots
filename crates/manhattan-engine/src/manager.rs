//! Thread-safe manager tracking live Manhattan Rust bot workers for GUI and CLI.

use crate::reconnect::{IdentityRefresh, run_with_reconnect};
use crate::worker::{BotEvent, BotIdentity, BotRunConfig, EngineMode};
use anyhow::{Result, ensure};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};

const MAX_LOG_LINES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotRunState {
    Starting,
    Authenticating,
    Connected,
    Working,
    Idle,
    /// The connection dropped; the bot joins again by itself.
    Reconnecting,
    Stopped,
    Error,
}

impl BotRunState {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting
                | Self::Authenticating
                | Self::Connected
                | Self::Working
                | Self::Idle
                | Self::Reconnecting
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "CONNECTING",
            Self::Authenticating => "AUTH",
            Self::Connected => "READY",
            Self::Working => "WORKING",
            Self::Idle => "IDLE",
            Self::Reconnecting => "RECONNECTING",
            Self::Stopped => "STOPPED",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BotStatusSnapshot {
    pub account_id: String,
    pub username: String,
    pub is_online_auth: bool,
    pub server: String,
    pub mode: EngineMode,
    pub state: BotRunState,
    pub world_id: Option<String>,
    pub pos: Option<[f64; 3]>,
    pub health: f32,
    pub food: i32,
    pub active_chunk: Option<String>,
    pub completed_chunks: u32,
    pub last_message: String,
    pub logs: Vec<String>,
    pub started_at_ms: i64,
}

struct BotEntry {
    snapshot: BotStatusSnapshot,
    logs: VecDeque<String>,
    cancel_tx: Option<watch::Sender<bool>>,
}

impl BotEntry {
    fn push_log(&mut self, line: String) {
        self.snapshot.last_message = line.clone();
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
        self.snapshot.logs = self.logs.iter().cloned().collect();
    }
}

#[derive(Clone, Default)]
pub struct ManhattanManager {
    inner: Arc<Mutex<HashMap<String, BotEntry>>>,
    stops: Arc<AtomicU64>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl ManhattanManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn start_bot(
        &self,
        account_id: impl Into<String>,
        cfg: BotRunConfig,
        rt: &tokio::runtime::Handle,
    ) -> Result<()> {
        self.start_bot_with_refresh(account_id, cfg, None, rt)
    }

    /// Like [`Self::start_bot`]; `refresh` supplies a valid login before each reconnect, because
    /// Minecraft tokens expire while a bot runs.
    pub fn start_bot_with_refresh(
        &self,
        account_id: impl Into<String>,
        cfg: BotRunConfig,
        refresh: Option<IdentityRefresh>,
        rt: &tokio::runtime::Handle,
    ) -> Result<()> {
        let account_id = account_id.into();
        let username = cfg.identity.username().to_owned();
        let is_online_auth = matches!(cfg.identity, BotIdentity::Online { .. });
        let server = format!("{}:{}", cfg.host, cfg.port);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut guard = self.inner.lock().unwrap();
            if let Some(existing) = guard.get(&account_id)
                && existing.snapshot.state.is_active()
            {
                ensure!(
                    false,
                    "Manhattan Rust bot for '{username}' is already running"
                );
            }
            let mut logs = VecDeque::new();
            let init_msg = format!("Starting {username} -> {server} ({})", cfg.mode);
            logs.push_back(init_msg.clone());
            guard.insert(
                account_id.clone(),
                BotEntry {
                    snapshot: BotStatusSnapshot {
                        account_id: account_id.clone(),
                        username: username.clone(),
                        is_online_auth,
                        server,
                        mode: cfg.mode,
                        state: BotRunState::Starting,
                        world_id: None,
                        pos: None,
                        health: 20.0,
                        food: 20,
                        active_chunk: None,
                        completed_chunks: 0,
                        last_message: init_msg,
                        logs: logs.iter().cloned().collect(),
                        started_at_ms: now_ms(),
                    },
                    logs,
                    cancel_tx: Some(cancel_tx),
                },
            );
        }

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let state_map = Arc::clone(&self.inner);
        let id_for_events = account_id.clone();

        rt.spawn(async move {
            // Each connection counts its sections from zero.
            let mut completed_before = 0;
            while let Some(ev) = ev_rx.recv().await {
                let mut guard = state_map.lock().unwrap();
                let Some(entry) = guard.get_mut(&id_for_events) else {
                    break;
                };
                match ev {
                    BotEvent::Connecting => {
                        entry.snapshot.state = BotRunState::Starting;
                        entry.push_log("Connecting to server...".into());
                    }
                    BotEvent::Authenticating => {
                        entry.snapshot.state = BotRunState::Authenticating;
                        entry.push_log("Joining Mojang session...".into());
                    }
                    BotEvent::Connected => {
                        entry.snapshot.state = BotRunState::Connected;
                        entry.push_log("Entered world".into());
                    }
                    BotEvent::FleetWelcome {
                        world_id,
                        active_jobs,
                    } => {
                        entry.snapshot.world_id = Some(world_id.clone());
                        entry.snapshot.state = BotRunState::Idle;
                        entry.push_log(format!(
                            "Fleet welcome (world '{world_id}', {active_jobs} active job(s))"
                        ));
                    }
                    BotEvent::Position { x, y, z } => {
                        entry.snapshot.pos = Some([x, y, z]);
                    }
                    BotEvent::Health { health, food } => {
                        entry.snapshot.health = health;
                        entry.snapshot.food = food;
                    }
                    BotEvent::LeaseClaimed { job_id, chunk_key } => {
                        entry.snapshot.state = BotRunState::Working;
                        entry.snapshot.active_chunk = Some(chunk_key.clone());
                        entry.push_log(format!("Claimed {chunk_key} ({job_id})"));
                    }
                    BotEvent::ChunkDone {
                        chunk_key,
                        completed,
                    } => {
                        let completed = completed_before + completed;
                        entry.snapshot.completed_chunks = completed;
                        entry.snapshot.active_chunk = None;
                        entry.push_log(format!("Completed {chunk_key} (total {completed})"));
                    }
                    BotEvent::Idle => {
                        if entry.snapshot.active_chunk.is_none() {
                            entry.snapshot.state = BotRunState::Idle;
                        }
                    }
                    BotEvent::Log(msg) => {
                        entry.push_log(msg);
                    }
                    BotEvent::Reconnecting {
                        reason,
                        attempt,
                        delay_secs,
                    } => {
                        completed_before = entry.snapshot.completed_chunks;
                        entry.snapshot.active_chunk = None;
                        // stop_bot() may have won the race; its Stopped state stays.
                        if entry.cancel_tx.is_some() {
                            entry.snapshot.state = BotRunState::Reconnecting;
                        }
                        entry.push_log(format!(
                            "Connection lost ({reason}); reconnecting in {delay_secs}s (attempt {attempt})"
                        ));
                    }
                    BotEvent::Disconnected(reason) => {
                        entry.snapshot.active_chunk = None;
                        if entry.snapshot.state != BotRunState::Error {
                            entry.snapshot.state = BotRunState::Stopped;
                        }
                        entry.cancel_tx = None;
                        entry.push_log(format!("Disconnected: {reason}"));
                    }
                }
            }
        });

        let state_map = Arc::clone(&self.inner);
        let id_for_task = account_id;
        let ev_tx_err = ev_tx.clone();
        rt.spawn(async move {
            let res = run_with_reconnect(&id_for_task, cfg, refresh, cancel_rx, ev_tx).await;
            let mut guard = state_map.lock().unwrap();
            if let Some(entry) = guard.get_mut(&id_for_task) {
                entry.cancel_tx = None;
                entry.snapshot.active_chunk = None;
                match res {
                    Ok(()) => {
                        if entry.snapshot.state.is_active() {
                            entry.snapshot.state = BotRunState::Stopped;
                            entry.push_log("Stopped".into());
                        }
                    }
                    Err(err) => {
                        entry.snapshot.state = BotRunState::Error;
                        let msg = format!("{err:#}");
                        entry.push_log(format!("Error: {msg}"));
                        let _ = ev_tx_err.send(BotEvent::Log(msg));
                    }
                }
            }
        });

        Ok(())
    }

    pub fn stop_bot(&self, account_id: &str) -> bool {
        let mut guard = self.inner.lock().unwrap();
        let Some(entry) = guard.get_mut(account_id) else {
            return false;
        };
        if let Some(tx) = entry.cancel_tx.take() {
            let _ = tx.send(true);
            entry.snapshot.state = BotRunState::Stopped;
            entry.snapshot.active_chunk = None;
            entry.push_log("Stopping...".into());
            true
        } else {
            false
        }
    }

    /// How often [`Self::stop_all`] ran: whoever starts bots one after another stops when it changes.
    pub fn stop_all_count(&self) -> u64 {
        self.stops.load(Ordering::SeqCst)
    }

    pub fn stop_all(&self) -> usize {
        self.stops.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.inner.lock().unwrap();
        let mut count = 0usize;
        for entry in guard.values_mut() {
            if let Some(tx) = entry.cancel_tx.take() {
                let _ = tx.send(true);
                entry.snapshot.state = BotRunState::Stopped;
                entry.snapshot.active_chunk = None;
                entry.push_log("Stopping...".into());
                count += 1;
            }
        }
        count
    }

    pub fn is_running(&self, account_id: &str) -> bool {
        let guard = self.inner.lock().unwrap();
        guard
            .get(account_id)
            .is_some_and(|e| e.snapshot.state.is_active())
    }

    pub fn running_count(&self) -> usize {
        let guard = self.inner.lock().unwrap();
        guard
            .values()
            .filter(|e| e.snapshot.state.is_active())
            .count()
    }

    pub fn snapshots(&self) -> Vec<BotStatusSnapshot> {
        let guard = self.inner.lock().unwrap();
        let mut out: Vec<_> = guard.values().map(|e| e.snapshot.clone()).collect();
        out.sort_by(|a, b| a.username.cmp(&b.username));
        out
    }

    pub fn snapshot(&self, account_id: &str) -> Option<BotStatusSnapshot> {
        let guard = self.inner.lock().unwrap();
        guard.get(account_id).map(|e| e.snapshot.clone())
    }

    pub fn clear_logs(&self, account_id: Option<&str>) {
        let mut guard = self.inner.lock().unwrap();
        match account_id {
            Some(id) => {
                if let Some(entry) = guard.get_mut(id) {
                    entry.logs.clear();
                    entry.snapshot.logs.clear();
                }
            }
            None => {
                for entry in guard.values_mut() {
                    entry.logs.clear();
                    entry.snapshot.logs.clear();
                }
            }
        }
    }
}
