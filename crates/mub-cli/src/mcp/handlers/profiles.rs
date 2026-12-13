use anyhow::Result;
use mub_core::{
    AccountRole, BotCollection, ContentKind, Profile, ProfileKind, list_installed_content,
    prepare_profile_version,
};
use serde_json::{Value, json};

use super::{
    parse_kind, parse_resolution_value, profile_summary, req_str, resolve_account,
    resolve_java_async, resolve_mod_loader, resolve_profile, resolve_profile_mut,
};
use crate::mcp::McpState;

pub fn list_profiles(state: &McpState, args: Value) -> Result<Value> {
    let kind_filter = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_kind)
        .transpose()?;
    let group_filter = args.get("group").and_then(|v| v.as_str());
    let profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let list: Vec<Value> = profiles
        .profiles
        .iter()
        .filter(|p| kind_filter.is_none_or(|k| p.kind == k))
        .filter(|p| {
            group_filter.is_none_or(|g| {
                p.group
                    .as_deref()
                    .is_some_and(|pg| pg.eq_ignore_ascii_case(g))
            })
        })
        .map(|p| profile_summary(&state.paths, p, &accounts))
        .collect();
    Ok(json!({ "profiles": list }))
}

pub fn get_profile(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "profile")?;
    let profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let p = resolve_profile(&profiles, &target)?;
    let mods = list_installed_content(&state.paths, &p.id, ContentKind::Mod)
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.filename)
        .collect::<Vec<_>>();
    Ok(json!({
        "profile": profile_summary(&state.paths, p, &accounts),
        "instance_dir": state.paths.instance_dir(&p.id),
        "installed_mods": mods,
    }))
}

pub async fn create_profile(state: &McpState, args: Value) -> Result<Value> {
    let name = req_str(&args, "name")?;
    let mc_version = req_str(&args, "mc_version")?;
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_kind)
        .transpose()?
        .unwrap_or(ProfileKind::Bot);
    let loader_name = args
        .get("loader")
        .and_then(|v| v.as_str())
        .unwrap_or("vanilla");
    let loader_ver = args.get("loader_version").and_then(|v| v.as_str());
    let mod_loader = resolve_mod_loader(loader_name, &mc_version, loader_ver).await?;

    let mut profiles = state.load_profiles()?;
    if profiles.find_by_name(&name).is_some() {
        anyhow::bail!("A profile named '{name}' already exists");
    }
    let mut profile = Profile::new(&name, kind, &mc_version, mod_loader);
    if let Some(acc_ref) = args.get("account").and_then(|v| v.as_str()) {
        let accounts = state.load_accounts()?;
        let acc = resolve_account(&accounts, acc_ref)?;
        profile.account_id = Some(acc.id.clone());
    }
    if let Some(g) = args.get("group").and_then(|v| v.as_str()) {
        profile.group = Some(g.to_string());
    }
    if let Some(qc) = args.get("quick_connect").and_then(|v| v.as_str()) {
        profile.quick_connect = Some(qc.to_string());
    }
    if let Some(min) = args.get("memory_min_mb").and_then(|v| v.as_u64()) {
        profile.memory_min_mb = min as u32;
    }
    if let Some(max) = args.get("memory_max_mb").and_then(|v| v.as_u64()) {
        profile.memory_max_mb = max as u32;
    }
    if let Some(ar) = args.get("auto_restart").and_then(|v| v.as_bool()) {
        profile.auto_restart = ar;
    }
    if let Some(tags) = args.get("tags").and_then(|v| v.as_array()) {
        profile.tags = tags
            .iter()
            .filter_map(|t| t.as_str().map(String::from))
            .collect();
    }

    std::fs::create_dir_all(state.paths.instance_dir(&profile.id))?;
    let accounts = state.load_accounts()?;
    let summary = profile_summary(&state.paths, &profile, &accounts);
    profiles.upsert(profile);
    state.save_profiles(&profiles)?;
    Ok(summary)
}

pub fn clone_profile(state: &McpState, args: Value) -> Result<Value> {
    let src_ref = req_str(&args, "source_profile")?;
    let new_name = req_str(&args, "new_name")?;
    let copy_files = args
        .get("copy_files")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let mut profiles = state.load_profiles()?;
    if profiles.find_by_name(&new_name).is_some() {
        anyhow::bail!("A profile named '{new_name}' already exists");
    }
    let src = resolve_profile(&profiles, &src_ref)?.clone();
    let mut cloned = Profile::clone_with_content(&state.paths, &src, &new_name, copy_files)?;
    if let Some(acc_ref) = args.get("account").and_then(|v| v.as_str()) {
        let accounts = state.load_accounts()?;
        cloned.account_id = Some(resolve_account(&accounts, acc_ref)?.id.clone());
    }
    if let Some(g) = args.get("group").and_then(|v| v.as_str()) {
        cloned.group = Some(g.to_string());
    }
    std::fs::create_dir_all(state.paths.instance_dir(&cloned.id))?;
    let accounts = state.load_accounts()?;
    let summary = profile_summary(&state.paths, &cloned, &accounts);
    profiles.upsert(cloned);
    state.save_profiles(&profiles)?;
    Ok(summary)
}

pub async fn batch_create_bots(state: &McpState, args: Value) -> Result<Value> {
    let prefix = req_str(&args, "name_prefix")?;
    let explicit_accounts: Vec<String> = args
        .get("accounts")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let auto_assign = args
        .get("auto_assign_bot_accounts")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let prepare = args
        .get("prepare")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let settings = state.load_settings()?;

    let template = if let Some(tpl_ref) = args.get("template_profile").and_then(|v| v.as_str()) {
        Some(resolve_profile(&profiles, tpl_ref)?.clone())
    } else {
        None
    };

    let base_mc_loader = if let Some(ref tpl) = template {
        (tpl.mc_version.clone(), tpl.mod_loader.clone())
    } else {
        let mc = req_str(&args, "mc_version")?;
        let loader_name = args
            .get("loader")
            .and_then(|v| v.as_str())
            .unwrap_or("vanilla");
        let loader_ver = args.get("loader_version").and_then(|v| v.as_str());
        let ml = resolve_mod_loader(loader_name, &mc, loader_ver).await?;
        (mc, ml)
    };

    let assigned_ids: Vec<String> = if !explicit_accounts.is_empty() {
        explicit_accounts
            .iter()
            .map(|r| resolve_account(&accounts, r).map(|a| a.id.clone()))
            .collect::<Result<Vec<_>>>()?
    } else if auto_assign {
        let used_ids: std::collections::HashSet<&str> = profiles
            .profiles
            .iter()
            .filter_map(|p| p.account_id.as_deref())
            .collect();
        accounts
            .accounts
            .iter()
            .filter(|a| a.role == AccountRole::Bot && !used_ids.contains(a.id.as_str()))
            .map(|a| a.id.clone())
            .collect()
    } else {
        Vec::new()
    };

    let count = args
        .get("count")
        .and_then(|v| v.as_u64())
        .map(|c| c as usize)
        .unwrap_or_else(|| {
            if !explicit_accounts.is_empty() {
                explicit_accounts.len()
            } else {
                assigned_ids.len()
            }
        });

    if count == 0 {
        anyhow::bail!(
            "count resolved to 0 (specify 'count', 'accounts', or have unassigned bot accounts)"
        );
    }

    let quick_connect = args
        .get("quick_connect")
        .and_then(|v| v.as_str())
        .map(String::from);
    let mem_max = args
        .get("memory_max_mb")
        .and_then(|v| v.as_u64())
        .map(|m| m as u32);

    let mut created = Vec::new();
    let mut created_ids = Vec::new();
    let mut idx = 1usize;

    while created.len() < count {
        let candidate_name = format!("{prefix}-{idx}");
        idx += 1;
        if profiles.find_by_name(&candidate_name).is_some() {
            continue;
        }
        let mut prof = if let Some(ref tpl) = template {
            let mut p = Profile::clone_with_content(&state.paths, tpl, &candidate_name, true)?;
            p.kind = ProfileKind::Bot;
            p
        } else {
            Profile::new(
                &candidate_name,
                ProfileKind::Bot,
                &base_mc_loader.0,
                base_mc_loader.1.clone(),
            )
        };

        if let Some(acc_id) = assigned_ids.get(created.len()) {
            prof.account_id = Some(acc_id.clone());
        }
        if let Some(ref qc) = quick_connect {
            prof.quick_connect = Some(qc.clone());
        }
        if let Some(max) = mem_max {
            prof.memory_max_mb = max;
        }

        std::fs::create_dir_all(state.paths.instance_dir(&prof.id))?;
        created_ids.push(prof.id.clone());
        created.push(prof);
    }

    if prepare && let Some(first) = created.first() {
        let java_bin = resolve_java_async(&state.paths, &settings, first).await;
        prepare_profile_version(&state.paths, &settings, first, &java_bin, |_| {}).await?;
    }

    let mut summaries = Vec::with_capacity(created.len());
    for p in created {
        summaries.push(profile_summary(&state.paths, &p, &accounts));
        profiles.upsert(p);
    }
    state.save_profiles(&profiles)?;

    let mut collection_info = Value::Null;
    if let Some(col_name) = args.get("collection_name").and_then(|v| v.as_str()) {
        let mut cols = state.load_collections()?;
        let col = if let Some(existing) = cols.find_by_name_mut(col_name) {
            for pid in &created_ids {
                existing.add_profile(pid);
            }
            existing.clone()
        } else {
            let mut c = BotCollection::new(col_name);
            for pid in &created_ids {
                c.add_profile(pid);
            }
            cols.upsert(c.clone());
            c
        };
        state.save_collections(&cols)?;
        collection_info =
            json!({ "id": col.id, "name": col.name, "member_count": col.profile_ids.len() });
    }

    Ok(json!({
        "created_count": summaries.len(),
        "prepared": prepare,
        "collection": collection_info,
        "bots": summaries,
    }))
}

pub fn update_profile(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "profile")?;
    let mut profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let p = resolve_profile_mut(&mut profiles, &target)?;

    if let Some(n) = args.get("name").and_then(|v| v.as_str()) {
        p.name = n.to_string();
    }
    if let Some(acc_ref) = args.get("account").and_then(|v| v.as_str()) {
        if acc_ref.trim().is_empty() {
            p.account_id = None;
        } else {
            p.account_id = Some(resolve_account(&accounts, acc_ref)?.id.clone());
        }
    }
    if let Some(g) = args.get("group").and_then(|v| v.as_str()) {
        p.group = if g.trim().is_empty() {
            None
        } else {
            Some(g.to_string())
        };
    }
    if let Some(qc) = args.get("quick_connect").and_then(|v| v.as_str()) {
        p.quick_connect = if qc.trim().is_empty() {
            None
        } else {
            Some(qc.to_string())
        };
    }
    if let Some(res_val) = args.get("resolution") {
        p.resolution = parse_resolution_value(res_val)?;
    }
    if let Some(v) = args.get("hide_window") {
        p.hide_window = v.as_bool();
    }
    if let Some(ar) = args.get("auto_restart").and_then(|v| v.as_bool()) {
        p.auto_restart = ar;
    }
    if let Some(min) = args.get("memory_min_mb").and_then(|v| v.as_u64()) {
        p.memory_min_mb = min as u32;
    }
    if let Some(max) = args.get("memory_max_mb").and_then(|v| v.as_u64()) {
        p.memory_max_mb = max as u32;
    }
    if let Some(jp) = args.get("java_path").and_then(|v| v.as_str()) {
        p.java_path = if jp.trim().is_empty() {
            None
        } else {
            Some(jp.to_string())
        };
    }
    if let Some(jargs) = args.get("jvm_args").and_then(|v| v.as_array()) {
        p.jvm_args = jargs
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect();
    }
    if let Some(tags) = args.get("tags").and_then(|v| v.as_array()) {
        p.tags = tags
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect();
    }
    let summary = profile_summary(&state.paths, p, &accounts);
    state.save_profiles(&profiles)?;
    Ok(summary)
}

pub fn assign_account(state: &McpState, args: Value) -> Result<Value> {
    let prof_ref = req_str(&args, "profile")?;
    let acc_ref = req_str(&args, "account")?;
    let mut profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let acc = resolve_account(&accounts, &acc_ref)?;
    let p = resolve_profile_mut(&mut profiles, &prof_ref)?;
    p.account_id = Some(acc.id.clone());
    let summary = profile_summary(&state.paths, p, &accounts);
    state.save_profiles(&profiles)?;
    Ok(summary)
}

pub fn delete_profile(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "profile")?;
    let delete_files = args
        .get("delete_files")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut profiles = state.load_profiles()?;
    let id = resolve_profile(&profiles, &target)?.id.clone();
    let removed = profiles.remove(&id);
    state.save_profiles(&profiles)?;

    let mut collections = state.load_collections()?;
    for col in &mut collections.collections {
        col.remove_profile(&id);
    }
    state.save_collections(&collections)?;

    if delete_files {
        let dir = state.paths.instance_dir(&id);
        if dir.exists() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    Ok(json!({ "deleted": removed.map(|p| json!({ "id": p.id, "name": p.name })) }))
}

pub async fn prepare_profile(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "profile")?;
    let profiles = state.load_profiles()?;
    let settings = state.load_settings()?;
    let profile = resolve_profile(&profiles, &target)?.clone();
    let java_bin = resolve_java_async(&state.paths, &settings, &profile).await;
    let prepared =
        prepare_profile_version(&state.paths, &settings, &profile, &java_bin, |_| {}).await?;
    Ok(json!({
        "profile": profile.name,
        "version_id": prepared.version_id,
        "main_class": prepared.main_class,
        "java_bin": java_bin,
        "classpath_entries": prepared.classpath.len(),
    }))
}
