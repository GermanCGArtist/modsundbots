//! Watching a game started by another launcher process, usually the GUI before it was restarted.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;

use crate::account::AccountStore;
use crate::error::{MubError, Result};
use crate::paths::AppPaths;
use crate::profile::{LauncherSettings, ProfileStore};
use crate::running::{RunningRecord, RunningStore};
use crate::window::{self, ProcessWatch};

use super::options::read_from;
use super::restart::{detect_session_restart_error, transition_to_restart};
use super::{AutoRestartContext, InstanceManager, InstanceState, push_log};

/// How often (in watcher ticks of one second) to try taking over from a launcher that is gone.
const CLAIM_EVERY_TICKS: u32 = 5;

impl AutoRestartContext {
    /// What an auto-restart needs, from disk. `None` if the profile does not have it switched on.
    fn load(paths: &AppPaths, profile_id: &str) -> Result<Option<Self>> {
        let profiles = ProfileStore::load(&paths.profiles_file())?;
        let Some(profile) = profiles.get(profile_id).filter(|p| p.auto_restart) else {
            return Ok(None);
        };
        let account_id = profile.account_id.as_deref().unwrap_or_default();
        let account = AccountStore::load(&paths.accounts_file())?
            .get(account_id)
            .cloned()
            .ok_or_else(|| MubError::AccountNotFound(account_id.to_string()))?;
        Ok(Some(Self {
            paths: paths.clone(),
            settings: LauncherSettings::load(&paths.settings_file())?,
            profile: profile.clone(),
            account,
        }))
    }
}

struct Tick {
    alive: bool,
    offset: u64,
    text: Option<String>,
    owner: bool,
    exit_code: Option<i32>,
}

impl InstanceManager {
    /// Follow the game's log and exit. If the launcher that started it is gone, this one also takes
    /// over auto-restarting it; otherwise that launcher does, and here it is only shown as stopped.
    pub(super) fn spawn_adopted_watcher(
        &self,
        rec: RunningRecord,
        generation: u64,
        paths: AppPaths,
    ) {
        let mgr = self.clone();
        let log_file = paths.logs_dir(&rec.profile_id).join("latest.log");
        let running_file = paths.running_file();
        tokio::spawn(async move {
            let log_init = log_file.clone();
            let pid = rec.pid;
            let (mut offset, initial_tail, process) = tokio::task::spawn_blocking(move || {
                let off = std::fs::metadata(&log_init).map(|m| m.len()).unwrap_or(0);
                let tail = std::fs::read_to_string(&log_init)
                    .ok()
                    .map(|text| {
                        text.lines()
                            .rev()
                            .take(200)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                (off, tail, ProcessWatch::open(pid))
            })
            .await
            .unwrap_or((0, Vec::new(), None));
            let process = Arc::new(process);

            if !initial_tail.is_empty() {
                let mut map = mgr.inner.write().await;
                if let Some(e) = map.get_mut(&rec.profile_id)
                    && e.generation == generation
                {
                    for l in initial_tail.into_iter().rev() {
                        push_log(&mut e.status, l);
                    }
                }
            }

            let mut partial = String::new();
            let mut owner = false;
            let mut tick = 0u32;
            loop {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                let try_claim = tick.is_multiple_of(CLAIM_EVERY_TICKS);
                tick = tick.wrapping_add(1);
                let (rec2, lf2, rf2) = (rec.clone(), log_file.clone(), running_file.clone());
                let process2 = Arc::clone(&process);
                let Ok(now) = tokio::task::spawn_blocking(move || {
                    let alive = rec2.is_alive();
                    let mut offset = offset;
                    let text = read_from(&lf2, &mut offset);
                    Tick {
                        alive,
                        offset,
                        text,
                        owner: owner
                            || ((try_claim || !alive)
                                && RunningStore::claim(&rf2, &rec2.profile_id, rec2.pid)),
                        exit_code: process2.as_ref().as_ref().and_then(ProcessWatch::exit_code),
                    }
                })
                .await
                else {
                    break;
                };
                offset = now.offset;
                owner = now.owner;

                let mut session_error = None;
                {
                    let mut map = mgr.inner.write().await;
                    let Some(e) = map.get_mut(&rec.profile_id) else {
                        break;
                    };
                    if e.generation != generation {
                        break; // stopped or relaunched here
                    }
                    if let Some(t) = now.text {
                        partial.push_str(&t);
                        while let Some(i) = partial.find('\n') {
                            let line: String = partial.drain(..=i).collect();
                            let line = line.trim_end();
                            session_error = session_error.or(detect_session_restart_error(line));
                            push_log(&mut e.status, line.to_string());
                        }
                    }
                }

                let reason = if !now.alive {
                    // A missing record means someone stopped the game on purpose.
                    let recorded = remove_record(&running_file, &rec).await;
                    match now.exit_code {
                        Some(code) if code != 0 && recorded && owner => {
                            Some(format!("Crashed with exit code {code}"))
                        }
                        _ => None,
                    }
                } else if owner {
                    session_error.map(str::to_string)
                } else {
                    None
                };
                if now.alive && reason.is_none() {
                    continue;
                }

                let mut ctx = None;
                let mut ctx_error = None;
                if reason.is_some() {
                    let (paths, id) = (paths.clone(), rec.profile_id.clone());
                    match tokio::task::spawn_blocking(move || AutoRestartContext::load(&paths, &id))
                        .await
                    {
                        Ok(Ok(c)) => ctx = c,
                        Ok(Err(e)) => ctx_error = Some(e.to_string()),
                        Err(e) => ctx_error = Some(e.to_string()),
                    }
                }

                let sched = {
                    let mut map = mgr.inner.write().await;
                    let Some(e) = map.get_mut(&rec.profile_id) else {
                        break;
                    };
                    if e.generation != generation {
                        break;
                    }
                    if let Some(error) = ctx_error {
                        push_log(
                            &mut e.status,
                            format!("[MUB] ERROR: Cannot auto-restart: {error}"),
                        );
                    }
                    e.auto_restart_ctx = ctx;
                    let sched = reason.and_then(|reason| {
                        if now.alive {
                            transition_to_restart(
                                e,
                                reason,
                                "stopping client and auto-restarting with fresh token",
                                false,
                                "session errors",
                            )
                        } else {
                            transition_to_restart(e, reason, "auto-restarting", true, "crashes")
                        }
                    });
                    if sched.is_none()
                        && !now.alive
                        && !matches!(e.status.state, InstanceState::Failed { .. })
                    {
                        e.status.state = InstanceState::Stopped {
                            exit_code: now.exit_code,
                        };
                        e.status.ended_at = Some(Utc::now());
                        e.status.pid = None;
                    }
                    sched
                };

                if let Some(sched) = sched {
                    if now.alive {
                        remove_record(&running_file, &rec).await;
                        let _ = tokio::task::spawn_blocking(move || window::terminate_process(pid))
                            .await;
                    }
                    mgr.spawn_auto_restart(
                        rec.profile_id,
                        sched.restart_gen,
                        sched.attempt,
                        sched.ctx,
                        now.alive,
                    );
                    break;
                }
                if !now.alive {
                    break;
                }
            }
        });
    }
}

async fn remove_record(running_file: &std::path::Path, rec: &RunningRecord) -> bool {
    let (file, id, pid) = (running_file.to_path_buf(), rec.profile_id.clone(), rec.pid);
    tokio::task::spawn_blocking(move || RunningStore::remove(&file, &id, pid))
        .await
        .unwrap_or(false)
}

// These use a real process in place of the game. Exit codes of adopted games need Windows.
#[cfg(all(test, windows))]
mod tests {
    use std::process::{Child, Command, Stdio};

    use super::*;
    use crate::account::{Account, AccountRole};
    use crate::profile::{ModLoader, Profile, ProfileKind};

    struct Setup {
        paths: AppPaths,
        profile_id: String,
        game: Child,
        /// Stands in for another launcher that is still running.
        other_launcher: Option<Child>,
    }

    /// A process that runs until its stdin closes, then exits with `code`.
    fn process(code: i32) -> Child {
        Command::new("cmd")
            .args(["/d", "/c", &format!("set /p x= & exit {code}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn setup(exit_code: i32, auto_restart: bool, launcher_running: bool) -> Setup {
        let root = std::env::temp_dir().join(format!("mub-adopt-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(root);
        paths.ensure_dirs().unwrap();
        let account = Account::new_offline("Bot", AccountRole::Bot);
        let mut profile = Profile::new("bot", ProfileKind::Bot, "1.21.4", ModLoader::Vanilla);
        profile.auto_restart = auto_restart;
        profile.account_id = Some(account.id.clone());
        let profile_id = profile.id.clone();
        AccountStore::update(&paths.accounts_file(), |s| s.upsert(account)).unwrap();
        ProfileStore {
            profiles: vec![profile],
        }
        .save(&paths.profiles_file())
        .unwrap();
        std::fs::create_dir_all(paths.logs_dir(&profile_id)).unwrap();
        std::fs::write(paths.logs_dir(&profile_id).join("latest.log"), "start\n").unwrap();

        let game = process(exit_code);
        let other_launcher = launcher_running.then(|| process(0));
        let owner_pid = other_launcher.as_ref().map_or(u32::MAX - 1, Child::id);
        RunningStore::upsert(
            &paths.running_file(),
            RunningRecord {
                profile_id: profile_id.clone(),
                profile_name: "bot".into(),
                account_name: "Bot".into(),
                pid: game.id(),
                start_time: window::process_start_time(game.id()).unwrap(),
                started_at: Utc::now(),
                owner_pid,
                owner_start_time: window::process_start_time(owner_pid).unwrap_or(0),
            },
        );
        Setup {
            paths,
            profile_id,
            game,
            other_launcher,
        }
    }

    impl Setup {
        async fn adopt(&self) -> InstanceManager {
            let mgr = InstanceManager::new();
            assert_eq!(mgr.adopt_running(&self.paths).await, 1);
            // Let the watcher open the process and claim it.
            tokio::time::sleep(Duration::from_millis(1800)).await;
            mgr
        }

        async fn state_after_running(&self, mgr: &InstanceManager) -> InstanceState {
            for _ in 0..100 {
                let state = mgr.get_status(&self.profile_id).await.unwrap().state;
                if state != InstanceState::Running {
                    // Cancel a scheduled restart before it launches a real game.
                    let _ = mgr.stop_profile(&self.profile_id).await;
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("still running");
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            for p in [Some(&mut self.game), self.other_launcher.as_mut()]
                .into_iter()
                .flatten()
            {
                let _ = p.kill();
                let _ = p.wait();
            }
            let _ = std::fs::remove_dir_all(&self.paths.root);
        }
    }

    #[tokio::test]
    async fn crashed_adopted_game_is_restarted() {
        let mut s = setup(3, true, false);
        let mgr = s.adopt().await;
        drop(s.game.stdin.take());
        let state = s.state_after_running(&mgr).await;
        assert!(
            matches!(&state, InstanceState::Restarting { attempt: 1, reason } if reason.contains("exit code 3")),
            "{state:?}"
        );
    }

    #[tokio::test]
    async fn adopted_game_closed_normally_stays_closed() {
        let mut s = setup(0, true, false);
        let mgr = s.adopt().await;
        drop(s.game.stdin.take());
        assert_eq!(
            s.state_after_running(&mgr).await,
            InstanceState::Stopped { exit_code: Some(0) }
        );
    }

    #[tokio::test]
    async fn without_auto_restart_a_crash_just_stops() {
        let mut s = setup(3, false, false);
        let mgr = s.adopt().await;
        drop(s.game.stdin.take());
        assert_eq!(
            s.state_after_running(&mgr).await,
            InstanceState::Stopped { exit_code: Some(3) }
        );
    }

    #[tokio::test]
    async fn a_running_launcher_keeps_responsibility_for_its_games() {
        let mut s = setup(3, true, true);
        let mgr = s.adopt().await;
        drop(s.game.stdin.take());
        assert_eq!(
            s.state_after_running(&mgr).await,
            InstanceState::Stopped { exit_code: Some(3) }
        );
    }

    #[tokio::test]
    async fn stopping_from_another_launcher_is_not_undone() {
        let s = setup(3, true, false);
        let owner = s.adopt().await;
        let other = InstanceManager::new();
        assert_eq!(other.adopt_running(&s.paths).await, 1);
        other.stop_profile(&s.profile_id).await.unwrap();
        let state = s.state_after_running(&owner).await;
        assert!(matches!(state, InstanceState::Stopped { .. }), "{state:?}");
    }

    #[tokio::test]
    async fn session_error_in_the_log_restarts_an_adopted_game_but_chat_does_not() {
        use std::io::Write;
        let mut s = setup(3, true, false);
        let mgr = s.adopt().await;
        let log = s.paths.logs_dir(&s.profile_id).join("latest.log");
        let mut log = std::fs::File::options().append(true).open(log).unwrap();
        writeln!(log, "[Render thread/INFO]: [CHAT] <P> invalid session").unwrap();
        tokio::time::sleep(Duration::from_millis(2200)).await;
        assert!(mgr.is_running(&s.profile_id).await);
        assert!(s.game.try_wait().unwrap().is_none());

        writeln!(log, "[Render thread/INFO]: Disconnected: Invalid session").unwrap();
        let state = s.state_after_running(&mgr).await;
        assert!(
            matches!(&state, InstanceState::Restarting { reason, .. } if reason == "Invalid session"),
            "{state:?}"
        );
        for _ in 0..50 {
            if s.game.try_wait().unwrap().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("old game still running");
    }
}
