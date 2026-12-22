//! `running.json`: which game processes mub started, so a restarted mub-gui can find them again.
//!
//! Every launch (GUI, CLI or MCP) records the PID together with the process creation time; a record
//! only counts while that exact process is alive, so a reused PID is never mistaken for a bot.

use std::fs::File;
use std::path::Path;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::fs_util;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningRecord {
    pub profile_id: String,
    pub profile_name: String,
    pub account_name: String,
    pub pid: u32,
    /// Process creation time (FILETIME ticks on Windows, 0 if unknown).
    pub start_time: u64,
    pub started_at: DateTime<Utc>,
    /// The launcher process (GUI, CLI or MCP server) responsible for auto-restarting this game.
    /// 0 in records written by v0.10.16 and older.
    #[serde(default)]
    pub owner_pid: u32,
    #[serde(default)]
    pub owner_start_time: u64,
}

fn same_process_alive(pid: u32, start_time: u64) -> bool {
    if !crate::window::process_alive(pid) {
        return false;
    }
    match crate::window::process_start_time(pid) {
        Some(t) => start_time == 0 || t == start_time,
        None => start_time == 0,
    }
}

impl RunningRecord {
    /// The recorded process is still the same running process.
    pub fn is_alive(&self) -> bool {
        same_process_alive(self.pid, self.start_time)
    }

    fn owner_alive(&self) -> bool {
        self.owner_pid != 0 && same_process_alive(self.owner_pid, self.owner_start_time)
    }

    /// Make this launcher process the owner.
    pub fn owned_by_this_process(mut self) -> Self {
        self.owner_pid = std::process::id();
        self.owner_start_time = crate::window::process_start_time(self.owner_pid).unwrap_or(0);
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunningStore {
    #[serde(default)]
    pub instances: Vec<RunningRecord>,
}

/// Serializes read-modify-write cycles inside one process, paired with an exclusive
/// cross-process file lock on `running.json.lock` so GUI, CLI, and MCP never race.
static LOCK: Mutex<()> = Mutex::new(());

fn lock_cross_process(path: &Path) -> Option<File> {
    let lock_path = path.with_extension("json.lock");
    if let Some(dir) = lock_path.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        tracing::warn!(error = %e, path = %lock_path.display(), "Failed creating running lock dir");
        return None;
    }
    let file = match File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(error = %e, path = %lock_path.display(), "Failed opening running lock file");
            return None;
        }
    };
    if let Err(e) = file.lock_exclusive() {
        tracing::warn!(error = %e, path = %lock_path.display(), "Failed acquiring running lock");
        return None;
    }
    Some(file)
}

impl RunningStore {
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(s) => match serde_json::from_str(&s) {
                Ok(store) => store,
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "Corrupt running.json; starting empty");
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "Failed reading running.json");
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        fs_util::atomic_write_json(path, self)
    }

    /// Records that are still alive. Dead ones are dropped from the file, unless their owner is
    /// running: it still has to notice the exit, and a missing record tells it that the game was
    /// stopped on purpose (see [`RunningStore::remove`]).
    pub fn alive(path: &Path) -> Vec<RunningRecord> {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _flock = lock_cross_process(path);
        let mut store = Self::load(path);
        let before = store.instances.len();
        store.instances.retain(|r| r.is_alive() || r.owner_alive());
        if store.instances.len() != before
            && let Err(e) = store.save(path)
        {
            tracing::warn!(error = %e, path = %path.display(), "Failed saving pruned running.json");
        }
        store.instances.retain(RunningRecord::is_alive);
        store.instances
    }

    /// Add or replace the record for this profile.
    pub fn upsert(path: &Path, rec: RunningRecord) {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _flock = lock_cross_process(path);
        let mut store = Self::load(path);
        store.instances.retain(|r| r.profile_id != rec.profile_id);
        store.instances.push(rec);
        if let Err(e) = store.save(path) {
            tracing::warn!(error = %e, path = %path.display(), "Failed saving upserted running.json");
        }
    }

    /// Take over auto-restarting this game if its launcher is gone. Returns whether this process
    /// is now the owner; of several launchers trying, exactly one gets it.
    pub fn claim(path: &Path, profile_id: &str, pid: u32) -> bool {
        let claimable = |store: &Self| {
            store
                .instances
                .iter()
                .position(|r| r.profile_id == profile_id && r.pid == pid && !r.owner_alive())
        };
        // Look before locking: usually another launcher owns it and there is nothing to do.
        if claimable(&Self::load(path)).is_none() {
            return false;
        }
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(_flock) = lock_cross_process(path) else {
            return false;
        };
        let mut store = Self::load(path);
        let Some(i) = claimable(&store) else {
            return false;
        };
        store.instances[i] = store.instances[i].clone().owned_by_this_process();
        match store.save(path) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "Failed claiming running instance");
                false
            }
        }
    }

    /// Remove the record of this profile's process `pid`; `false` if there was none. Whoever stops
    /// a game on purpose removes its record first, so its owner knows not to restart it.
    pub fn remove(path: &Path, profile_id: &str, pid: u32) -> bool {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _flock = lock_cross_process(path);
        let mut store = Self::load(path);
        let before = store.instances.len();
        store
            .instances
            .retain(|r| !(r.profile_id == profile_id && r.pid == pid));
        let removed = store.instances.len() != before;
        if removed && let Err(e) = store.save(path) {
            tracing::warn!(error = %e, path = %path.display(), "Failed saving removed running.json");
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, pid: u32, start: u64) -> RunningRecord {
        RunningRecord {
            profile_id: id.into(),
            profile_name: id.into(),
            account_name: "bot".into(),
            pid,
            start_time: start,
            started_at: Utc::now(),
            owner_pid: 0,
            owner_start_time: 0,
        }
    }

    #[test]
    fn round_trip_upsert_remove_and_alive() {
        let dir = std::env::temp_dir().join(format!("mub-running-{}", uuid::Uuid::new_v4()));
        let path = dir.join("running.json");
        let me = std::process::id();
        let my_start = crate::window::process_start_time(me).unwrap_or(0);

        RunningStore::upsert(&path, rec("a", me, my_start));
        RunningStore::upsert(&path, rec("b", u32::MAX - 1, 1));
        RunningStore::upsert(&path, rec("a", me, my_start)); // replaces, no duplicate
        assert_eq!(RunningStore::load(&path).instances.len(), 2);

        // "b" is dead and gets pruned; "a" (this test process) is alive.
        let alive = RunningStore::alive(&path);
        assert_eq!(alive.len(), 1);
        assert_eq!(alive[0].profile_id, "a");
        assert_eq!(RunningStore::load(&path).instances.len(), 1);

        // A record with the right PID but another start time is a reused PID, not ours.
        if my_start != 0 {
            assert!(!rec("c", me, my_start + 1).is_alive());
        }

        RunningStore::remove(&path, "a", me);
        assert!(RunningStore::load(&path).instances.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_games_without_a_living_launcher_can_be_claimed() {
        let dir = std::env::temp_dir().join(format!("mub-claim-{}", uuid::Uuid::new_v4()));
        let path = dir.join("running.json");
        let me = std::process::id();
        let start = crate::window::process_start_time(me).unwrap_or(0);

        // Records from before ownership existed, and ones whose launcher is gone.
        RunningStore::upsert(&path, rec("old", me, start));
        let mut orphan = rec("orphan", me, start);
        orphan.owner_pid = u32::MAX - 1;
        RunningStore::upsert(&path, orphan);
        assert!(RunningStore::claim(&path, "old", me));
        assert!(RunningStore::claim(&path, "orphan", me));
        // Now they have a living owner (this process), so nobody else gets them.
        assert!(!RunningStore::claim(&path, "old", me));
        assert!(!RunningStore::claim(&path, "unknown", me));

        // A dead game stays recorded until its living owner has seen it, but is not "alive".
        RunningStore::upsert(&path, rec("dead", u32::MAX - 1, 1).owned_by_this_process());
        assert!(
            !RunningStore::alive(&path)
                .iter()
                .any(|r| r.profile_id == "dead")
        );
        assert!(RunningStore::remove(&path, "dead", u32::MAX - 1));
        assert!(!RunningStore::remove(&path, "dead", u32::MAX - 1));
        let _ = std::fs::remove_dir_all(dir);
    }
}
