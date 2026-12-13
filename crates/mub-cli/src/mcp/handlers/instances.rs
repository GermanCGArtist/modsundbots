use anyhow::Result;
use mub_core::{RunningStore, resolve_bot_telemetry, window};
use serde_json::{Value, json};

use super::{refresh_if_needed, req_str, resolve_profile};
use crate::mcp::McpState;

pub async fn launch_profiles(state: &McpState, args: Value) -> Result<Value> {
    let refs = args
        .get("profiles")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("Missing 'profiles' array"))?;
    let profiles = state.load_profiles()?;
    let mut accounts = state.load_accounts()?;
    let settings = state.load_settings()?;

    let mut items = Vec::new();
    for r in refs {
        let s = r
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("Profile entry must be a string"))?;
        let prof = resolve_profile(&profiles, s)?.clone();
        let acc_id = prof
            .account_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Profile '{}' has no account assigned", prof.name))?;
        let acc = accounts
            .get(acc_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Assigned account missing for '{}'", prof.name))?;
        let acc = refresh_if_needed(&settings, &mut accounts, acc, prof.auto_restart).await?;
        items.push((prof, acc));
    }
    state.save_accounts(&accounts)?;

    let results = state
        .manager
        .launch_batch(&state.paths, &settings, items)
        .await;
    let formatted: Vec<Value> = results
        .into_iter()
        .map(|(id, r)| match r {
            Ok(()) => json!({ "profile_id": id, "status": "started" }),
            Err(e) => json!({ "profile_id": id, "status": "failed", "error": e.to_string() }),
        })
        .collect();
    Ok(json!({ "results": formatted }))
}

pub async fn stop_instance(state: &McpState, args: Value) -> Result<Value> {
    let _ = state.manager.adopt_running(&state.paths).await;
    let target = req_str(&args, "profile")?;
    if target.eq_ignore_ascii_case("all") {
        state.manager.stop_all().await?;
        Ok(json!({ "stopped": "all" }))
    } else {
        let profiles = state.load_profiles()?;
        let p = resolve_profile(&profiles, &target)?;
        state.manager.stop_profile(&p.id).await?;
        Ok(json!({ "stopped": p.name }))
    }
}

pub async fn set_window_hidden(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "profile")?;
    let hidden = args
        .get("hidden")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| anyhow::anyhow!("'hidden' (boolean) is required"))?;
    let profiles = state.load_profiles()?;
    let p = resolve_profile(&profiles, &target)?;
    let rec = RunningStore::alive(&state.paths.running_file())
        .into_iter()
        .find(|r| r.profile_id == p.id)
        .ok_or_else(|| anyhow::anyhow!("'{}' is not running", p.name))?;
    state
        .manager
        .set_window_hidden(&p.id, hidden, !hidden)
        .await;
    let n = tokio::task::spawn_blocking(move || {
        if hidden {
            window::hide_pid(rec.pid)
        } else {
            window::show_pid(rec.pid, true)
        }
    })
    .await
    .unwrap_or(0);
    Ok(json!({ "profile": p.name, "hidden": hidden, "windows": n }))
}

pub async fn unhide_all_windows() -> Result<Value> {
    let shown = tokio::task::spawn_blocking(window::unhide_all_java)
        .await
        .unwrap_or(0);
    Ok(json!({ "windows_shown": shown }))
}

pub async fn list_running_instances(state: &McpState) -> Result<Value> {
    let _ = state.manager.adopt_running(&state.paths).await;
    let list = state.manager.list_statuses().await;
    let paths = state.paths.clone();
    let items: Vec<Value> = tokio::task::spawn_blocking(move || {
        list.into_iter()
            .map(|s| {
                let elapsed = s.elapsed_secs();
                let (log_summary, telemetry) =
                    resolve_bot_telemetry(&paths, &s.profile_id, &s.logs);
                json!({
                    "profile_id": s.profile_id,
                    "profile_name": s.profile_name,
                    "account_name": s.account_name,
                    "pid": s.pid,
                    "state": format!("{:?}", s.state),
                    "progress": s.progress,
                    "elapsed_secs": elapsed,
                    "adopted": s.adopted,
                    "hide_window": s.hide_window,
                    "activity": log_summary.activity.map(|a| format!("{a:?}")),
                    "connected_server": log_summary.connected_server,
                    "log_errors": log_summary.errors,
                    "log_warnings": log_summary.warnings,
                    "telemetry": telemetry,
                })
            })
            .collect()
    })
    .await?;
    Ok(json!({ "instances": items }))
}

pub async fn get_instance_logs(state: &McpState, args: Value) -> Result<Value> {
    let _ = state.manager.adopt_running(&state.paths).await;
    let target = req_str(&args, "profile")?;
    let tail = args.get("tail").and_then(|v| v.as_u64()).unwrap_or(80) as usize;
    let profiles = state.load_profiles()?;
    let p = resolve_profile(&profiles, &target)?;
    if let Some(status) = state.manager.get_status(&p.id).await
        && !status.logs.is_empty()
    {
        let start = status.logs.len().saturating_sub(tail);
        let lines: Vec<String> = status.logs.iter().skip(start).cloned().collect();
        return Ok(json!({ "profile": p.name, "lines": lines }));
    }

    let log_file = state.paths.logs_dir(&p.id).join("latest.log");
    if log_file.is_file() {
        let lines = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<String>> {
            let text = std::fs::read_to_string(&log_file)?;
            let all: Vec<&str> = text.lines().collect();
            let start = all.len().saturating_sub(tail);
            Ok(all[start..].iter().map(|l| (*l).to_string()).collect())
        })
        .await??;
        return Ok(json!({ "profile": p.name, "lines": lines }));
    }

    anyhow::bail!("No tracked session or latest.log found for '{}'", p.name);
}
