use std::path::PathBuf;

use anyhow::Result;
use mub_archive::{
    SohoBackupMode, add_quick_map, backup_soho_snapshot, index_soho_repo_path, ingest_soho_to_map,
    init_local_soho_repo, inspect_map_store, list_quick_maps, list_soho_stats, parse_day_spec,
    repair_soho_repo_path, restore_soho_snapshot, verify_soho_repo,
};
use serde_json::{Value, json};

use super::req_str;
use crate::mcp::McpState;

pub fn list_archive_repos(state: &McpState) -> Result<Value> {
    let store = state.load_archives()?;
    let list: Vec<Value> = store
        .repos
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "name": r.name,
                "engine": r.engine,
                "soho_mode": r.soho_mode,
                "local_repo_path": r.local_repo_path,
                "rclone_remote": r.rclone_remote,
                "source_world_folder": r.source_world_folder,
                "project_tag": r.project_tag,
                "created_at": r.created_at,
            })
        })
        .collect();
    Ok(json!({ "repos": list }))
}

pub async fn soho_init_repo(args: Value) -> Result<Value> {
    let repo = PathBuf::from(req_str(&args, "repo")?);
    let repo_c = repo.clone();
    tokio::task::spawn_blocking(move || init_local_soho_repo(&repo_c)).await??;
    Ok(json!({ "repo": repo, "initialized": true }))
}

pub async fn soho_list_snapshots(args: Value) -> Result<Value> {
    let repo = PathBuf::from(req_str(&args, "repo")?);
    let stats = tokio::task::spawn_blocking(move || list_soho_stats(&repo)).await??;
    Ok(serde_json::to_value(stats)?)
}

pub async fn soho_backup_world(args: Value) -> Result<Value> {
    let repo = PathBuf::from(req_str(&args, "repo")?);
    let input = PathBuf::from(req_str(&args, "input")?);
    let id = req_str(&args, "id")?;
    let mode_str = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("zstd")
        .to_ascii_lowercase();
    let mode = match mode_str.as_str() {
        "zstd" => SohoBackupMode::Zstd,
        "chunk" => SohoBackupMode::Chunk,
        "whole" => SohoBackupMode::Whole,
        other => anyhow::bail!("Invalid Soho mode '{other}' (expected zstd, chunk, or whole)"),
    };
    let report =
        tokio::task::spawn_blocking(move || backup_soho_snapshot(&repo, &input, id, mode, None))
            .await??;
    Ok(serde_json::to_value(report)?)
}

pub async fn soho_restore_snapshot(args: Value) -> Result<Value> {
    let repo = PathBuf::from(req_str(&args, "repo")?);
    let id = req_str(&args, "id")?;
    let output = PathBuf::from(req_str(&args, "output")?);
    let zip_out = output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    let out_ret = output.clone();
    let id_ret = id.clone();
    tokio::task::spawn_blocking(move || restore_soho_snapshot(&repo, &id, &output, zip_out, None))
        .await??;
    Ok(json!({ "restored": id_ret, "output": out_ret, "zip": zip_out }))
}

pub async fn soho_verify_repo(args: Value) -> Result<Value> {
    let repo = PathBuf::from(req_str(&args, "repo")?);
    let repair = args
        .get("repair")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let report = tokio::task::spawn_blocking(move || {
        if repair {
            repair_soho_repo_path(&repo)
        } else {
            verify_soho_repo(&repo)
        }
    })
    .await??;
    Ok(serde_json::to_value(report)?)
}

pub async fn soho_index_repo(args: Value) -> Result<Value> {
    let repo = PathBuf::from(req_str(&args, "repo")?);
    let report = tokio::task::spawn_blocking(move || index_soho_repo_path(&repo)).await??;
    Ok(serde_json::to_value(report)?)
}

fn resolve_repo_and_store(
    state: &McpState,
    repo_arg: Option<&str>,
    store_arg: Option<&str>,
) -> Result<(Option<PathBuf>, PathBuf)> {
    let archives = state.load_archives()?;
    let configured = repo_arg.and_then(|key| {
        archives
            .repos
            .iter()
            .find(|r| r.id == key || r.name.eq_ignore_ascii_case(key))
    });
    let repo_path = configured
        .and_then(|r| r.local_repo_path.clone())
        .or_else(|| repo_arg.map(PathBuf::from));
    let store_path = if let Some(s) = store_arg.filter(|s| !s.trim().is_empty()) {
        PathBuf::from(s.trim())
    } else if let Some(cfg) = configured {
        cfg.effective_map_store_dir(&state.paths)
    } else if let Some(ref rp) = repo_path {
        let mut os = rp.as_os_str().to_os_string();
        os.push(".claudius");
        PathBuf::from(os)
    } else {
        anyhow::bail!("Provide either 'store' or 'repo'");
    };
    Ok((repo_path, store_path))
}

pub async fn soho_map_ingest(state: &McpState, args: Value) -> Result<Value> {
    let repo_arg = req_str(&args, "repo")?;
    let store_arg = args.get("store").and_then(|v| v.as_str());
    let (repo_opt, store_dir) = resolve_repo_and_store(state, Some(&repo_arg), store_arg)?;
    let repo =
        repo_opt.ok_or_else(|| anyhow::anyhow!("Repository '{repo_arg}' has no local path"))?;
    let days = args
        .get("days")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(parse_day_spec)
        .transpose()?;
    let store_ret = store_dir.clone();
    let (summary, reports) = tokio::task::spawn_blocking(move || {
        let mut reports = Vec::new();
        let summary = ingest_soho_to_map(&repo, &store_dir, days, None, |r| {
            reports.push(json!({
                "day": r.day,
                "snapshot": r.snapshot,
                "new_sections": r.new_sections,
                "errors": r.errors,
                "seconds": r.seconds,
            }));
        })?;
        Ok::<_, anyhow::Error>((summary, reports))
    })
    .await??;
    Ok(json!({
        "store": store_ret,
        "summary": summary,
        "days": reports,
    }))
}

pub async fn soho_map_status(state: &McpState, args: Value) -> Result<Value> {
    let repo_arg = args.get("repo").and_then(|v| v.as_str());
    let store_arg = args.get("store").and_then(|v| v.as_str());
    let (_, store_dir) = resolve_repo_and_store(state, repo_arg, store_arg)?;
    let status = tokio::task::spawn_blocking(move || inspect_map_store(&store_dir)).await?;
    Ok(serde_json::to_value(status)?)
}

pub async fn map_add_world(state: &McpState, args: Value) -> Result<Value> {
    let source = PathBuf::from(req_str(&args, "source")?);
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let paths = state.paths.clone();
    let map =
        tokio::task::spawn_blocking(move || add_quick_map(&paths, &source, name.as_deref(), None))
            .await??;
    Ok(serde_json::to_value(map)?)
}

pub async fn map_list_quick(state: &McpState) -> Result<Value> {
    Ok(json!({ "maps": list_quick_maps(&state.paths) }))
}
