use std::time::Duration;

use chrono::Utc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;

use crate::account::AccountStore;
use crate::profile::ProfileStore;
use crate::running::RunningStore;

use super::process::LaunchOptions;
use super::{AutoRestartContext, InstanceManager, InstanceState, RunningEntry, push_log};

const AUTO_RESTART_MAX_ATTEMPTS: u32 = 5;
const AUTO_RESTART_HEALTHY_SECS: i64 = 120;
const AUTO_RESTART_PROACTIVE_REFRESH_HOURS: i64 = 6;

pub fn auto_restart_backoff_secs(attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1).min(4);
    (5u64.saturating_mul(1u64 << shift)).min(60)
}

/// Detect Minecraft log lines indicating an invalid/expired session or client-restart auth error.
pub fn detect_session_restart_error(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    // Chat is logged as "... [CHAT] <Player> text" (newlines escaped). Players must not be able to
    // trigger a restart by writing one of the phrases below.
    if trimmed.is_empty() || trimmed.starts_with("[MUB]") || trimmed.contains("[CHAT]") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("invalid session") {
        Some("Invalid session")
    } else if lower.contains("restart your game and the launcher") {
        Some("Restart game and launcher required")
    } else if lower.contains("try restarting your game") {
        Some("Restart game required")
    } else if lower.contains("try restarting your client") {
        Some("Restart client required")
    } else if lower.contains("session has expired") {
        Some("Session has expired")
    } else if lower.contains("failed to verify username") {
        Some("Failed to verify username")
    } else if lower.contains("not authenticated with minecraft.net") {
        Some("Not authenticated with Minecraft.net")
    } else {
        None
    }
}

pub(super) struct ScheduledRestart {
    pub restart_gen: u64,
    pub attempt: u32,
    pub ctx: AutoRestartContext,
    pub old_pid: Option<u32>,
    old_child: Option<Child>,
}

/// Shared auto-restart transition helper (used by both log-line session triggers and exit/wait failures).
pub(super) fn transition_to_restart(
    entry: &mut RunningEntry,
    reason: String,
    log_action: &str,
    mark_failed_on_exhaust: bool,
    exhaust_verb: &str,
) -> Option<ScheduledRestart> {
    let ctx = entry.auto_restart_ctx.clone()?;
    let prior = if entry.status.elapsed_secs() >= AUTO_RESTART_HEALTHY_SECS {
        0
    } else {
        entry.restart_attempts
    };
    let attempt = prior + 1;
    if attempt > AUTO_RESTART_MAX_ATTEMPTS {
        if mark_failed_on_exhaust {
            let err = format!(
                "Auto-restart stopped after {AUTO_RESTART_MAX_ATTEMPTS} consecutive {exhaust_verb} ({reason})"
            );
            entry.status.state = InstanceState::Failed { error: err.clone() };
            entry.status.ended_at = Some(Utc::now());
            entry.status.pid = None;
            entry.child = None;
            push_log(&mut entry.status, format!("[MUB] ERROR: {err}"));
        } else {
            push_log(
                &mut entry.status,
                format!(
                    "[MUB] Detected {reason}, but auto-restart reached max attempts ({AUTO_RESTART_MAX_ATTEMPTS}); stopping auto-restart."
                ),
            );
        }
        return None;
    }

    let delay = auto_restart_backoff_secs(attempt);
    entry.generation = entry.generation.saturating_add(1);
    let restart_gen = entry.generation;
    entry.restart_attempts = attempt;
    entry.status.state = InstanceState::Restarting {
        attempt,
        reason: reason.clone(),
    };
    let old_pid = entry.status.pid.take();
    let old_child = entry.child.take();
    push_log(
        &mut entry.status,
        format!(
            "[MUB] {reason}; {log_action} in {delay}s (attempt {attempt}/{AUTO_RESTART_MAX_ATTEMPTS})..."
        ),
    );
    Some(ScheduledRestart {
        restart_gen,
        attempt,
        ctx,
        old_pid,
        old_child,
    })
}

impl InstanceManager {
    pub(crate) fn spawn_log_reader<R>(
        &self,
        profile_id: String,
        generation: u64,
        running_file: std::path::PathBuf,
        reader: R,
    ) where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        let mgr = self.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                let line = String::from_utf8_lossy(&buf).into_owned();
                let session_reason = detect_session_restart_error(&line);
                let trigger = {
                    let mut map = mgr.inner.write().await;
                    let Some(entry) = map.get_mut(&profile_id) else {
                        break;
                    };
                    if entry.generation != generation {
                        break;
                    }
                    push_log(&mut entry.status, line);

                    if let Some(reason) = session_reason
                        && !entry.manual_stop
                        && entry.status.state == InstanceState::Running
                    {
                        transition_to_restart(
                            entry,
                            reason.to_string(),
                            "stopping client and auto-restarting with fresh token",
                            false,
                            "session errors",
                        )
                    } else {
                        None
                    }
                };

                if let Some(mut sched) = trigger {
                    if let Some(mut c) = sched.old_child.take() {
                        let _ = c.kill().await;
                    }
                    if let Some(p) = sched.old_pid {
                        let rf = running_file.clone();
                        let pid_str = profile_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            RunningStore::remove(&rf, &pid_str, p)
                        })
                        .await;
                    }
                    mgr.spawn_auto_restart(
                        profile_id.clone(),
                        sched.restart_gen,
                        sched.attempt,
                        sched.ctx,
                        true,
                    );
                }
            }
        });
    }

    pub(crate) fn spawn_exit_watcher(
        &self,
        profile_id: String,
        generation: u64,
        pid: Option<u32>,
        running_file: std::path::PathBuf,
    ) {
        let mgr = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let (exited, restart_task) = {
                    let mut map = mgr.inner.write().await;
                    let Some(entry) = map.get_mut(&profile_id) else {
                        break;
                    };
                    if entry.generation != generation {
                        break;
                    }
                    let Some(child) = entry.child.as_mut() else {
                        break;
                    };
                    let res = child.try_wait();
                    match res {
                        Ok(Some(status)) => {
                            let code = status.code();
                            let is_crash = code != Some(0);
                            let sched = if is_crash && !entry.manual_stop {
                                let reason = match code {
                                    Some(c) => format!("Crashed with exit code {c}"),
                                    None => "Process terminated unexpectedly".to_string(),
                                };
                                transition_to_restart(
                                    entry,
                                    reason,
                                    "auto-restarting",
                                    true,
                                    "crashes",
                                )
                            } else {
                                None
                            };
                            if sched.is_none()
                                && !matches!(entry.status.state, InstanceState::Failed { .. })
                            {
                                entry.status.state = InstanceState::Stopped { exit_code: code };
                                entry.status.ended_at = Some(Utc::now());
                                entry.status.pid = None;
                                entry.child = None;
                            }
                            (true, sched)
                        }
                        Ok(None) => (false, None),
                        Err(e) => {
                            let reason = format!("Process wait failed: {e}");
                            let sched = if !entry.manual_stop {
                                transition_to_restart(
                                    entry,
                                    reason,
                                    "auto-restarting",
                                    true,
                                    "failures",
                                )
                            } else {
                                None
                            };
                            if sched.is_none()
                                && !matches!(entry.status.state, InstanceState::Failed { .. })
                            {
                                entry.status.state = InstanceState::Failed {
                                    error: e.to_string(),
                                };
                                entry.status.ended_at = Some(Utc::now());
                                entry.status.pid = None;
                                entry.child = None;
                            }
                            (true, sched)
                        }
                    }
                };

                if !exited {
                    continue;
                }
                if let Some(p) = pid {
                    let rf = running_file.clone();
                    let pid_str = profile_id.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || RunningStore::remove(&rf, &pid_str, p))
                            .await;
                }
                if let Some(sched) = restart_task {
                    mgr.spawn_auto_restart(
                        profile_id,
                        sched.restart_gen,
                        sched.attempt,
                        sched.ctx,
                        false,
                    );
                }
                break;
            }
        });
    }

    pub(crate) fn spawn_auto_restart(
        &self,
        profile_id: String,
        mut restart_gen: u64,
        mut attempt: u32,
        mut ctx: AutoRestartContext,
        mut force_refresh: bool,
    ) {
        let mgr = self.clone();
        tokio::spawn(async move {
            loop {
                let delay_secs = auto_restart_backoff_secs(attempt);
                let deadline = std::time::Instant::now() + Duration::from_secs(delay_secs);
                loop {
                    {
                        let map = mgr.inner.read().await;
                        match map.get(&profile_id) {
                            Some(e) if e.generation == restart_gen && !e.manual_stop => {}
                            _ => return,
                        }
                    }
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let step = (deadline - now).min(Duration::from_millis(500));
                    tokio::time::sleep(step).await;
                }

                let paths_for_load = ctx.paths.clone();
                let pid_for_load = profile_id.clone();
                let (fresh_prof, fresh_acc_store) = tokio::task::spawn_blocking(move || {
                    let prof = ProfileStore::load(&paths_for_load.profiles_file())
                        .ok()
                        .and_then(|s| s.get(&pid_for_load).cloned());
                    let accs = AccountStore::load(&paths_for_load.accounts_file())
                        .map_err(|e| e.to_string());
                    (prof, accs)
                })
                .await
                .unwrap_or_else(|e| (None, Err(e.to_string())));

                if let Some(p) = fresh_prof {
                    ctx.profile = p;
                }
                if !ctx.profile.auto_restart {
                    let mut map = mgr.inner.write().await;
                    if let Some(e) = map.get_mut(&profile_id)
                        && e.generation == restart_gen
                    {
                        e.status.state = InstanceState::Stopped { exit_code: None };
                        e.status.ended_at = Some(Utc::now());
                        e.status.pid = None;
                        push_log(
                            &mut e.status,
                            "[MUB] Auto-restart disabled on profile; cancelled.".to_string(),
                        );
                    }
                    return;
                }

                match &fresh_acc_store {
                    Ok(acc_store) => {
                        if let Some(acc_id) = ctx.profile.account_id.as_deref()
                            && let Some(fresh_acc) = acc_store.get(acc_id)
                        {
                            ctx.account = fresh_acc.clone();
                        }
                    }
                    Err(e) => {
                        let mut map = mgr.inner.write().await;
                        if let Some(entry) = map.get_mut(&profile_id)
                            && entry.generation == restart_gen
                        {
                            push_log(
                                &mut entry.status,
                                format!(
                                    "[MUB] Warning: could not read the accounts file ({e}); using the login from the last launch."
                                ),
                            );
                        }
                    }
                }

                if ctx.account.is_msa()
                    && (force_refresh
                        || ctx.account.needs_proactive_refresh(chrono::Duration::hours(
                            AUTO_RESTART_PROACTIVE_REFRESH_HOURS,
                        )))
                {
                    {
                        let mut map = mgr.inner.write().await;
                        match map.get_mut(&profile_id) {
                            Some(e) if e.generation == restart_gen && !e.manual_stop => {
                                push_log(
                                    &mut e.status,
                                    format!(
                                        "[MUB] Refreshing MSA auth token for {}...",
                                        ctx.account.username
                                    ),
                                );
                            }
                            _ => return,
                        }
                    }

                    let refresh_res =
                        crate::account::MsaAuthClient::new(&ctx.settings.msa_client_id)
                            .refresh_account(&ctx.account)
                            .await;

                    match refresh_res {
                        Ok(refreshed) => {
                            ctx.account = refreshed.clone();
                            let acc_path = ctx.paths.accounts_file();
                            let save_res = tokio::task::spawn_blocking(move || {
                                AccountStore::save_refreshed(&acc_path, &refreshed)
                            })
                            .await;
                            if let Ok(Err(e)) = save_res {
                                let mut map = mgr.inner.write().await;
                                if let Some(entry) = map.get_mut(&profile_id)
                                    && entry.generation == restart_gen
                                {
                                    push_log(
                                        &mut entry.status,
                                        format!(
                                            "[MUB] Warning: failed to persist refreshed token: {e}"
                                        ),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            let err_msg = format!("Auth refresh failed: {e}");
                            if force_refresh {
                                if attempt < AUTO_RESTART_MAX_ATTEMPTS {
                                    attempt += 1;
                                    let reason = err_msg.clone();
                                    let next_delay = auto_restart_backoff_secs(attempt);
                                    let mut map = mgr.inner.write().await;
                                    match map.get_mut(&profile_id) {
                                        Some(entry)
                                            if entry.generation == restart_gen
                                                && !entry.manual_stop =>
                                        {
                                            entry.generation = entry.generation.saturating_add(1);
                                            restart_gen = entry.generation;
                                            entry.restart_attempts = attempt;
                                            entry.status.state =
                                                InstanceState::Restarting { attempt, reason };
                                            push_log(
                                                &mut entry.status,
                                                format!(
                                                    "[MUB] {err_msg}; retrying in {next_delay}s (attempt {attempt}/{AUTO_RESTART_MAX_ATTEMPTS})..."
                                                ),
                                            );
                                        }
                                        _ => return,
                                    }
                                    continue;
                                } else {
                                    mgr.mark_failed_gen(
                                        &profile_id,
                                        restart_gen,
                                        format!(
                                            "Auto-restart auth refresh failed after {attempt} attempts: {e}"
                                        ),
                                    )
                                    .await;
                                    return;
                                }
                            } else {
                                let mut map = mgr.inner.write().await;
                                if let Some(entry) = map.get_mut(&profile_id)
                                    && entry.generation == restart_gen
                                {
                                    push_log(
                                        &mut entry.status,
                                        format!("[MUB] Warning: {err_msg}; continuing relaunch."),
                                    );
                                }
                            }
                        }
                    }
                }

                let preserved_logs = {
                    let map = mgr.inner.read().await;
                    match map.get(&profile_id) {
                        Some(e) if e.generation == restart_gen && !e.manual_stop => {
                            e.status.logs.clone()
                        }
                        _ => return,
                    }
                };

                let res = Box::pin(mgr.launch_profile_internal(LaunchOptions {
                    paths: &ctx.paths,
                    settings: &ctx.settings,
                    profile: &ctx.profile,
                    account: &ctx.account,
                    expected_restart_gen: Some(restart_gen),
                    prior_restart_attempts: attempt,
                    preserved_logs: Some(preserved_logs),
                }))
                .await;

                match res {
                    Ok(()) => return,
                    Err(e) => {
                        if attempt >= AUTO_RESTART_MAX_ATTEMPTS {
                            return;
                        }
                        let mut map = mgr.inner.write().await;
                        let Some(entry) = map.get_mut(&profile_id) else {
                            return;
                        };
                        // `launch_profile_internal` increments `restart_gen` by 1 when it starts;
                        // if the generation moved past that, another launch or stop took over.
                        if entry.manual_stop || entry.generation != restart_gen.saturating_add(1) {
                            return;
                        }
                        attempt += 1;
                        let reason = format!("Relaunch failed: {e}");
                        force_refresh = false;
                        entry.generation = entry.generation.saturating_add(1);
                        restart_gen = entry.generation;
                        entry.restart_attempts = attempt;
                        entry.status.ended_at = None;
                        entry.status.state = InstanceState::Restarting {
                            attempt,
                            reason: reason.clone(),
                        };
                        let next_delay = auto_restart_backoff_secs(attempt);
                        push_log(
                            &mut entry.status,
                            format!(
                                "[MUB] {reason}; retrying in {next_delay}s (attempt {attempt}/{AUTO_RESTART_MAX_ATTEMPTS})..."
                            ),
                        );
                    }
                }
            }
        });
    }
}
