use std::collections::HashSet;

use anyhow::Result;
use mub_core::{
    CatalogClient, CatalogSort, ContentKind, CurseForgeClient, FleetUpdateOptions, ModLoader,
    Profile, ProfileKind, RunningStore, SourceFilter, import_curseforge_pack, import_mrpack,
    list_installed_content, remove_installed_content,
};
use serde_json::{Value, json};

use super::{
    parse_content_kind, parse_kind, parse_source_filter, profile_summary, req_str, resolve_profile,
};
use crate::mcp::McpState;

pub async fn search_mods(state: &McpState, args: Value) -> Result<Value> {
    let query = req_str(&args, "query")?;
    let mc_ver = args.get("mc_version").and_then(|v| v.as_str());
    let loader =
        args.get("loader")
            .and_then(|v| v.as_str())
            .and_then(|s| match s.to_lowercase().as_str() {
                "fabric" => Some(ModLoader::Fabric {
                    loader_version: String::new(),
                }),
                "neoforge" => Some(ModLoader::NeoForge {
                    loader_version: String::new(),
                }),
                "quilt" => Some(ModLoader::Quilt {
                    loader_version: String::new(),
                }),
                "forge" => Some(ModLoader::Forge {
                    loader_version: String::new(),
                }),
                _ => None,
            });
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_content_kind)
        .transpose()?
        .unwrap_or(ContentKind::Mod);
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .map(parse_source_filter)
        .transpose()?
        .unwrap_or(SourceFilter::All);
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as u32;

    let settings = state.load_settings()?;
    let client = CatalogClient::with_github(
        settings.effective_curseforge_api_key(),
        settings.effective_github_update_token(),
        settings.github_mod_repos.clone(),
    );
    let resp = client
        .search(
            source,
            kind,
            &query,
            mc_ver,
            loader.as_ref(),
            &[],
            CatalogSort::Downloads,
            0,
            limit,
        )
        .await?;
    let hits: Vec<Value> = resp
        .hits
        .into_iter()
        .map(|h| {
            json!({
                "sources": h.sources,
                "modrinth_id": h.modrinth_id,
                "curseforge_id": h.curseforge_id,
                "github_repo": h.github_repo,
                "slug": h.slug,
                "title": h.title,
                "author": h.author,
                "downloads": h.downloads,
                "description": h.description,
            })
        })
        .collect();
    Ok(json!({ "total_hits": resp.total_hits, "hits": hits }))
}

pub async fn install_mod(state: &McpState, args: Value) -> Result<Value> {
    let project = req_str(&args, "project")?;
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_content_kind)
        .transpose()?
        .unwrap_or(ContentKind::Mod);
    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .map(parse_source_filter)
        .transpose()?
        .unwrap_or(SourceFilter::All);

    let profiles = state.load_profiles()?;
    let target_profiles: Vec<Profile> = if args
        .get("all_bots")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        profiles
            .profiles
            .iter()
            .filter(|p| p.kind == ProfileKind::Bot)
            .cloned()
            .collect()
    } else if let Some(col_ref) = args.get("collection").and_then(|v| v.as_str()) {
        let cols = state.load_collections()?;
        let col = cols
            .resolve(col_ref)
            .ok_or_else(|| anyhow::anyhow!("Collection '{col_ref}' not found"))?;
        col.profile_ids
            .iter()
            .filter_map(|id| profiles.get(id).cloned())
            .collect()
    } else if let Some(prof_ref) = args.get("profile").and_then(|v| v.as_str()) {
        vec![resolve_profile(&profiles, prof_ref)?.clone()]
    } else {
        anyhow::bail!("Specify one of: profile, collection, or all_bots: true");
    };

    if target_profiles.is_empty() {
        anyhow::bail!("No matching target profiles found");
    }

    let settings = state.load_settings()?;
    let client = CatalogClient::with_github(
        settings.effective_curseforge_api_key(),
        settings.effective_github_update_token(),
        settings.github_mod_repos.clone(),
    );
    let ref_prof = &target_profiles[0];
    let (_, chosen) = client
        .resolve_install_version(
            source,
            &project,
            kind,
            Some(&ref_prof.mc_version),
            Some(&ref_prof.mod_loader),
            None,
        )
        .await?;

    let ids: Vec<String> = target_profiles.iter().map(|p| p.id.clone()).collect();
    let installed = client
        .install_with_dependencies(
            &state.paths,
            &ids,
            kind,
            &chosen,
            Some(&ref_prof.mc_version),
            Some(&ref_prof.mod_loader),
        )
        .await?;
    Ok(json!({
        "installed_files": installed,
        "target_profiles": target_profiles.iter().map(|p| &p.name).collect::<Vec<_>>(),
    }))
}

pub async fn update_mods(state: &McpState, args: Value) -> Result<Value> {
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_content_kind)
        .transpose()?;
    let check_only = args
        .get("check_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let profiles = state.load_profiles()?;
    let target_ids: Vec<String> = if args.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
        profiles.profiles.iter().map(|p| p.id.clone()).collect()
    } else if args
        .get("all_bots")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        profiles
            .profiles
            .iter()
            .filter(|p| p.kind == ProfileKind::Bot)
            .map(|p| p.id.clone())
            .collect()
    } else if let Some(col_ref) = args.get("collection").and_then(|v| v.as_str()) {
        let cols = state.load_collections()?;
        let col = cols
            .resolve(col_ref)
            .ok_or_else(|| anyhow::anyhow!("Collection '{col_ref}' not found"))?;
        col.profile_ids.clone()
    } else if let Some(prof_ref) = args.get("profile").and_then(|v| v.as_str()) {
        vec![resolve_profile(&profiles, prof_ref)?.id.clone()]
    } else {
        anyhow::bail!("Specify one of: profile, collection, all_bots: true, or all: true");
    };

    let kinds = match kind {
        Some(k) => vec![k],
        None => vec![ContentKind::Mod],
    };

    let settings = state.load_settings()?;
    let client = CatalogClient::with_github(
        settings.effective_curseforge_api_key(),
        settings.effective_github_update_token(),
        settings.github_mod_repos.clone(),
    );

    if check_only {
        let mut available = Vec::new();
        for pid in &target_ids {
            let Some(p) = profiles.get(pid) else {
                continue;
            };
            for &k in &kinds {
                let updates = client
                    .check_updates_with_disabled_repos(
                        &state.paths,
                        &p.id,
                        k,
                        &p.mc_version,
                        &p.mod_loader,
                        &settings.github_disabled_repos,
                    )
                    .await?;
                for u in updates {
                    available.push(json!({
                        "profile_id": p.id,
                        "profile_name": p.name,
                        "kind": k,
                        "source": u.source,
                        "title": u.latest_version.name,
                        "filename": u.filename,
                        "current_version": u.current_version,
                        "latest_version": u.latest_version.version_number,
                    }));
                }
            }
        }
        return Ok(json!({
            "check_only": true,
            "updates_available": available.len(),
            "updates": available,
        }));
    }

    let running_profile_ids: HashSet<String> = RunningStore::alive(&state.paths.running_file())
        .into_iter()
        .map(|r| r.profile_id)
        .collect();

    let report = client
        .auto_update_fleet(
            &state.paths,
            &profiles.profiles,
            &FleetUpdateOptions {
                target_profile_ids: target_ids,
                running_profile_ids,
                kinds,
                disabled_github_repos: settings.github_disabled_repos.clone(),
            },
            |_| {},
        )
        .await?;

    Ok(serde_json::to_value(report)?)
}

pub fn list_installed_mods(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "profile")?;
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_content_kind)
        .transpose()?
        .unwrap_or(ContentKind::Mod);
    let profiles = state.load_profiles()?;
    let p = resolve_profile(&profiles, &target)?;
    let items = list_installed_content(&state.paths, &p.id, kind)?;
    let list: Vec<Value> = items
        .into_iter()
        .map(|i| {
            json!({
                "filename": i.filename,
                "enabled": i.enabled,
                "size_bytes": i.size_bytes,
                "title": i.meta.as_ref().and_then(|m| m.title.clone()),
                "version": i.meta.as_ref().map(|m| m.version_number.clone()),
            })
        })
        .collect();
    Ok(json!({ "profile": p.name, "items": list }))
}

pub fn remove_installed_mod(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "profile")?;
    let filename = req_str(&args, "filename")?;
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_content_kind)
        .transpose()?
        .unwrap_or(ContentKind::Mod);
    let profiles = state.load_profiles()?;
    let p = resolve_profile(&profiles, &target)?;
    remove_installed_content(&state.paths, &p.id, kind, &filename)?;
    Ok(json!({ "removed": filename, "profile": p.name }))
}

pub async fn import_modpack(state: &McpState, args: Value) -> Result<Value> {
    let file_path = std::path::PathBuf::from(req_str(&args, "file_path")?);
    let name = args.get("name").and_then(|v| v.as_str());
    let kind = args
        .get("kind")
        .and_then(|v| v.as_str())
        .map(parse_kind)
        .transpose()?
        .unwrap_or(ProfileKind::Bot);
    let settings = state.load_settings()?;
    let ext = file_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let res = if ext == "mrpack" {
        import_mrpack(
            &state.paths,
            &file_path,
            name,
            kind,
            settings.max_concurrent_downloads,
            |_| {},
        )
        .await?
    } else {
        let cf_key = settings
            .effective_curseforge_api_key()
            .ok_or_else(|| anyhow::anyhow!("CurseForge API key required for .zip packs"))?;
        let cf_client = CurseForgeClient::new(cf_key);
        import_curseforge_pack(
            &state.paths,
            &file_path,
            &cf_client,
            name,
            kind,
            settings.max_concurrent_downloads,
            |_| {},
        )
        .await?
    };
    let mut profiles = state.load_profiles()?;
    let accounts = state.load_accounts()?;
    let summary = profile_summary(&state.paths, &res.profile, &accounts);
    profiles.upsert(res.profile);
    state.save_profiles(&profiles)?;
    Ok(json!({
        "profile": summary,
        "downloaded_files": res.downloaded_files,
        "extracted_overrides": res.extracted_overrides,
    }))
}
