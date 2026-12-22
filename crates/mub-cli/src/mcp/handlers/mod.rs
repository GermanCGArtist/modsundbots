pub mod accounts;
pub mod archives;
pub mod collections;
pub mod instances;
pub mod mods;
pub mod overview;
pub mod profiles;
pub mod replays;
pub mod servers;

use anyhow::Result;
use mub_core::{
    Account, AccountRole, AccountStore, AppPaths, BotCollection, ContentKind, LauncherSettings,
    ModLoader, Profile, ProfileKind, ProfileStore, SourceFilter, ensure_java_for_mc,
    list_installed_content,
};
use serde_json::{Value, json};

use super::McpState;

pub async fn call_tool(state: &McpState, name: &str, args: Value) -> Result<Value> {
    match name {
        "get_status_summary" => overview::get_status_summary(state).await,
        "detect_java" => overview::detect_java().await,
        "list_mc_versions" => overview::list_mc_versions(args).await,
        "list_loader_versions" => overview::list_loader_versions(args).await,

        "list_accounts" => accounts::list_accounts(state, args),
        "add_offline_account" => accounts::add_offline_account(state, args),
        "remove_account" => accounts::remove_account(state, args),
        "start_msa_device_login" => accounts::start_msa_device_login(state).await,
        "complete_msa_device_login" => accounts::complete_msa_device_login(state, args).await,

        "list_profiles" => profiles::list_profiles(state, args),
        "get_profile" => profiles::get_profile(state, args),
        "create_profile" => profiles::create_profile(state, args).await,
        "clone_profile" => profiles::clone_profile(state, args),
        "batch_create_bots" => profiles::batch_create_bots(state, args).await,
        "update_profile" => profiles::update_profile(state, args),
        "assign_account" => profiles::assign_account(state, args),
        "delete_profile" => profiles::delete_profile(state, args),
        "prepare_profile" => profiles::prepare_profile(state, args).await,

        "search_mods" => mods::search_mods(state, args).await,
        "install_mod" => mods::install_mod(state, args).await,
        "update_mods" => mods::update_mods(state, args).await,
        "list_installed_mods" => mods::list_installed_mods(state, args),
        "remove_installed_mod" => mods::remove_installed_mod(state, args),
        "import_modpack" => mods::import_modpack(state, args).await,

        "list_bot_collections" => collections::list_bot_collections(state).await,
        "create_bot_collection" => collections::create_bot_collection(state, args).await,
        "update_bot_collection" => collections::update_bot_collection(state, args).await,
        "delete_bot_collection" => collections::delete_bot_collection(state, args),
        "prepare_bot_collection" => collections::prepare_bot_collection(state, args).await,
        "start_bot_collection" => collections::start_bot_collection(state, args).await,

        "launch_profiles" => instances::launch_profiles(state, args).await,
        "stop_instance" => instances::stop_instance(state, args).await,
        "set_window_hidden" => instances::set_window_hidden(state, args).await,
        "unhide_all_windows" => instances::unhide_all_windows().await,
        "list_running_instances" => instances::list_running_instances(state).await,
        "get_instance_logs" => instances::get_instance_logs(state, args).await,

        "list_replay_sessions" => replays::list_replay_sessions(state).await,
        "inspect_replay_session" => replays::inspect_replay_session(state, args).await,
        "recover_crashed_replays" => replays::recover_crashed_replays(state, args).await,
        "splice_replay_session" => replays::splice_replay_session(state, args).await,
        "send_replay_to_profile" => replays::send_replay_to_profile(state, args).await,
        "cleanup_raw_replays" => replays::cleanup_raw_replays(state, args).await,

        "list_archive_repos" => archives::list_archive_repos(state),
        "soho_init_repo" => archives::soho_init_repo(args).await,
        "soho_list_snapshots" => archives::soho_list_snapshots(args).await,
        "soho_backup_world" => archives::soho_backup_world(args).await,
        "soho_restore_snapshot" => archives::soho_restore_snapshot(args).await,
        "soho_verify_repo" => archives::soho_verify_repo(args).await,
        "soho_index_repo" => archives::soho_index_repo(args).await,
        "soho_map_ingest" => archives::soho_map_ingest(state, args).await,
        "soho_map_status" => archives::soho_map_status(state, args).await,
        "map_add_world" => archives::map_add_world(state, args).await,
        "map_list_quick" => archives::map_list_quick(state).await,

        "list_server_providers" => servers::list_server_providers(state),
        "add_server_provider" => servers::add_server_provider(state, args),
        "remove_server_provider" => servers::remove_server_provider(state, args),
        "list_remote_servers" => servers::list_remote_servers(state, args).await,
        "get_remote_server_status" => servers::get_remote_server_status(state, args).await,
        "send_remote_server_power" => servers::send_remote_server_power(state, args).await,
        "send_remote_server_command" => servers::send_remote_server_command(state, args).await,
        "list_remote_files" => servers::list_remote_files(state, args).await,
        "read_remote_file" => servers::read_remote_file(state, args).await,
        "write_remote_file" => servers::write_remote_file(state, args).await,
        "delete_remote_file" => servers::delete_remote_file(state, args).await,
        "list_remote_backups" => servers::list_remote_backups(state, args).await,
        "create_remote_backup" => servers::create_remote_backup(state, args).await,
        "restore_remote_backup" => servers::restore_remote_backup(state, args).await,
        "delete_remote_backup" => servers::delete_remote_backup(state, args).await,

        other => anyhow::bail!("Unknown MCP tool '{other}'"),
    }
}

pub fn req_str(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing required string parameter '{key}'"))
}

pub fn parse_role(s: &str) -> Result<AccountRole> {
    match s.to_lowercase().as_str() {
        "player" => Ok(AccountRole::Player),
        "bot" => Ok(AccountRole::Bot),
        _ => anyhow::bail!("Invalid role '{s}'. Expected 'player' or 'bot'."),
    }
}

pub fn parse_kind(s: &str) -> Result<ProfileKind> {
    match s.to_lowercase().as_str() {
        "player" => Ok(ProfileKind::Player),
        "bot" => Ok(ProfileKind::Bot),
        _ => anyhow::bail!("Invalid kind '{s}'. Expected 'player' or 'bot'."),
    }
}

pub fn parse_content_kind(s: &str) -> Result<ContentKind> {
    match s.to_lowercase().as_str() {
        "mod" => Ok(ContentKind::Mod),
        "modpack" => Ok(ContentKind::Modpack),
        "resourcepack" => Ok(ContentKind::ResourcePack),
        "shader" => Ok(ContentKind::Shader),
        "datapack" => Ok(ContentKind::DataPack),
        _ => anyhow::bail!("Invalid content kind '{s}'."),
    }
}

pub fn parse_source_filter(s: &str) -> Result<SourceFilter> {
    match s.to_lowercase().as_str() {
        "all" => Ok(SourceFilter::All),
        "modrinth" => Ok(SourceFilter::Modrinth),
        "curseforge" => Ok(SourceFilter::CurseForge),
        "github" | "gh" => Ok(SourceFilter::GitHub),
        _ => anyhow::bail!("Invalid source '{s}'."),
    }
}

pub fn parse_resolution_value(val: &Value) -> Result<Option<(u32, u32)>> {
    match val {
        Value::Null => Ok(None),
        Value::Array(arr) => {
            if arr.len() != 2 {
                anyhow::bail!("resolution array must have exactly [width, height]");
            }
            let w = arr[0]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("resolution width must be a positive integer"))?
                as u32;
            let h = arr[1]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("resolution height must be a positive integer"))?
                as u32;
            if w == 0 || h == 0 {
                anyhow::bail!("resolution dimensions must be positive");
            }
            Ok(Some((w, h)))
        }
        Value::Object(map) => {
            let w = map
                .get("width")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("resolution.width must be a positive integer"))?
                as u32;
            let h =
                map.get("height").and_then(|v| v.as_u64()).ok_or_else(|| {
                    anyhow::anyhow!("resolution.height must be a positive integer")
                })? as u32;
            if w == 0 || h == 0 {
                anyhow::bail!("resolution dimensions must be positive");
            }
            Ok(Some((w, h)))
        }
        Value::String(s) => crate::commands::parse_resolution_str(s),
        _ => anyhow::bail!(
            "Invalid resolution value (expected [w, h], {{width, height}}, 'WxH', or null)"
        ),
    }
}

pub fn resolve_account<'a>(store: &'a AccountStore, id_or_name: &str) -> Result<&'a Account> {
    store
        .resolve(id_or_name)
        .ok_or_else(|| anyhow::anyhow!("Account '{id_or_name}' not found"))
}

pub fn resolve_profile<'a>(store: &'a ProfileStore, id_or_name: &str) -> Result<&'a Profile> {
    store
        .resolve(id_or_name)
        .ok_or_else(|| anyhow::anyhow!("Profile '{id_or_name}' not found"))
}

pub fn resolve_profile_mut<'a>(
    store: &'a mut ProfileStore,
    id_or_name: &str,
) -> Result<&'a mut Profile> {
    store
        .resolve_mut(id_or_name)
        .ok_or_else(|| anyhow::anyhow!("Profile '{id_or_name}' not found"))
}

pub async fn resolve_mod_loader(
    loader: &str,
    mc_version: &str,
    loader_version: Option<&str>,
) -> Result<ModLoader> {
    crate::commands::resolve_mod_loader(loader, mc_version, loader_version).await
}

pub async fn resolve_java_async(
    paths: &AppPaths,
    settings: &LauncherSettings,
    profile: &Profile,
) -> String {
    ensure_java_for_mc(
        paths,
        profile.java_path.as_deref(),
        &settings.default_java_path,
        &profile.mc_version,
        |_| {},
    )
    .await
    .unwrap_or_else(|_| {
        profile
            .java_path
            .clone()
            .unwrap_or_else(|| settings.default_java_path.clone())
    })
}

/// The account with a valid token, refreshed (and saved) if needed.
pub async fn refresh_if_needed(
    state: &McpState,
    settings: &LauncherSettings,
    accounts: &mut AccountStore,
    acc: Account,
    proactive: bool,
) -> Result<Account> {
    let hours = proactive.then_some(6);
    let (fresh, refreshed) = accounts
        .ensure_fresh_account(&acc.id, &settings.msa_client_id, hours)
        .await?;
    if refreshed {
        AccountStore::save_refreshed(&state.paths.accounts_file(), &fresh)?;
    }
    Ok(fresh)
}

pub fn profile_summary(paths: &AppPaths, p: &Profile, accounts: &AccountStore) -> Value {
    let acc_name = p
        .account_id
        .as_deref()
        .and_then(|id| accounts.get(id))
        .map(|a| a.username.as_str());
    let mods_count = list_installed_content(paths, &p.id, ContentKind::Mod)
        .map(|v| v.len())
        .unwrap_or(0);
    json!({
        "id": p.id,
        "name": p.name,
        "kind": p.kind,
        "mc_version": p.mc_version,
        "mod_loader": p.mod_loader.to_string(),
        "account_id": p.account_id,
        "account_username": acc_name,
        "group": p.group,
        "quick_connect": p.quick_connect,
        "resolution": p.resolution,
        "memory_min_mb": p.memory_min_mb,
        "memory_max_mb": p.memory_max_mb,
        "auto_restart": p.auto_restart,
        "mods_count": mods_count,
    })
}

pub fn collection_summary(
    c: &BotCollection,
    profiles: &ProfileStore,
    accounts: &AccountStore,
    statuses: &[mub_core::InstanceStatus],
) -> Value {
    let members: Vec<Value> = c
        .profile_ids
        .iter()
        .map(|pid| {
            if let Some(p) = profiles.get(pid) {
                let acc = p
                    .account_id
                    .as_deref()
                    .and_then(|id| accounts.get(id))
                    .map(|a| a.username.as_str());
                let state = statuses
                    .iter()
                    .find(|s| s.profile_id == p.id)
                    .map(|s| format!("{:?}", s.state))
                    .unwrap_or_else(|| "Idle".to_string());
                json!({
                    "id": p.id,
                    "name": p.name,
                    "account": acc,
                    "mc_version": p.mc_version,
                    "state": state,
                })
            } else {
                json!({ "id": pid, "missing": true })
            }
        })
        .collect();
    json!({
        "id": c.id,
        "name": c.name,
        "description": c.description,
        "stagger_ms": c.stagger_ms,
        "member_count": c.profile_ids.len(),
        "last_started_at": c.last_started_at,
        "members": members,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::handle_request;
    use crate::mcp::protocol::JsonRpcRequest;

    #[tokio::test]
    async fn mcp_initialize_tools_and_batch_bots_flow() {
        let dir = std::env::temp_dir().join(format!("mub_mcp_test_{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        paths.ensure_dirs().unwrap();
        let state = McpState::new(paths);

        // 1. initialize
        let init_resp = handle_request(
            &state,
            JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(1)),
                method: "initialize".into(),
                params: json!({}),
            },
        )
        .await
        .unwrap();
        assert!(init_resp.error.is_none());
        assert_eq!(
            init_resp.result.unwrap()["serverInfo"]["name"],
            "modsundbots-mcp"
        );

        // 2. tools/list
        let list_resp = handle_request(
            &state,
            JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(2)),
                method: "tools/list".into(),
                params: json!({}),
            },
        )
        .await
        .unwrap();
        let tools = list_resp.result.unwrap()["tools"]
            .as_array()
            .unwrap()
            .clone();
        for required_tool in [
            "batch_create_bots",
            "start_bot_collection",
            "list_replay_sessions",
            "inspect_replay_session",
            "recover_crashed_replays",
            "splice_replay_session",
            "send_replay_to_profile",
            "cleanup_raw_replays",
            "update_mods",
            "unhide_all_windows",
            "list_archive_repos",
            "soho_init_repo",
            "soho_list_snapshots",
            "soho_backup_world",
            "soho_restore_snapshot",
            "soho_verify_repo",
            "soho_index_repo",
            "soho_map_ingest",
            "soho_map_status",
            "map_add_world",
            "map_list_quick",
        ] {
            assert!(
                tools.iter().any(|t| t["name"] == required_tool),
                "missing MCP tool {required_tool}"
            );
        }

        let empty_replays = call_tool(&state, "list_replay_sessions", json!({}))
            .await
            .unwrap();
        assert_eq!(empty_replays["sessions"].as_array().unwrap().len(), 0);

        // 3. Add two offline bot accounts
        for bot_name in ["AlphaBot", "BetaBot"] {
            let r = call_tool(
                &state,
                "add_offline_account",
                json!({ "username": bot_name, "role": "bot" }),
            )
            .await
            .unwrap();
            assert_eq!(r["username"], bot_name);
        }

        // 4. Batch create 2 bots into a collection
        let batch = call_tool(
            &state,
            "batch_create_bots",
            json!({
                "name_prefix": "Miner",
                "count": 2,
                "mc_version": "1.21.4",
                "loader": "vanilla",
                "quick_connect": "play.example.com:25565",
                "collection_name": "MiningSquad"
            }),
        )
        .await
        .unwrap();
        assert_eq!(batch["created_count"], 2);
        assert_eq!(batch["collection"]["name"], "MiningSquad");
        assert_eq!(batch["collection"]["member_count"], 2);
        assert_eq!(batch["bots"][0]["account_username"], "AlphaBot");
        assert_eq!(batch["bots"][1]["account_username"], "BetaBot");

        // 5. Update resolution on Miner-1 and clone it with & without content
        let updated = call_tool(
            &state,
            "update_profile",
            json!({ "profile": "Miner-1", "resolution": [1280, 720] }),
        )
        .await
        .unwrap();
        assert_eq!(updated["resolution"], json!([1280, 720]));

        std::fs::create_dir_all(state.paths.mods_dir(updated["id"].as_str().unwrap())).unwrap();
        std::fs::write(
            state
                .paths
                .mods_dir(updated["id"].as_str().unwrap())
                .join("demo.jar"),
            b"jar",
        )
        .unwrap();
        let cloned_full = call_tool(
            &state,
            "clone_profile",
            json!({ "source_profile": "Miner-1", "new_name": "Miner-FullClone" }),
        )
        .await
        .unwrap();
        assert!(
            state
                .paths
                .mods_dir(cloned_full["id"].as_str().unwrap())
                .join("demo.jar")
                .is_file()
        );
        let cloned_cfg = call_tool(
            &state,
            "clone_profile",
            json!({ "source_profile": "Miner-1", "new_name": "Miner-CfgClone", "copy_files": false }),
        )
        .await
        .unwrap();
        assert!(
            !state
                .paths
                .mods_dir(cloned_cfg["id"].as_str().unwrap())
                .join("demo.jar")
                .exists()
        );

        let mod_chk = call_tool(
            &state,
            "update_mods",
            json!({ "profile": "Miner-CfgClone", "check_only": true }),
        )
        .await
        .unwrap();
        assert_eq!(mod_chk["updates_available"], 0);

        // 6. List collections & running instances
        let cols = call_tool(&state, "list_bot_collections", json!({}))
            .await
            .unwrap();
        assert_eq!(cols["collections"].as_array().unwrap().len(), 1);
        assert_eq!(
            cols["collections"][0]["members"].as_array().unwrap().len(),
            2
        );

        let running = call_tool(&state, "list_running_instances", json!({}))
            .await
            .unwrap();
        assert!(running["instances"].is_array());

        // 7. Soho archive tools end-to-end via MCP
        let repos = call_tool(&state, "list_archive_repos", json!({}))
            .await
            .unwrap();
        assert_eq!(repos["repos"].as_array().unwrap().len(), 0);

        let soho_repo = dir.join("soho_repo");
        let world_src = dir.join("world_src");
        let restore_dst = dir.join("restored_world");
        std::fs::create_dir_all(world_src.join("region")).unwrap();
        std::fs::write(world_src.join("level.dat"), b"mcp-soho-level").unwrap();
        std::fs::write(world_src.join("region").join("r.0.0.mca"), vec![7u8; 2048]).unwrap();

        call_tool(&state, "soho_init_repo", json!({ "repo": soho_repo }))
            .await
            .unwrap();
        call_tool(
            &state,
            "soho_backup_world",
            json!({ "repo": soho_repo, "input": world_src, "id": "Day_01", "mode": "zstd" }),
        )
        .await
        .unwrap();
        let snaps = call_tool(&state, "soho_list_snapshots", json!({ "repo": soho_repo }))
            .await
            .unwrap();
        assert_eq!(snaps["snapshots"].as_array().unwrap().len(), 1);

        let verified = call_tool(&state, "soho_verify_repo", json!({ "repo": soho_repo }))
            .await
            .unwrap();
        assert_eq!(verified["generations_checked"], 1);

        call_tool(&state, "soho_index_repo", json!({ "repo": soho_repo }))
            .await
            .unwrap();

        call_tool(
            &state,
            "soho_restore_snapshot",
            json!({ "repo": soho_repo, "id": "Day_01", "output": restore_dst }),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(restore_dst.join("level.dat")).unwrap(),
            b"mcp-soho-level"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
