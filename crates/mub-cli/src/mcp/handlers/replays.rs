use anyhow::Result;
use mub_replay::{
    SpliceOptions, archive_raw_session, delete_raw_session, record_replay_export,
    recover_orphaned_recording, resolve_replay_target_dir, resolve_spliced_replay_path,
    scan_replay_workspace, send_replay_to_target, splice_session,
};
use serde_json::{Value, json};

use super::req_str;
use crate::mcp::McpState;

pub async fn list_replay_sessions(state: &McpState) -> Result<Value> {
    let paths = state.paths.clone();
    let profiles = state.load_profiles()?;
    let scan =
        tokio::task::spawn_blocking(move || scan_replay_workspace(&paths, &profiles.profiles))
            .await??;
    Ok(serde_json::to_value(scan)?)
}

pub async fn inspect_replay_session(state: &McpState, args: Value) -> Result<Value> {
    let sid = req_str(&args, "session_id").or_else(|_| req_str(&args, "session"))?;
    let paths = state.paths.clone();
    let profiles = state.load_profiles()?;
    let scan =
        tokio::task::spawn_blocking(move || scan_replay_workspace(&paths, &profiles.profiles))
            .await??;
    let session = scan
        .sessions
        .into_iter()
        .find(|s| s.session_id == sid)
        .ok_or_else(|| anyhow::anyhow!("Replay session '{sid}' not found"))?;
    Ok(serde_json::to_value(session)?)
}

pub async fn recover_crashed_replays(state: &McpState, args: Value) -> Result<Value> {
    let filter_sid = args
        .get("session_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let paths = state.paths.clone();
    let profiles = state.load_profiles()?;
    let recovered = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<_>> {
        let scan = scan_replay_workspace(&paths, &profiles.profiles)?;
        let mut clips = Vec::new();
        for orphan in &scan.orphaned_temps {
            if let Some(ref sid) = filter_sid {
                let matches = orphan
                    .in_progress
                    .as_ref()
                    .is_some_and(|ip| &ip.session_id == sid);
                if !matches {
                    continue;
                }
            }
            clips.push(recover_orphaned_recording(&paths, orphan)?);
        }
        Ok(clips)
    })
    .await??;
    Ok(json!({
        "recovered_count": recovered.len(),
        "clips": recovered,
    }))
}

pub async fn splice_replay_session(state: &McpState, args: Value) -> Result<Value> {
    let sid = req_str(&args, "session_id")?;
    let output_name_opt = args
        .get("output_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let output_path_opt = args
        .get("output_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from);
    let deduplicate_chunks = args
        .get("deduplicate_chunks")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let insert_handoff_markers = args
        .get("insert_handoff_markers")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let drop_clip_ids: Vec<String> = args
        .get("drop_clip_ids")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let send_to = args
        .get("send_to")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let threads = args
        .get("threads")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(0);

    let paths = state.paths.clone();
    let profiles = state.load_profiles()?;
    let settings = state.load_settings()?;

    let out = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let scan = scan_replay_workspace(&paths, &profiles.profiles)?;
        let session = scan
            .sessions
            .iter()
            .find(|s| s.session_id == sid)
            .ok_or_else(|| anyhow::anyhow!("Replay session '{sid}' not found"))?;
        let output_name = output_name_opt.unwrap_or_else(|| {
            if session.project_name.is_empty() {
                session.session_id.clone()
            } else {
                session.project_name.clone()
            }
        });
        let opts = SpliceOptions {
            output_name,
            deduplicate_chunks,
            insert_handoff_markers,
            drop_clip_ids,
            threads,
        };
        let (res, rec) = splice_session(
            &paths,
            session,
            output_path_opt.as_deref(),
            &opts,
            |_| {},
            None,
        )?;
        let mut exported_to = Value::Null;
        if let Some(target_q) = send_to {
            let target_dir = resolve_replay_target_dir(&paths, &profiles, &settings, &target_q);
            let dest = send_replay_to_target(&res.output_path, &target_dir)?;
            record_replay_export(&paths, &res.output_path, &dest)?;
            exported_to = json!(dest);
        }
        Ok(json!({
            "result": res,
            "record": rec,
            "exported_to": exported_to,
        }))
    })
    .await??;
    Ok(out)
}

pub async fn send_replay_to_profile(state: &McpState, args: Value) -> Result<Value> {
    let spliced_q = req_str(&args, "spliced")?;
    let target_q = req_str(&args, "target")?;
    let paths = state.paths.clone();
    let profiles = state.load_profiles()?;
    let settings = state.load_settings()?;
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let src = resolve_spliced_replay_path(&paths, &spliced_q)?;
        let target_dir = resolve_replay_target_dir(&paths, &profiles, &settings, &target_q);
        let dest = send_replay_to_target(&src, &target_dir)?;
        record_replay_export(&paths, &src, &dest)?;
        Ok(json!({
            "source": src,
            "destination": dest,
        }))
    })
    .await??;
    Ok(res)
}

pub async fn cleanup_raw_replays(state: &McpState, args: Value) -> Result<Value> {
    let sid = req_str(&args, "session_id")?;
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("archive")
        .to_lowercase();
    let paths = state.paths.clone();
    let profiles = state.load_profiles()?;
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let scan = scan_replay_workspace(&paths, &profiles.profiles)?;
        let session = scan
            .sessions
            .iter()
            .find(|s| s.session_id == sid)
            .ok_or_else(|| anyhow::anyhow!("Replay session '{sid}' not found"))?;
        match mode.as_str() {
            "archive" => {
                let dest = archive_raw_session(&paths, session)?;
                Ok(json!({
                    "session_id": sid,
                    "mode": "archive",
                    "archive_dir": dest,
                }))
            }
            "delete" => {
                let freed = delete_raw_session(session)?;
                Ok(json!({
                    "session_id": sid,
                    "mode": "delete",
                    "freed_bytes": freed,
                }))
            }
            other => {
                anyhow::bail!("Invalid cleanup mode '{other}'; expected 'archive' or 'delete'")
            }
        }
    })
    .await??;
    Ok(res)
}
