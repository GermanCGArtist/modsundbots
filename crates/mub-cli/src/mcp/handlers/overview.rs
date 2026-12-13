use anyhow::Result;
use mub_core::{ProfileKind, VersionManager, detect_java_installations};
use serde_json::{Value, json};

use super::req_str;
use crate::mcp::McpState;

pub async fn get_status_summary(state: &McpState) -> Result<Value> {
    let _ = state.manager.adopt_running(&state.paths).await;
    let settings = state.load_settings()?;
    let accounts = state.load_accounts()?;
    let profiles = state.load_profiles()?;
    let collections = state.load_collections()?;
    let running = state.manager.list_statuses().await;
    Ok(json!({
        "data_root": state.paths.root(),
        "accounts_count": accounts.accounts.len(),
        "profiles_count": profiles.profiles.len(),
        "bot_profiles_count": profiles.profiles.iter().filter(|p| p.kind == ProfileKind::Bot).count(),
        "collections_count": collections.collections.len(),
        "tracked_instances": running.len(),
        "settings": {
            "default_java_path": settings.default_java_path,
            "batch_launch_stagger_ms": settings.batch_launch_stagger_ms,
            "max_concurrent_downloads": settings.max_concurrent_downloads,
        }
    }))
}

pub async fn detect_java() -> Result<Value> {
    let javas = tokio::task::spawn_blocking(detect_java_installations).await?;
    Ok(json!({ "installations": javas }))
}

pub async fn list_mc_versions(args: Value) -> Result<Value> {
    let snapshots = args
        .get("snapshots")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
    let vm = VersionManager::new();
    let manifest = vm.fetch_manifest().await?;
    let versions: Vec<Value> = manifest
        .versions
        .into_iter()
        .filter(|v| snapshots || v.kind == "release")
        .take(limit)
        .map(|v| json!({ "id": v.id, "type": v.kind }))
        .collect();
    Ok(json!({ "latest_release": manifest.latest.release, "versions": versions }))
}

pub async fn list_loader_versions(args: Value) -> Result<Value> {
    let mc_version = req_str(&args, "mc_version")?;
    let loader = req_str(&args, "loader")?.to_lowercase();
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(15) as usize;
    let vm = VersionManager::new();
    let items: Vec<Value> = match loader.as_str() {
        "fabric" => vm
            .fetch_fabric_loader_versions(&mc_version)
            .await?
            .into_iter()
            .take(limit)
            .map(|v| json!({ "version": v.version, "stable": v.stable }))
            .collect(),
        "quilt" => vm
            .fetch_quilt_loaders(&mc_version)
            .await?
            .into_iter()
            .take(limit)
            .map(|v| json!({ "version": v.version, "stable": v.stable }))
            .collect(),
        "neoforge" => vm
            .fetch_neoforge_versions(&mc_version)
            .await?
            .into_iter()
            .take(limit)
            .map(|v| json!({ "version": v.version, "stable": v.stable }))
            .collect(),
        other => anyhow::bail!("Unsupported loader '{other}'. Use fabric, quilt, or neoforge."),
    };
    Ok(json!({ "mc_version": mc_version, "loader": loader, "versions": items }))
}
