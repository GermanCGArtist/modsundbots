use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::process::Command;

use crate::account::Account;
use crate::error::{MubError, Result};
use crate::fs_util;
use crate::paths::AppPaths;
use crate::profile::{LauncherSettings, Profile, ProfileKind};
use crate::running::{RunningRecord, RunningStore};
use crate::window;

use super::options::{ensure_option, hidden_window_jvm_args, mc_supports_quick_play, read_from};
use super::{
    AutoRestartContext, InstanceManager, InstanceState, InstanceStatus, MAX_LOG_LINES,
    RunningEntry, prepare_profile_version_with, push_log,
};

pub(crate) struct LaunchOptions<'a> {
    pub paths: &'a AppPaths,
    pub settings: &'a LauncherSettings,
    pub profile: &'a Profile,
    pub account: &'a Account,
    pub expected_restart_gen: Option<u64>,
    pub prior_restart_attempts: u32,
    pub preserved_logs: Option<VecDeque<String>>,
}

impl InstanceManager {
    /// Launch a single profile with the given account.
    pub async fn launch_profile(
        &self,
        paths: &AppPaths,
        settings: &LauncherSettings,
        profile: &Profile,
        account: &Account,
    ) -> Result<()> {
        self.launch_profile_internal(LaunchOptions {
            paths,
            settings,
            profile,
            account,
            expected_restart_gen: None,
            prior_restart_attempts: 0,
            preserved_logs: None,
        })
        .await
    }

    pub(crate) async fn launch_profile_internal(&self, opts: LaunchOptions<'_>) -> Result<()> {
        let LaunchOptions {
            paths,
            settings,
            profile,
            account,
            expected_restart_gen,
            prior_restart_attempts,
            preserved_logs,
        } = opts;

        let launch_gen = {
            let mut map = self.inner.write().await;
            let existing = map.get(&profile.id);
            if let Some(rg) = expected_restart_gen {
                match existing {
                    Some(e) if e.generation == rg && !e.manual_stop => {}
                    _ => return Ok(()),
                }
            } else if existing.is_some_and(|e| e.status.state.is_active()) {
                return Err(MubError::InstanceAlreadyRunning(profile.name.clone()));
            }
            let next_gen = existing
                .map(|e| e.generation.saturating_add(1))
                .unwrap_or(1);
            let logs = preserved_logs.unwrap_or_else(|| VecDeque::with_capacity(MAX_LOG_LINES));
            let auto_restart_ctx = profile.auto_restart.then(|| AutoRestartContext {
                paths: paths.clone(),
                settings: settings.clone(),
                profile: profile.clone(),
                account: account.clone(),
            });
            map.insert(
                profile.id.clone(),
                RunningEntry {
                    status: InstanceStatus {
                        profile_id: profile.id.clone(),
                        profile_name: profile.name.clone(),
                        account_name: account.username.clone(),
                        pid: None,
                        state: InstanceState::Preparing,
                        progress: Some("Initializing...".to_string()),
                        started_at: Utc::now(),
                        ended_at: None,
                        logs,
                        hide_window: profile.hides_window(),
                        adopted: false,
                    },
                    child: None,
                    generation: next_gen,
                    manual_stop: false,
                    auto_restart_ctx,
                    restart_attempts: prior_restart_attempts,
                },
            );
            next_gen
        };

        let natives_dir = paths.natives_dir(&profile.id);
        let game_dir = paths.instance_dir(&profile.id);
        let tmp_dir = game_dir.join(".tmp");
        if let Err(e) = tokio::fs::create_dir_all(&tmp_dir).await {
            self.mark_failed_gen(&profile.id, launch_gen, e.to_string())
                .await;
            return Err(e.into());
        }

        let inner_prog = Arc::clone(&self.inner);
        let pid_prog = profile.id.clone();
        let on_progress = Arc::new(move |msg: String| {
            let inner = Arc::clone(&inner_prog);
            let pid = pid_prog.clone();
            tokio::spawn(async move {
                let mut map = inner.write().await;
                if let Some(entry) = map.get_mut(&pid)
                    && entry.generation == launch_gen
                {
                    entry.status.progress = Some(msg.clone());
                    push_log(&mut entry.status, format!("[MUB] {msg}"));
                }
            });
        });

        let java_prog = Arc::clone(&on_progress);
        let java_bin = match crate::java::ensure_java_for_mc(
            paths,
            profile.java_path.as_deref(),
            &settings.default_java_path,
            &profile.mc_version,
            move |msg| java_prog(msg),
        )
        .await
        {
            Ok(j) => j,
            Err(e) => {
                self.mark_failed_gen(&profile.id, launch_gen, e.to_string())
                    .await;
                return Err(e);
            }
        };

        let prep_prog = Arc::clone(&on_progress);
        let prepared = match prepare_profile_version_with(
            &self.versions,
            paths,
            settings,
            profile,
            &java_bin,
            move |msg| prep_prog(msg),
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                self.mark_failed_gen(&profile.id, launch_gen, e.to_string())
                    .await;
                return Err(e);
            }
        };

        let cp_sep = if cfg!(windows) { ";" } else { ":" };
        let classpath_str = prepared
            .classpath
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(cp_sep);

        let mut cmd = Command::new(&java_bin);
        cmd.current_dir(&game_dir);
        fs_util::configure_background_tokio_command(&mut cmd);
        cmd.arg(format!("-Xms{}M", profile.memory_min_mb));
        cmd.arg(format!("-Xmx{}M", profile.memory_max_mb));
        cmd.arg(format!("-Djava.library.path={}", natives_dir.display()));
        cmd.arg("-Dminecraft.launcher.brand=ModsUndBots");
        cmd.arg(concat!(
            "-Dminecraft.launcher.version=",
            env!("CARGO_PKG_VERSION")
        ));
        cmd.arg(format!("-Dmodsundbots.profileId={}", profile.id));
        cmd.arg(format!(
            "-Dmodsundbots.profileKind={}",
            match profile.kind {
                ProfileKind::Bot => "bot",
                ProfileKind::Player => "player",
            }
        ));
        for arg in hidden_window_jvm_args(profile) {
            cmd.arg(arg);
        }
        cmd.arg(format!(
            "-Dmodsundbots.replaysDir={}",
            paths.replays_dir().display()
        ));
        let has_custom_tmpdir = prepared
            .extra_jvm_args
            .iter()
            .chain(profile.jvm_args.iter())
            .any(|a| a.starts_with("-Djava.io.tmpdir="));
        if !has_custom_tmpdir {
            cmd.arg(format!("-Djava.io.tmpdir={}", tmp_dir.display()));
        }
        for extra in &prepared.extra_jvm_args {
            if let Some(prop_key) = extra
                .strip_prefix("-D")
                .and_then(|s| s.split_once('=').map(|(k, _)| k))
                && profile
                    .jvm_args
                    .iter()
                    .any(|u| u.starts_with(&format!("-D{prop_key}=")))
            {
                continue;
            }
            cmd.arg(extra);
        }
        for extra in &profile.jvm_args {
            cmd.arg(extra);
        }
        cmd.arg("-cp").arg(&classpath_str);
        cmd.arg(&prepared.main_class);

        cmd.arg("--username").arg(&account.username);
        cmd.arg("--version").arg(&prepared.version_id);
        cmd.arg("--gameDir").arg(game_dir.as_os_str());
        cmd.arg("--assetsDir").arg(paths.assets_dir().as_os_str());
        cmd.arg("--assetIndex").arg(&prepared.asset_index_id);
        cmd.arg("--uuid").arg(&account.mc_uuid);
        cmd.arg("--accessToken")
            .arg(account.mc_access_token.as_deref().unwrap_or("0"));
        cmd.arg("--userType")
            .arg(if account.is_msa() { "msa" } else { "legacy" });
        cmd.arg("--versionType").arg("ModsUndBots");

        for extra in &prepared.extra_game_args {
            cmd.arg(extra);
        }

        if let Some((w, h)) = profile.resolution {
            cmd.arg("--width").arg(w.to_string());
            cmd.arg("--height").arg(h.to_string());
        }

        if let Some(addr) = &profile.quick_connect {
            let trimmed = addr.trim();
            if !trimmed.is_empty() {
                let (host, port) = trimmed.split_once(':').unwrap_or((trimmed, "25565"));
                if mc_supports_quick_play(&profile.mc_version) {
                    cmd.arg("--quickPlayMultiplayer")
                        .arg(format!("{host}:{port}"));
                } else {
                    cmd.arg("--server").arg(host).arg("--port").arg(port);
                }
            }
        }

        if profile.hides_window() {
            let opts_file = game_dir.join("options.txt");
            let _ = tokio::task::spawn_blocking(move || {
                ensure_option(&opts_file, "inactivityFpsLimit", "\"afk\"");
                ensure_option(&opts_file, "pauseOnLostFocus", "false");
            })
            .await;
            cmd.env("SDL_WINDOW_ACTIVATE_WHEN_SHOWN", "0");
            cmd.env("SDL_WINDOW_ACTIVATE_WHEN_RAISED", "0");
        }

        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let err = MubError::Launch(format!("Failed to spawn Java ({java_bin}): {e}"));
                self.mark_failed_gen(&profile.id, launch_gen, err.to_string())
                    .await;
                return Err(err);
            }
        };

        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let obsolete_child = {
            let mut map = self.inner.write().await;
            match map.get_mut(&profile.id) {
                Some(entry) if entry.generation == launch_gen && !entry.manual_stop => {
                    entry.status.pid = pid;
                    entry.status.state = InstanceState::Running;
                    entry.status.progress = None;
                    push_log(
                        &mut entry.status,
                        format!(
                            "[MUB] Launched '{}' (PID {:?}) using {}",
                            profile.name, pid, java_bin
                        ),
                    );
                    entry.child = Some(child);
                    None
                }
                _ => Some(child),
            }
        };
        if let Some(mut c) = obsolete_child {
            let _ = c.kill().await;
            return Ok(());
        }

        if let Some(out) = stdout {
            self.spawn_log_reader(profile.id.clone(), launch_gen, paths.running_file(), out);
        }
        if let Some(err) = stderr {
            self.spawn_log_reader(profile.id.clone(), launch_gen, paths.running_file(), err);
        }

        if let Some(p) = pid {
            let running_file = paths.running_file();
            let rec = RunningRecord {
                profile_id: profile.id.clone(),
                profile_name: profile.name.clone(),
                account_name: account.username.clone(),
                pid: p,
                start_time: 0,
                started_at: Utc::now(),
            };
            let _ = tokio::task::spawn_blocking(move || {
                let mut rec = rec;
                rec.start_time = window::process_start_time(p).unwrap_or(0);
                RunningStore::upsert(&running_file, rec);
            })
            .await;
            self.spawn_window_keeper(profile.id.clone(), p, false);
        }

        self.spawn_exit_watcher(profile.id.clone(), launch_gen, pid, paths.running_file());

        Ok(())
    }

    /// Launch multiple profiles in parallel (or with an optional stagger delay).
    pub async fn launch_batch(
        &self,
        paths: &AppPaths,
        settings: &LauncherSettings,
        items: Vec<(Profile, Account)>,
    ) -> Vec<(String, Result<()>)> {
        self.launch_batch_with_stagger(paths, settings, items, None)
            .await
    }

    /// Launch multiple profiles in parallel with an optional per-instance stagger override.
    pub async fn launch_batch_with_stagger(
        &self,
        paths: &AppPaths,
        settings: &LauncherSettings,
        items: Vec<(Profile, Account)>,
        stagger_ms_override: Option<u64>,
    ) -> Vec<(String, Result<()>)> {
        let stagger =
            Duration::from_millis(stagger_ms_override.unwrap_or(settings.batch_launch_stagger_ms));

        let futs = items
            .into_iter()
            .enumerate()
            .map(|(idx, (profile, account))| {
                let mgr = self.clone();
                let paths = paths.clone();
                let settings = settings.clone();
                async move {
                    if idx > 0 && !stagger.is_zero() {
                        tokio::time::sleep(stagger.saturating_mul(idx as u32)).await;
                    }
                    let id = profile.id.clone();
                    let res = mgr
                        .launch_profile(&paths, &settings, &profile, &account)
                        .await;
                    (id, res)
                }
            });

        futures_util::future::join_all(futs).await
    }

    /// Terminate a running or restarting instance.
    pub async fn stop_profile(&self, profile_id: &str) -> Result<()> {
        let (child_to_kill, adopted_pid) = {
            let mut map = self.inner.write().await;
            let entry = map
                .get_mut(profile_id)
                .ok_or_else(|| MubError::InstanceNotRunning(profile_id.to_string()))?;

            let was_restarting = matches!(entry.status.state, InstanceState::Restarting { .. });
            let was_active = entry.status.state.is_active();
            entry.manual_stop = true;
            entry.generation = entry.generation.saturating_add(1);

            let child_to_kill = entry.child.take();
            let adopted_pid = if child_to_kill.is_none()
                && entry.status.adopted
                && entry.status.state == InstanceState::Running
            {
                entry.status.pid
            } else {
                None
            };

            if was_active {
                entry.status.state = InstanceState::Stopped { exit_code: None };
                entry.status.ended_at = Some(Utc::now());
                entry.status.pid = None;
                entry.status.progress = None;
                push_log(
                    &mut entry.status,
                    if was_restarting {
                        "[MUB] Auto-restart cancelled.".to_string()
                    } else {
                        "[MUB] Stopped by user.".to_string()
                    },
                );
            }
            (child_to_kill, adopted_pid)
        };

        if let Some(mut child) = child_to_kill {
            let _ = child.kill().await;
        } else if let Some(pid) = adopted_pid {
            let _ = tokio::task::spawn_blocking(move || window::terminate_process(pid)).await;
        }
        Ok(())
    }

    /// Terminate all running instances.
    pub async fn stop_all(&self) -> Result<()> {
        let ids: Vec<String> = {
            let map = self.inner.read().await;
            map.keys().cloned().collect()
        };
        for id in ids {
            let _ = self.stop_profile(&id).await;
        }
        Ok(())
    }

    /// Hide or show an instance's game window; with `focus`, showing brings it to the front.
    pub async fn set_window_hidden(&self, profile_id: &str, hidden: bool, focus: bool) -> bool {
        let pid = {
            let mut map = self.inner.write().await;
            let Some(entry) = map.get_mut(profile_id) else {
                return false;
            };
            entry.status.hide_window = hidden;
            entry.status.pid
        };
        let Some(pid) = pid else { return false };
        tokio::task::spawn_blocking(move || {
            if hidden {
                window::hide_pid(pid) > 0
            } else {
                window::show_pid(pid, focus) > 0
            }
        })
        .await
        .unwrap_or(false)
    }

    /// Re-attach to instances recorded in `running.json` that are still alive but not tracked here.
    pub async fn adopt_running(&self, paths: &AppPaths) -> usize {
        let file = paths.running_file();
        let file2 = file.clone();
        let records = tokio::task::spawn_blocking(move || RunningStore::alive(&file2))
            .await
            .unwrap_or_default();
        let mut adopted = 0;
        for rec in records {
            let pid = rec.pid;
            let hidden = tokio::task::spawn_blocking(move || window::pid_hidden(pid))
                .await
                .ok()
                .flatten()
                .unwrap_or(false);

            let inserted = {
                let mut map = self.inner.write().await;
                if map
                    .get(&rec.profile_id)
                    .is_some_and(|e| e.status.state.is_active())
                {
                    false
                } else {
                    let mut status = InstanceStatus {
                        profile_id: rec.profile_id.clone(),
                        profile_name: rec.profile_name.clone(),
                        account_name: rec.account_name.clone(),
                        pid: Some(rec.pid),
                        state: InstanceState::Running,
                        progress: None,
                        started_at: rec.started_at,
                        ended_at: None,
                        logs: VecDeque::with_capacity(MAX_LOG_LINES),
                        hide_window: hidden,
                        adopted: true,
                    };
                    push_log(
                        &mut status,
                        format!(
                            "[MUB] Re-attached to running instance (PID {}); log continues from logs/latest.log",
                            rec.pid
                        ),
                    );
                    let next_gen = map
                        .get(&rec.profile_id)
                        .map(|e| e.generation.saturating_add(1))
                        .unwrap_or(1);
                    map.insert(
                        rec.profile_id.clone(),
                        RunningEntry {
                            status,
                            child: None,
                            generation: next_gen,
                            manual_stop: false,
                            auto_restart_ctx: None,
                            restart_attempts: 0,
                        },
                    );
                    true
                }
            };
            if inserted {
                self.spawn_window_keeper(rec.profile_id.clone(), rec.pid, true);
                self.spawn_adopted_watcher(
                    rec.clone(),
                    paths.logs_dir(&rec.profile_id).join("latest.log"),
                    file.clone(),
                );
                adopted += 1;
            }
        }
        adopted
    }

    fn spawn_window_keeper(&self, profile_id: String, pid: u32, adopted: bool) {
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let mut seen: std::collections::HashSet<window::Hwnd> = if adopted {
                tokio::task::spawn_blocking(move || window::find_windows(pid))
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            } else {
                Default::default()
            };
            loop {
                let elapsed = started.elapsed();
                let poll_ms = if elapsed < Duration::from_secs(30) {
                    50
                } else if elapsed < Duration::from_secs(180) {
                    150
                } else {
                    1500
                };
                tokio::time::sleep(Duration::from_millis(poll_ms)).await;
                let want_hidden = {
                    let map = inner.read().await;
                    match map.get(&profile_id) {
                        Some(e)
                            if e.status.state == InstanceState::Running
                                && e.status.pid == Some(pid) =>
                        {
                            e.status.hide_window
                        }
                        _ => break,
                    }
                };
                let new: Vec<window::Hwnd> =
                    tokio::task::spawn_blocking(move || window::find_windows(pid))
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|h| !seen.contains(h))
                        .collect();
                if new.is_empty() {
                    continue;
                }
                seen.extend(new.iter().copied());
                if want_hidden {
                    let _ = tokio::task::spawn_blocking(move || {
                        for h in new {
                            window::set_hidden(h, true);
                        }
                    })
                    .await;
                }
            }
        });
    }

    fn spawn_adopted_watcher(
        &self,
        rec: RunningRecord,
        log_file: std::path::PathBuf,
        running_file: std::path::PathBuf,
    ) {
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let log_init = log_file.clone();
            let (mut offset, initial_tail) = tokio::task::spawn_blocking(move || {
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
                (off, tail)
            })
            .await
            .unwrap_or((0, Vec::new()));

            if !initial_tail.is_empty() {
                let mut map = inner.write().await;
                if let Some(e) = map.get_mut(&rec.profile_id) {
                    for l in initial_tail.into_iter().rev() {
                        push_log(&mut e.status, l);
                    }
                }
            }

            let mut partial = String::new();
            loop {
                tokio::time::sleep(Duration::from_millis(1000)).await;
                let rec2 = rec.clone();
                let lf2 = log_file.clone();
                let (alive, next_offset, new_text) = tokio::task::spawn_blocking(move || {
                    let alive = rec2.is_alive();
                    let mut off = offset;
                    let text = read_from(&lf2, &mut off);
                    (alive, off, text)
                })
                .await
                .unwrap_or((false, offset, None));
                offset = next_offset;

                let should_remove = {
                    let mut map = inner.write().await;
                    let Some(e) = map.get_mut(&rec.profile_id) else {
                        break;
                    };
                    if !e.status.adopted {
                        break;
                    }
                    if let Some(t) = new_text {
                        partial.push_str(&t);
                        while let Some(i) = partial.find('\n') {
                            let line: String = partial.drain(..=i).collect();
                            push_log(&mut e.status, line.trim_end().to_string());
                        }
                    }
                    let stopped_here = e.status.state != InstanceState::Running;
                    if !alive && !stopped_here {
                        e.status.state = InstanceState::Stopped { exit_code: None };
                        e.status.ended_at = Some(Utc::now());
                        e.status.pid = None;
                    }
                    !alive || stopped_here
                };

                if should_remove {
                    let rf = running_file.clone();
                    let pid_str = rec.profile_id.clone();
                    let pid = rec.pid;
                    let _ = tokio::task::spawn_blocking(move || {
                        RunningStore::remove(&rf, &pid_str, pid);
                    })
                    .await;
                    break;
                }
            }
        });
    }
}
