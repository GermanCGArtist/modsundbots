use std::path::PathBuf;

use anyhow::Result;
use mub_core::{
    SohoBackupMode, backup_soho_snapshot, index_soho_repo_path, init_local_soho_repo,
    list_soho_stats, repair_soho_repo_path, restore_soho_snapshot, verify_soho_repo,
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
