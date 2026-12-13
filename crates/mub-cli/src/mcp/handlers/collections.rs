use anyhow::{Context, Result};
use mub_core::{BotCollection, prepare_profile_version};
use serde_json::{Value, json};

use super::{collection_summary, refresh_if_needed, req_str, resolve_java_async, resolve_profile};
use crate::mcp::McpState;

pub async fn list_bot_collections(state: &McpState) -> Result<Value> {
    let _ = state.manager.adopt_running(&state.paths).await;
    let cols = state.load_collections()?;
    let profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let statuses = state.manager.list_statuses().await;
    let list: Vec<Value> = cols
        .collections
        .iter()
        .map(|c| collection_summary(c, &profiles, &accounts, &statuses))
        .collect();
    Ok(json!({ "collections": list }))
}

pub async fn create_bot_collection(state: &McpState, args: Value) -> Result<Value> {
    let name = req_str(&args, "name")?;
    let mut cols = state.load_collections()?;
    if cols.find_by_name(&name).is_some() {
        anyhow::bail!("A bot collection named '{name}' already exists");
    }
    let profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let mut col = BotCollection::new(&name);
    if let Some(desc) = args.get("description").and_then(|v| v.as_str()) {
        col.description = desc.to_string();
    }
    if let Some(stagger) = args.get("stagger_ms").and_then(|v| v.as_u64()) {
        col.stagger_ms = Some(stagger);
    }
    if let Some(arr) = args.get("profiles").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let p = resolve_profile(&profiles, s)?;
                col.add_profile(&p.id);
            }
        }
    }
    let statuses = state.manager.list_statuses().await;
    let summary = collection_summary(&col, &profiles, &accounts, &statuses);
    cols.upsert(col);
    state.save_collections(&cols)?;
    Ok(summary)
}

pub async fn update_bot_collection(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "collection")?;
    let mut cols = state.load_collections()?;
    let profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let col_id = cols
        .resolve(&target)
        .ok_or_else(|| anyhow::anyhow!("Collection '{target}' not found"))?
        .id
        .clone();

    if let Some(arr) = args.get("set_profiles").and_then(|v| v.as_array()) {
        let mut new_ids = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(s) = item.as_str() {
                new_ids.push(resolve_profile(&profiles, s)?.id.clone());
            }
        }
        let col = cols
            .get_mut(&col_id)
            .with_context(|| format!("Collection '{col_id}' disappeared"))?;
        col.profile_ids.clear();
        for pid in new_ids {
            col.add_profile(&pid);
        }
    }
    if let Some(arr) = args.get("add_profiles").and_then(|v| v.as_array()) {
        let mut add_ids = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(s) = item.as_str() {
                add_ids.push(resolve_profile(&profiles, s)?.id.clone());
            }
        }
        let col = cols
            .get_mut(&col_id)
            .with_context(|| format!("Collection '{col_id}' disappeared"))?;
        for pid in add_ids {
            col.add_profile(&pid);
        }
    }
    if let Some(arr) = args.get("remove_profiles").and_then(|v| v.as_array()) {
        let mut rm_ids = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(s) = item.as_str() {
                rm_ids.push(resolve_profile(&profiles, s)?.id.clone());
            }
        }
        let col = cols
            .get_mut(&col_id)
            .with_context(|| format!("Collection '{col_id}' disappeared"))?;
        for pid in rm_ids {
            col.remove_profile(&pid);
        }
    }

    let col = cols
        .get_mut(&col_id)
        .with_context(|| format!("Collection '{col_id}' disappeared"))?;
    if let Some(n) = args.get("name").and_then(|v| v.as_str()) {
        col.name = n.to_string();
    }
    if let Some(desc) = args.get("description").and_then(|v| v.as_str()) {
        col.description = desc.to_string();
    }
    if let Some(stagger) = args.get("stagger_ms").and_then(|v| v.as_u64()) {
        col.stagger_ms = Some(stagger);
    }

    let statuses = state.manager.list_statuses().await;
    let summary = collection_summary(col, &profiles, &accounts, &statuses);
    state.save_collections(&cols)?;
    Ok(summary)
}

pub fn delete_bot_collection(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "collection")?;
    let mut cols = state.load_collections()?;
    let id = cols
        .resolve(&target)
        .ok_or_else(|| anyhow::anyhow!("Collection '{target}' not found"))?
        .id
        .clone();
    let removed = cols.remove(&id);
    state.save_collections(&cols)?;
    Ok(json!({ "deleted": removed.map(|c| json!({ "id": c.id, "name": c.name })) }))
}

pub async fn prepare_bot_collection(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "collection")?;
    let cols = state.load_collections()?;
    let profiles = state.load_profiles()?;
    let settings = state.load_settings()?;
    let col = cols
        .resolve(&target)
        .ok_or_else(|| anyhow::anyhow!("Collection '{target}' not found"))?;
    let mut join_set = tokio::task::JoinSet::new();
    for pid in &col.profile_ids {
        if let Some(prof) = profiles.get(pid).cloned() {
            let paths = state.paths.clone();
            let settings = settings.clone();
            join_set.spawn(async move {
                let java_bin = resolve_java_async(&paths, &settings, &prof).await;
                match prepare_profile_version(&paths, &settings, &prof, &java_bin, |_| {}).await {
                    Ok(prep) => json!({
                        "profile": prof.name,
                        "status": "prepared",
                        "version_id": prep.version_id,
                    }),
                    Err(e) => json!({
                        "profile": prof.name,
                        "status": "failed",
                        "error": e.to_string(),
                    }),
                }
            });
        }
    }
    let mut results = Vec::new();
    while let Some(res) = join_set.join_next().await {
        if let Ok(item) = res {
            results.push(item);
        }
    }
    Ok(json!({ "collection": col.name, "results": results }))
}

pub async fn start_bot_collection(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "collection")?;
    let _ = state.manager.adopt_running(&state.paths).await;
    let mut cols = state.load_collections()?;
    let col = cols
        .resolve(&target)
        .ok_or_else(|| anyhow::anyhow!("Collection '{target}' not found"))?
        .clone();
    let profiles = state.load_profiles()?;
    let mut accounts = state.load_accounts()?;
    let settings = state.load_settings()?;

    let mut items = Vec::new();
    let mut skipped = Vec::new();
    for pid in &col.profile_ids {
        let Some(prof) = profiles.get(pid) else {
            skipped.push(json!({ "profile_id": pid, "reason": "profile not found" }));
            continue;
        };
        if state.manager.is_running(&prof.id).await {
            skipped.push(json!({ "profile": prof.name, "reason": "already running" }));
            continue;
        }
        let Some(acc_id) = prof.account_id.as_deref() else {
            skipped.push(json!({ "profile": prof.name, "reason": "no account assigned" }));
            continue;
        };
        let Some(acc) = accounts.get(acc_id).cloned() else {
            skipped.push(json!({ "profile": prof.name, "reason": "assigned account missing" }));
            continue;
        };
        let acc = refresh_if_needed(&settings, &mut accounts, acc, prof.auto_restart).await?;
        items.push((prof.clone(), acc));
    }
    state.save_accounts(&accounts)?;

    if let Some(c) = cols.get_mut(&col.id) {
        c.last_started_at = Some(chrono::Utc::now());
    }
    state.save_collections(&cols)?;

    let launch_results = state
        .manager
        .launch_batch_with_stagger(&state.paths, &settings, items, col.stagger_ms)
        .await;
    let formatted: Vec<Value> = launch_results
        .into_iter()
        .map(|(id, r)| {
            let pname = profiles.get(&id).map(|p| p.name.as_str()).unwrap_or(&id);
            match r {
                Ok(()) => json!({ "profile": pname, "status": "started" }),
                Err(e) => json!({ "profile": pname, "status": "failed", "error": e.to_string() }),
            }
        })
        .collect();
    Ok(json!({ "collection": col.name, "launched": formatted, "skipped": skipped }))
}
