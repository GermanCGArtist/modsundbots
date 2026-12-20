use serde_json::{Value, json};

pub fn tool_definitions() -> Vec<Value> {
    let mut defs = Vec::new();
    defs.extend(overview_tools());
    defs.extend(account_tools());
    defs.extend(profile_tools());
    defs.extend(mods_tools());
    defs.extend(collection_tools());
    defs.extend(instance_tools());
    defs.extend(replay_tools());
    defs.extend(archive_tools());
    defs.extend(server_tools());
    defs
}

fn overview_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "get_status_summary",
            "description": "Get ModsUndBots data root path, settings, account/profile/collection counts, and currently tracked running instances.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "detect_java",
            "description": "Detect installed Java runtimes on the system.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "list_mc_versions",
            "description": "List available Minecraft versions from Mojang.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "snapshots": { "type": "boolean", "description": "Include snapshot versions (default false)" },
                    "limit": { "type": "integer", "description": "Max versions to return (default 20)" }
                }
            }
        }),
        json!({
            "name": "list_loader_versions",
            "description": "List available mod loader versions (fabric, quilt, neoforge) for a Minecraft version.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mc_version": { "type": "string", "description": "Minecraft version, e.g. 1.21.4" },
                    "loader": { "type": "string", "enum": ["fabric", "quilt", "neoforge"], "description": "Mod loader" },
                    "limit": { "type": "integer", "description": "Max versions to return (default 15)" }
                },
                "required": ["mc_version", "loader"]
            }
        }),
    ]
}

fn account_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_accounts",
            "description": "List all configured Minecraft accounts (ID, username, UUID, role, type, token validity).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "role": { "type": "string", "enum": ["player", "bot"], "description": "Optional filter by role" }
                }
            }
        }),
        json!({
            "name": "add_offline_account",
            "description": "Create an offline/cracked Minecraft account (useful for offline-mode servers and local bot testing).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "username": { "type": "string", "description": "Minecraft username" },
                    "role": { "type": "string", "enum": ["player", "bot"], "description": "Account role (default bot)" }
                },
                "required": ["username"]
            }
        }),
        json!({
            "name": "remove_account",
            "description": "Remove an account by ID or username.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account": { "type": "string", "description": "Account ID or username" }
                },
                "required": ["account"]
            }
        }),
        json!({
            "name": "start_msa_device_login",
            "description": "Start a Microsoft OAuth2 Device Code login flow. Returns verification_uri, user_code, and device_code.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "complete_msa_device_login",
            "description": "Poll and complete a Microsoft OAuth2 Device Code login started with start_msa_device_login, and save the account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_code": { "type": "string", "description": "device_code returned by start_msa_device_login" },
                    "interval": { "type": "integer", "description": "Polling interval in seconds (default 5)" },
                    "expires_in": { "type": "integer", "description": "Expiry in seconds (default 900)" },
                    "role": { "type": "string", "enum": ["player", "bot"], "description": "Account role (default bot)" }
                },
                "required": ["device_code"]
            }
        }),
    ]
}

fn profile_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_profiles",
            "description": "List all Minecraft instance profiles with assigned account, MC version, mod loader, group, and installed mod count.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["player", "bot"], "description": "Optional filter by profile kind" },
                    "group": { "type": "string", "description": "Optional filter by group name" }
                }
            }
        }),
        json!({
            "name": "get_profile",
            "description": "Get detailed info about a single profile by ID or name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" }
                },
                "required": ["profile"]
            }
        }),
        json!({
            "name": "create_profile",
            "description": "Create a new player or bot instance profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Profile name" },
                    "kind": { "type": "string", "enum": ["player", "bot"], "description": "Profile kind (default bot)" },
                    "mc_version": { "type": "string", "description": "Minecraft version, e.g. 1.21.4" },
                    "loader": { "type": "string", "enum": ["vanilla", "fabric", "neoforge", "quilt", "forge"], "description": "Mod loader (default vanilla)" },
                    "loader_version": { "type": "string", "description": "Optional loader version (auto-picks latest if omitted)" },
                    "account": { "type": "string", "description": "Optional account ID or username to assign" },
                    "group": { "type": "string", "description": "Optional group label" },
                    "quick_connect": { "type": "string", "description": "Optional server host:port to auto-join on launch" },
                    "memory_min_mb": { "type": "integer", "description": "Optional minimum JVM heap MB" },
                    "memory_max_mb": { "type": "integer", "description": "Optional maximum JVM heap MB" },
                    "auto_restart": { "type": "boolean", "description": "Automatically restart with a fresh auth token on Invalid session errors or crashes (default false)" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Optional tags" }
                },
                "required": ["name", "mc_version"]
            }
        }),
        json!({
            "name": "clone_profile",
            "description": "Clone an existing profile (and optionally its mods/config files) to a new profile, optionally assigning a different account.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source_profile": { "type": "string", "description": "Source profile ID or name" },
                    "new_name": { "type": "string", "description": "Name for the cloned profile" },
                    "account": { "type": "string", "description": "Optional account ID or username to assign to the clone" },
                    "copy_files": { "type": "boolean", "description": "Copy mods and config directory from source profile (default true)" },
                    "group": { "type": "string", "description": "Optional override group" }
                },
                "required": ["source_profile", "new_name"]
            }
        }),
        json!({
            "name": "batch_create_bots",
            "description": "Create multiple bot instances at once, optionally assigning accounts, adding to a collection, and preparing game files.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name_prefix": { "type": "string", "description": "Prefix for bot profile names, e.g. 'FarmBot' -> FarmBot-1, FarmBot-2..." },
                    "count": { "type": "integer", "description": "Number of bot instances to create" },
                    "template_profile": { "type": "string", "description": "Optional existing profile ID or name to clone config/mods from" },
                    "mc_version": { "type": "string", "description": "Minecraft version (required if template_profile is not set)" },
                    "loader": { "type": "string", "enum": ["vanilla", "fabric", "neoforge", "quilt"], "description": "Mod loader (default vanilla if no template)" },
                    "loader_version": { "type": "string", "description": "Optional loader version (auto-picks latest if omitted)" },
                    "accounts": { "type": "array", "items": { "type": "string" }, "description": "Optional list of account IDs or usernames to assign 1-to-1" },
                    "auto_assign_bot_accounts": { "type": "boolean", "description": "If true and accounts is omitted, assign unassigned 'bot' accounts automatically (default true)" },
                    "quick_connect": { "type": "string", "description": "Optional server host:port to auto-join" },
                    "memory_max_mb": { "type": "integer", "description": "Optional max heap MB per bot" },
                    "collection_name": { "type": "string", "description": "Optional Bot Collection name to create/append these bots into" },
                    "prepare": { "type": "boolean", "description": "If true, download & prepare MC/loader files after creating (default false)" }
                },
                "required": ["name_prefix"]
            }
        }),
        json!({
            "name": "update_profile",
            "description": "Update an existing profile's settings (name, account, group, quick_connect, memory, jvm_args, tags, resolution, hide_window, auto_restart).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" },
                    "name": { "type": "string" },
                    "account": { "type": "string", "description": "Account ID or username (pass empty string to unassign)" },
                    "group": { "type": "string" },
                    "quick_connect": { "type": "string" },
                    "memory_min_mb": { "type": "integer" },
                    "memory_max_mb": { "type": "integer" },
                    "java_path": { "type": "string" },
                    "jvm_args": { "type": "array", "items": { "type": "string" } },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "resolution": { "description": "Window size as [width, height], {width, height}, 'WxH', or null to clear" },
                    "hide_window": { "type": ["boolean", "null"], "description": "Hide the game window on launch (null = default: bots hidden, players shown)" },
                    "auto_restart": { "type": "boolean", "description": "Automatically restart with a fresh auth token on Invalid session errors or crashes" }
                },
                "required": ["profile"]
            }
        }),
        json!({
            "name": "assign_account",
            "description": "Assign an account (by ID or username) to a profile (by ID or name).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" },
                    "account": { "type": "string", "description": "Account ID or username" }
                },
                "required": ["profile", "account"]
            }
        }),
        json!({
            "name": "delete_profile",
            "description": "Delete a profile (and optionally its instance directory on disk).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" },
                    "delete_files": { "type": "boolean", "description": "Also delete the instance folder on disk (default false)" }
                },
                "required": ["profile"]
            }
        }),
        json!({
            "name": "prepare_profile",
            "description": "Download and prepare a profile's Minecraft version, libraries, assets, natives, and mod loader without launching it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" }
                },
                "required": ["profile"]
            }
        }),
    ]
}

fn mods_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "search_mods",
            "description": "Search Modrinth, CurseForge, and/or GitHub releases for mods, modpacks, resourcepacks, shaders, or datapacks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "mc_version": { "type": "string" },
                    "loader": { "type": "string", "enum": ["fabric", "neoforge", "quilt", "forge"] },
                    "kind": { "type": "string", "enum": ["mod", "modpack", "resourcepack", "shader", "datapack"], "description": "Default mod" },
                    "source": { "type": "string", "enum": ["all", "modrinth", "curseforge", "github"], "description": "Default all" },
                    "limit": { "type": "integer", "description": "Default 10" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "install_mod",
            "description": "Install a mod/content (by Modrinth slug/ID, CurseForge ID, or GitHub owner/repo) with dependencies into a profile, all bot profiles, or a bot collection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Modrinth slug/ID, CurseForge project ID, or GitHub owner/repo" },
                    "profile": { "type": "string", "description": "Target profile ID or name" },
                    "collection": { "type": "string", "description": "Target Bot Collection ID or name (installs into all members)" },
                    "all_bots": { "type": "boolean", "description": "Install into all bot profiles" },
                    "kind": { "type": "string", "enum": ["mod", "resourcepack", "shader", "datapack"], "description": "Default mod" },
                    "source": { "type": "string", "enum": ["all", "modrinth", "curseforge", "github"], "description": "Default all" }
                },
                "required": ["project"]
            }
        }),
        json!({
            "name": "update_mods",
            "description": "Check and auto-update installed mods/content across a profile, a bot collection, all bots, or all profiles (skips running instances).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Target profile ID or name" },
                    "collection": { "type": "string", "description": "Target Bot Collection ID or name" },
                    "all_bots": { "type": "boolean", "description": "Update all bot profiles" },
                    "all": { "type": "boolean", "description": "Update all profiles" },
                    "kind": { "type": "string", "enum": ["mod", "resourcepack", "shader", "datapack"], "description": "Optional specific content kind (default: mods)" },
                    "check_only": { "type": "boolean", "description": "Only list available updates without applying them (default false)" }
                }
            }
        }),
        json!({
            "name": "list_installed_mods",
            "description": "List installed mods/content in a profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" },
                    "kind": { "type": "string", "enum": ["mod", "resourcepack", "shader", "datapack"], "description": "Default mod" }
                },
                "required": ["profile"]
            }
        }),
        json!({
            "name": "remove_installed_mod",
            "description": "Remove an installed mod/content file from a profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" },
                    "filename": { "type": "string", "description": "Filename (from list_installed_mods)" },
                    "kind": { "type": "string", "enum": ["mod", "resourcepack", "shader", "datapack"], "description": "Default mod" }
                },
                "required": ["profile", "filename"]
            }
        }),
        json!({
            "name": "import_modpack",
            "description": "Import a local .mrpack or CurseForge .zip modpack file into a new profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file_path": { "type": "string", "description": "Path to .mrpack or CurseForge .zip file" },
                    "name": { "type": "string", "description": "Optional profile name override" },
                    "kind": { "type": "string", "enum": ["player", "bot"], "description": "Default bot" }
                },
                "required": ["file_path"]
            }
        }),
    ]
}

fn collection_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_bot_collections",
            "description": "List all Bot Collections with their member profiles, assigned accounts, and running status.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "create_bot_collection",
            "description": "Create a new Bot Collection grouping multiple bot profiles for one-click 'Start All'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Collection name" },
                    "description": { "type": "string", "description": "Optional description" },
                    "profiles": { "type": "array", "items": { "type": "string" }, "description": "Profile IDs or names to include" },
                    "stagger_ms": { "type": "integer", "description": "Optional stagger delay in ms between launching bots" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "update_bot_collection",
            "description": "Update a Bot Collection (rename, description, stagger_ms, or add/remove/set profiles).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "collection": { "type": "string", "description": "Collection ID or name" },
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "stagger_ms": { "type": "integer" },
                    "set_profiles": { "type": "array", "items": { "type": "string" }, "description": "Replace member list with these profile IDs/names" },
                    "add_profiles": { "type": "array", "items": { "type": "string" }, "description": "Add these profile IDs/names" },
                    "remove_profiles": { "type": "array", "items": { "type": "string" }, "description": "Remove these profile IDs/names" }
                },
                "required": ["collection"]
            }
        }),
        json!({
            "name": "delete_bot_collection",
            "description": "Delete a Bot Collection (does not delete the underlying profiles).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "collection": { "type": "string", "description": "Collection ID or name" }
                },
                "required": ["collection"]
            }
        }),
        json!({
            "name": "prepare_bot_collection",
            "description": "Download and prepare Minecraft/loader files for all profiles in a Bot Collection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "collection": { "type": "string", "description": "Collection ID or name" }
                },
                "required": ["collection"]
            }
        }),
        json!({
            "name": "start_bot_collection",
            "description": "Start all idle bot instances in a Bot Collection (staggered).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "collection": { "type": "string", "description": "Collection ID or name" }
                },
                "required": ["collection"]
            }
        }),
    ]
}

fn instance_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "launch_profiles",
            "description": "Launch one or more profiles by ID or name (staggered).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profiles": { "type": "array", "items": { "type": "string" }, "description": "Profile IDs or names" }
                },
                "required": ["profiles"]
            }
        }),
        json!({
            "name": "stop_instance",
            "description": "Stop a running profile instance by ID or name (or 'all' to stop all running instances).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID, name, or 'all'" }
                },
                "required": ["profile"]
            }
        }),
        json!({
            "name": "set_window_hidden",
            "description": "Hide or show the game window of a running instance (started by any mub process). Showing brings it to the front.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" },
                    "hidden": { "type": "boolean" }
                },
                "required": ["profile", "hidden"]
            }
        }),
        json!({
            "name": "unhide_all_windows",
            "description": "Unhide every hidden Java game window on this machine (recovery safety net).",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "list_running_instances",
            "description": "List all active instances (including adopted GUI/CLI runs) with state, PID, elapsed seconds, and live bot telemetry.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "get_instance_logs",
            "description": "Get recent log lines from a running or recent instance.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "description": "Profile ID or name" },
                    "tail": { "type": "integer", "description": "Number of trailing log lines (default 80)" }
                },
                "required": ["profile"]
            }
        }),
    ]
}

fn replay_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_replay_sessions",
            "description": "Scan the workspace and all instance folders for Flashback replay sessions, orphaned crashed temp recordings, and spliced replays.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "inspect_replay_session",
            "description": "Get full details (clips, timeline gaps, bots, in-progress markers, spliced outputs) for a Flashback replay session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Replay session ID" }
                },
                "required": ["session_id"]
            }
        }),
        json!({
            "name": "recover_crashed_replays",
            "description": "Recover orphaned crashed Flashback temp recordings into valid raw replay clips.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Optional session ID filter" }
                }
            }
        }),
        json!({
            "name": "splice_replay_session",
            "description": "Splice a Flashback replay session's raw clips into one deduplicated .zip replay with optional handoff markers and target export.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Replay session ID" },
                    "output_name": { "type": "string", "description": "Display name inside metadata.json" },
                    "output_path": { "type": "string", "description": "Optional explicit output .zip path" },
                    "deduplicate_chunks": { "type": "boolean", "description": "Deduplicate chunk cache packets via SHA-1 (default true)" },
                    "insert_handoff_markers": { "type": "boolean", "description": "Insert color-coded handoff/rotation/recovery markers (default true)" },
                    "drop_clip_ids": { "type": "array", "items": { "type": "string" }, "description": "Clip IDs to omit from splicing" },
                    "threads": { "type": "integer", "description": "Worker threads for the splice (default 0 = one per CPU core)" },
                    "send_to": { "type": "string", "description": "Optional MUB profile ID/name, Modrinth target, or directory path" }
                },
                "required": ["session_id"]
            }
        }),
        json!({
            "name": "send_replay_to_profile",
            "description": "Copy or hard-link a spliced Flashback replay .zip into a MUB profile, Modrinth profile, or custom directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "spliced": { "type": "string", "description": "Spliced replay ID, session_id, name, or file path" },
                    "target": { "type": "string", "description": "Target MUB profile ID/name, external target ID/name, or directory path" }
                },
                "required": ["spliced", "target"]
            }
        }),
        json!({
            "name": "cleanup_raw_replays",
            "description": "Archive or delete raw replay clips for a finished (non-live) session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Replay session ID" },
                    "mode": { "type": "string", "enum": ["archive", "delete"], "description": "Cleanup mode (default archive)" }
                },
                "required": ["session_id"]
            }
        }),
    ]
}

fn archive_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_archive_repos",
            "description": "List configured world archive repositories (Soho and Restic) from archives.json.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "soho_init_repo",
            "description": "Initialize a new empty local Soho v1 world archive repository.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Directory path for the new Soho repository" }
                },
                "required": ["repo"]
            }
        }),
        json!({
            "name": "soho_list_snapshots",
            "description": "List snapshots, generation count, and total size in a local Soho repository.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Path to the Soho repository" }
                },
                "required": ["repo"]
            }
        }),
        json!({
            "name": "soho_backup_world",
            "description": "Back up a local Minecraft world folder or .zip file into a Soho repository.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Path to the Soho repository" },
                    "input": { "type": "string", "description": "Path to the source world folder or .zip" },
                    "id": { "type": "string", "description": "Snapshot ID (e.g. Day_01)" },
                    "mode": { "type": "string", "enum": ["zstd", "chunk", "whole"], "description": "Soho storage mode (default zstd)" }
                },
                "required": ["repo", "input", "id"]
            }
        }),
        json!({
            "name": "soho_restore_snapshot",
            "description": "Restore a snapshot from a Soho repository into a folder or .zip output.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Path to the Soho repository" },
                    "id": { "type": "string", "description": "Snapshot ID to restore" },
                    "output": { "type": "string", "description": "Destination folder or .zip file path" }
                },
                "required": ["repo", "id", "output"]
            }
        }),
        json!({
            "name": "soho_verify_repo",
            "description": "Verify (and optionally repair single-pack/manifest corruption in) a Soho repository.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Path to the Soho repository" },
                    "repair": { "type": "boolean", "description": "Repair single-pack or manifest corruption (default false)" }
                },
                "required": ["repo"]
            }
        }),
        json!({
            "name": "soho_index_repo",
            "description": "Build or refresh the fast lookup tables and memory-mapped restore index for a Soho repository.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Path to the Soho repository" }
                },
                "required": ["repo"]
            }
        }),
        json!({
            "name": "soho_map_ingest",
            "description": "Incrementally ingest snapshots from a Soho repository into a Claudius block store for map viewing and day-to-day comparisons.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Path to the Soho repository (or configured archive repo ID/name)" },
                    "store": { "type": "string", "description": "Optional Claudius block store directory path (defaults to configured store or <repo>.claudius)" },
                    "days": { "type": "string", "description": "Optional day filter such as '1,50,100-105'" }
                },
                "required": ["repo"]
            }
        }),
        json!({
            "name": "soho_map_status",
            "description": "Inspect a Claudius block store for a Soho archive (indexed days, snapshot names, database and cache sizes).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "store": { "type": "string", "description": "Path to the Claudius block store directory" },
                    "repo": { "type": "string", "description": "Optional Soho repository path or configured archive repo ID/name (used if store is omitted)" }
                }
            }
        }),
        json!({
            "name": "map_add_world",
            "description": "Make a Claudius web map of one world folder or world .zip in the Quick maps library. The source is only read.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "Path to the world folder or .zip" },
                    "name": { "type": "string", "description": "Optional map name (defaults to the folder or file name)" }
                },
                "required": ["source"]
            }
        }),
        json!({
            "name": "map_list_quick",
            "description": "List the maps in the Claudius Quick maps library.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
    ]
}

fn server_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_server_providers",
            "description": "List saved Minecraft server providers (Pterodactyl hosts and bookmarks) with API keys redacted.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "add_server_provider",
            "description": "Add a Pterodactyl Client API provider (e.g. WiseHosting) or browser bookmark.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "panel_url": { "type": "string" },
                    "kind": { "type": "string", "enum": ["pterodactyl", "bookmark"] },
                    "api_key": { "type": "string" },
                    "remember_api_key": { "type": "boolean" },
                    "notes": { "type": "string" }
                },
                "required": ["name", "panel_url"]
            }
        }),
        json!({
            "name": "remove_server_provider",
            "description": "Remove a saved server provider by name or ID.",
            "inputSchema": {
                "type": "object",
                "properties": { "provider": { "type": "string" } },
                "required": ["provider"]
            }
        }),
        json!({
            "name": "list_remote_servers",
            "description": "List Minecraft servers accessible via a Pterodactyl provider API.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider"]
            }
        }),
        json!({
            "name": "get_remote_server_status",
            "description": "Get live state, CPU, RAM, disk, network, and uptime for a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server"]
            }
        }),
        json!({
            "name": "send_remote_server_power",
            "description": "Send a power signal (start, stop, restart, kill) to a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "signal": { "type": "string", "enum": ["start", "stop", "restart", "kill"] },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server", "signal"]
            }
        }),
        json!({
            "name": "send_remote_server_command",
            "description": "Send a console command to a running remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "command": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server", "command"]
            }
        }),
        json!({
            "name": "list_remote_files",
            "description": "List files and directories on a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "directory": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server"]
            }
        }),
        json!({
            "name": "read_remote_file",
            "description": "Read a text file from a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "file": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server", "file"]
            }
        }),
        json!({
            "name": "write_remote_file",
            "description": "Write text contents to a file on a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "file": { "type": "string" },
                    "content": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server", "file", "content"]
            }
        }),
        json!({
            "name": "delete_remote_file",
            "description": "Delete one or more files/folders on a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "root": { "type": "string" },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server", "files"]
            }
        }),
        json!({
            "name": "list_remote_backups",
            "description": "List backups on a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server"]
            }
        }),
        json!({
            "name": "create_remote_backup",
            "description": "Create a new backup on a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "name": { "type": "string" },
                    "is_locked": { "type": "boolean" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server"]
            }
        }),
        json!({
            "name": "restore_remote_backup",
            "description": "Restore a backup on a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "backup_uuid": { "type": "string" },
                    "truncate": { "type": "boolean" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server", "backup_uuid"]
            }
        }),
        json!({
            "name": "delete_remote_backup",
            "description": "Delete a backup from a remote server.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string" },
                    "server": { "type": "string" },
                    "backup_uuid": { "type": "string" },
                    "api_key": { "type": "string" }
                },
                "required": ["provider", "server", "backup_uuid"]
            }
        }),
    ]
}
