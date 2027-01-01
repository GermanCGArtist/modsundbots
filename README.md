# ModsUndBots

<img src="crates/mub-gui/assets/icon_1024.png" width="112" alt="ModsUndBots logo">

A fast, low-overhead Minecraft launcher written in Rust for orchestrating player and bot fleets side by side. Versions, libraries, assets, and mod downloads are shared across instances so dozens of bot profiles cost minimal disk space. Drive it from the desktop GUI (`modsundbots`), the `mub` CLI, or the built-in MCP server (`mub mcp`) for AI agents.

- [Features](#features)
- [Workspace Architecture](#workspace-architecture)
- [Install & Self-Update](#install--self-update)
- [Getting Started](#getting-started)
- [The GUI](#the-gui)
- [Bot Wall, Fleet Map & Telemetry (`mub-telemetry.json`)](#bot-wall-fleet-map--telemetry-mub-telemetryjson)
- [Flashback Replays & Soho World Archives](#flashback-replays--soho-world-archives)
- [CLI Reference](#cli-reference)
- [MCP Server](#mcp-server)
- [Data Folder & Settings](#data-folder--settings)
- [Java Selection & Zero-Dependency Builds](#java-selection--zero-dependency-builds)
- [CI & Releases](#ci--releases)

## Features

- **Player & bot fleets:** Separate Player and Bot profiles with per-profile or fleet-wide launches, staggered batch startup, bulk editing, and Clone-with-Content (copies `mods/`, `config/`, `resourcepacks/`, `shaderpacks/`, `datapacks/`, and `.mub-content.json`).
- **One-click Fleet Mod Auto-Updater:** Scan and update installed mods across selected profiles, bot collections, all bots, or the entire fleet in one click — resolving Modrinth, CurseForge, and enabled GitHub releases while downloading each updated file only once and automatically skipping currently running profiles.
- **Account management:** Microsoft (MSA) browser OAuth / device-code flows (with token refresh) alongside offline bot identities.
- **Automatic loaders & Java:** Auto-installs Vanilla, Fabric, Quilt, and NeoForge (plus manual Forge support) and automatically provisions matching Eclipse Temurin Java runtimes (`Java 8` -> `Java 25`).
- **Bot Wall & 2D Fleet Map:** Keep bot windows parked off-screen while watching live captures, per-bot diagnostics, **RESTART ISSUES** one-click recovery, objective/progress/coordinate pills, and an interactive pan/zoom 2D world map.
- **Auto-restart & re-attach:** Opt-in crash and `Invalid session` recovery (automatically stops, refreshes the Microsoft token, and relaunches). Running games are tracked in `running.json` so restarts of the GUI re-attach automatically.
- **Flashback Replays & Soho Archives:** Automatically discover, inspect, recover, deduplicate, splice, and export Flashback replay sessions, plus chunk-aware **Soho** and encrypted **Restic** world archiving with optional Google Drive (`rclone`) sync.
- **Full automation:** Drive every workflow via the `mub` CLI or the stdio JSON-RPC 2.0 MCP server (`mub mcp`) with live GUI config/store reload.

## Workspace Architecture

ModsUndBots is organized as 25 Rust crates in one workspace:

| Crate | Purpose |
|---|---|
| `crates/soho` | Chunk-aware Minecraft world deduplication engine (`zstd` / `chunk` / `whole` storage modes, snapshot index, restore, verify, repair). |
| `crates/claudius-*` | Top-down world map pipeline (7 crates: `core`, `world`, `assets`, `extract`, `render`, `store`, `view`) powering the local Claudius web maps. |
| `crates/manhattan-engine` | Headless Rust bot engine and fleet manager for Manhattan protocol/world work. |
| `crates/manhattan-viewer` | Separate `wgpu`/`winit` live bot viewer binary spawned alongside the GUI. |
| `crates/viewer-protocol` | Shared control protocol between the launcher and `manhattan-viewer`. |
| `crates/mub-webview` | Minimal `tao`/`wry` companion window for server panels (falls back to the system browser if absent). |
| `crates/mub-base` | What everything else builds on: errors, paths, files, HTTP, profiles & settings, and window helpers. A change here rebuilds nearly everything, so features don't belong in it. |
| `crates/mub-archive` | Soho/Restic/SFTP world archives. |
| `crates/mub-replay` | Flashback replay codec, scanner and splicer. |
| `crates/mub-core` | Core domain logic: accounts & MSA auth, Mojang/loader installers, Modrinth/CurseForge/GitHub catalog & fleet updater, instance launcher/restarts, Bot Wall telemetry and diagnostics bundles. |
| `crates/mub-cli` | The `mub` CLI binary and stdio JSON-RPC 2.0 MCP server (`mub mcp`). |
| `crates/mub-ui` | Theme, widgets and the context shared by the app and its tabs. |
| `crates/mub-ui-*` | The big tabs, one crate each: `archive`, `discover`, `instance`, `replays`, `servers`, `wall`. A change in one doesn't rebuild the others. |
| `crates/mub-gui` | The `modsundbots` `eframe`/`egui` desktop application: `app/` and the small tabs in `views/`. |

Only `mub-gui` and `mub-cli` carry the release number (`[workspace.package]` in `Cargo.toml`). The other crates keep a fixed version, so a new release doesn't rebuild them.

## Install & Self-Update

Download and extract the full archive for your platform from [GitHub Releases](https://github.com/GermanCGArtist/modsundbots/releases) (`windows-x86_64`, `macos-arm64`, `macos-x86_64`, `linux-x86_64`). It includes `modsundbots` (GUI), `mub` (CLI/MCP), `manhattan-viewer`, and `mub-webview`. On Windows, keep `manhattan-viewer.exe` next to `modsundbots.exe` so **Show instance** can open the viewer.

If the viewer is missing, open **Config → External packages** and select **Install** next to **Manhattan viewer**. It downloads the viewer for your installed launcher version. You can use **Show instance** as soon as the panel says **Installed**.

Later updates can be installed directly inside **Config → App updates** or via the CLI (`mub update`). You can also enable **Check for app updates on startup** under **Config**.

## Getting Started

1. **Accounts (`04 ACCOUNTS`):** Add a Microsoft account (`[+] MSA PLAYER` / `[+] MSA BOT`) or offline bot usernames. On your own server with Manhattan's Fleet mod, bots need no Minecraft account: run `/fleet bots add <count>` and `/fleet bots enable` there, copy `config/manhattan-fleet-bots-pairing.json` to this PC and import it under **FLEET BOTS**.
2. **Profiles (`01 INSTANCES`):** Click `[+] NEW PROFILE`, import a `.mrpack` / CurseForge `.zip` pack, or drop `.mrpack` / `.zip` / `.jar` files straight onto the window.
3. **Discover & update mods (`03 DISCOVER` / `01 INSTANCES`):** Search Modrinth, CurseForge, and GitHub releases; sync content to all bots or run one-click **UPDATE BOTS** / **UPDATE ALL MODS**.
4. **Launch & monitor (`02 COLLECTIONS` / `06 WALL`):** Group bots into staggered collections (`[▶▶] START ALL`) and watch live captures, status pills, and the 2D Fleet Map on **06 WALL**.

CLI quickstart:

```bash
mub account add-offline Bot01 --role bot
mub account import-fleet-bots manhattan-fleet-bots-pairing.json --server play.example.com
mub profile create bot01 --kind bot --mc-version 1.21.4 --fabric 0.16.10 --account Bot01 --server play.example.net
mub mods install fabric-api --profile bot01
mub launch bot01
```

## The GUI

The sidebar has 9 views (`Ctrl+K` opens the Command Palette across all views and profiles):

| View | Summary |
|---|---|
| `01 INSTANCES` | Profile list with type filters (`ALL` / `PLAYERS` / `BOTS`), search, cached mod & update badges, **UPDATE ALL MODS** / **UPDATE BOTS**, multi-select **BULK EDIT** (group, RAM, server, auto-restart, hide-window, MC/loader), and Clone-with-Content. Clicking a profile opens *Content*, *Worlds & Files*, *Logs* (with **DIAGNOSTICS** copy), and *Settings*. |
| `02 COLLECTIONS` | Named bot groups with configurable batch stagger delay, one-click **START ALL**, **STOP ALL**, **UPDATE MODS**, and live member controls. |
| `03 DISCOVER` | Unified Modrinth, CurseForge, and GitHub catalog browser with cached Markdown/HTML descriptions, dependency resolution, gallery lightbox, and single/multi-bot installation. |
| `04 ACCOUNTS` | Microsoft OAuth sign-in, token refresh, and quick offline identity management. |
| `05 CONSOLE` | Live streaming stdout/stderr viewer with level filters (`ALL` / `INFO` / `WARN` / `ERR`), search, **COPY**, and **DIAGNOSTICS** bundle export. |
| `06 WALL` | Live thumbnails of active instances, telemetry & objective overlays, **RESTART ISSUES**, **DIAG** copy, **HIDE ALL BOTS** / **SHOW ALL** / **UNHIDE LOST**, and a toggleable interactive **2D FLEET MAP**. |
| `07 REPLAYS` | Flashback session scanner, in-progress/crashed clip recovery, multi-thread chunk-deduplicated splicer queue, spatial timeline map, and target export. |
| `08 ARCHIVES` | World deduplication repositories powered by **Soho** (`zstd` / `chunk` / `whole`) or encrypted **Restic**, plus Google Drive (`rclone`) sync and snapshot rebuilds. |
| `09 CONFIG` | Built-in themes (**Synth Terminal**, **Gruvbox Pixel**, **Tokyo Night**, **Drafting Paper**), CurseForge API v1 key, GitHub PAT (raises rate limit to 5,000 req/hr for GitHub mods & releases), Java auto-detect & defaults, startup update check toggle, MCP config JSON generator, and self-updater. |

## Bot Wall, Fleet Map & Telemetry (`mub-telemetry.json`)

Bot profiles default to hidden game windows parked off-screen so swarms stay quiet while remaining alive and capturable for **06 WALL**. Clicking any tile (or **SHOW**) restores the window immediately; `mub windows unhide --all` brings back all hidden Minecraft windows if needed.

On **06 WALL**, each instance resolves live telemetry from three sources in priority order:

1. **`instances/<profile_id>/mub-telemetry.json`** (`TelemetrySource::JsonSidecar`, highest priority) — mods such as `manhattan`, `vitruvius`, `heavymatica`, or custom bots can write this JSON file atomically (write `.tmp` then rename).
2. **`*.inprogress.manhattan-clip.json`** (`TelemetrySource::ReplaySidecar`) — in-progress replay capture metadata.
3. **Minecraft log parsing** (`TelemetrySource::LogHeuristic`) — parses coordinates (`x=.. y=.. z=..` or `pos=(x, y, z)`), dimensions, progress percentages/ratios, and mod objective prefixes (`[Manhattan]`, `[Vitruvius]`, `[Heavymatica]`, `[Baritone]`, `Objective:`, `Task:`, `Goal:`).

Expected `mub-telemetry.json` v1 schema (`camelCase`):

```json
{
  "schemaVersion": 1,
  "updatedAtMs": 1765584000000,
  "dimension": "minecraft:overworld",
  "position": { "x": 124.5, "y": 64.0, "z": -88.25, "yaw": 90.0 },
  "objective": "Placing layer 12/40",
  "phase": "BUILDING",
  "progress": 0.30,
  "target": [128.0, 72.0, -96.0],
  "jobId": "job-42",
  "projectName": "MainTower"
}
```

Toggle **FLEET MAP** on **06 WALL** to inspect all bots sharing coordinates on a pan/zoom X/Z coordinate grid color-coded by Player / Bot / Issue, with yaw heading vectors and click-to-highlight tile sync.

## Flashback Replays & Soho World Archives

- **Replays (`07 REPLAYS` / `mub replay`):** Scans instance recordings, matches bot clips into multi-bot sessions, recovers crashed/orphaned temp recordings, splices clips across CPU threads with chunk deduplication, and sends outputs directly to any Player profile or custom/Modrinth Flashback target.
- **Archives (`08 ARCHIVES` / `mub archive`):** Supports **Soho** chunk-aware world deduplication (with instant snapshot restore, verify, repair, and `.idx` indexing) as well as **Restic** local/Google Drive (`rclone`) repositories.
- **Soho snapshots:** renders, loose files and non-world zips next to a world go into a second snapshot, `<label>__mub-extras`. An item counts as archived once all of its snapshots exist, so scanning a folder again picks up whatever an earlier run missed. **Verify** also checks that every snapshot can be restored, and lists all problems.

## Claudius Web Maps

A top-down web map of your worlds, served on `127.0.0.1` only.

- **While archiving:** every world is added to the repository's map right after it is backed up (Soho and Restic). An open web page picks up new days by itself. Untick *Add each archived world to the Claudius web map* in the repository settings to turn this off.
- **Older Soho backups:** `MAP` → **BUILD FULL MAP**. It shows the days done, the time left and the regions being read, and each finished day appears on the map. **PAUSE** frees the repository for backups; after **STOP**, or closing the app, **CONTINUE BUILD** picks up where it was. Old Restic snapshots are not backfilled.
- **Just looking:** **QUICK MAPS** on the same page maps a single world folder or `.zip` without archiving it, or use `mub archive map-add <world|zip> --open` (also `map-list`, `map-remove`; MCP `map_add_world`, `map_list_quick`).

Block colours come from an installed Minecraft client `.jar`. In a multi-zip item, only the main world is mapped automatically.

## Map Export

Top-down pictures of a region over all backup days, from the map above. Nothing needs the app or a server to be looked at afterwards.

- **One click:** **EXPORT** in the Archives header opens the Map page with a 4k video and a web view of the selection, or without one of the part of the map that kept changing.
- **A region:** on the `MAP` page press **SELECT AREA**, drag a rectangle, then **EXPORT...**. The rectangle is remembered per archive.
- **Video:** one frame per day; 4k is H.264 `.mp4`, 8k H.265 `.mp4`, 16k ProRes `.mov`. Needs `ffmpeg` (the dialog can download it on Windows and Linux).
- **Image sequence:** `day_0001.jpg` (quality 95) or `.png` in 4k, 8k or 16k. A stopped export continues where it was.
- **Web view:** a folder with `index.html` that opens from disk, with pan, zoom, day slider and play, at 16 pixels a block.
- **Sizes:** the long side is 3840, 7680 or 15360 pixels, in the shape of the region or 16:9. 16k shows 16 pixels a block up to about 960 x 540 blocks; larger regions are scaled down.
- **Days:** by default days on which the region did not change are left out, and so are old snapshots filed at a later day.

The dialog shows the expected size and the free space before it starts. The same from the command line:

```
mub archive map-export <map store folder> --out <folder> --area 1100,600,1419,779 --size 4k --video --web
```

## CLI Reference

Run `mub <command> --help` for complete flags and options. Profiles and accounts accept names or IDs.

| Command | Purpose |
|---|---|
| `mub account <list \| add-msa \| add-offline \| import-fleet-bots \| refresh \| remove>` | Manage Microsoft & offline accounts |
| `mub profile <list \| create \| clone [--no-content] \| update \| assign-account \| remove>` | Manage profiles (bulk options & clone with content) |
| `mub launch <profile>...` / `mub launch-all <bot\|player>` | Launch profiles or all bots/players |
| `mub stop <profile>...` / `mub stop --all` | Stop specific or all active instances |
| `mub logs <profile> [--tail N]` | Print trailing log lines from `latest.log` |
| `mub mods <search \| install \| list \| remove \| update>` | Search catalogs; update single, `--all-bots`, `--all`, or `--collection` (`--check-only`) |
| `mub pack <import \| export>` | Import `.mrpack` / CurseForge `.zip` or export `.mrpack` |
| `mub collection <list \| create \| add \| remove \| delete \| prepare \| start>` | Group bots and run staggered collection launches |
| `mub windows <list \| show \| hide \| unhide --all>` | Manage hidden/visible game windows |
| `mub replay <scan \| list \| recover \| splice \| send>` | Scan, recover, splice, and export Flashback sessions |
| `mub archive <init \| list \| snapshots \| backup \| restore \| index \| verify \| repair>` | Manage Soho world archive repositories |
| `mub archive map-export <store> --out <folder>` | Video, image sequence and offline web view of a map region |
| `mub java detect` | List detected local Java runtimes |
| `mub update [--check] [--token PAT]` | Check for or self-install a new ModsUndBots release |
| `mub mcp` | Start the JSON-RPC 2.0 MCP server over stdio |

## MCP Server

`mub mcp` exposes all major launcher, content, replay, and Soho archive capabilities to MCP clients (Claude, Cursor, Antigravity, etc.). **09 CONFIG → COPY MCP CONFIG JSON** copies a ready-to-paste snippet; edits saved via MCP sync live into an open GUI.

| Category | Tools |
|---|---|
| Overview & System | `get_status_summary`, `detect_java`, `list_mc_versions`, `list_loader_versions` |
| Accounts | `list_accounts`, `add_offline_account`, `remove_account`, `start_msa_device_login`, `complete_msa_device_login` |
| Profiles | `list_profiles`, `get_profile`, `create_profile`, `clone_profile`, `batch_create_bots`, `update_profile`, `assign_account`, `delete_profile`, `prepare_profile` |
| Mods & Packs | `search_mods`, `install_mod`, `update_mods`, `list_installed_mods`, `remove_installed_mod`, `import_modpack` |
| Collections | `list_bot_collections`, `create_bot_collection`, `update_bot_collection`, `delete_bot_collection`, `prepare_bot_collection`, `start_bot_collection` |
| Instances & Windows | `launch_profiles`, `stop_instance`, `set_window_hidden`, `unhide_all_windows`, `list_running_instances`, `get_instance_logs` |
| Replays | `list_replay_sessions`, `inspect_replay_session`, `recover_crashed_replays`, `splice_replay_session`, `send_replay_to_profile`, `cleanup_raw_replays` |
| Soho Archives | `list_archive_repos`, `soho_init_repo`, `soho_list_snapshots`, `soho_backup_world`, `soho_restore_snapshot`, `soho_verify_repo`, `soho_index_repo` |

## Data Folder & Settings

| Platform | Default Data Directory |
|---|---|
| Windows | `%LOCALAPPDATA%\ModsUndBots\ModsUndBots\data` |
| macOS | `~/Library/Application Support/dev.modsundbots.ModsUndBots` |
| Linux | `~/.local/share/modsundbots` |

Key files: `accounts.json`, `profiles.json`, `collections.json`, `settings.json`, `archives.json`, `running.json`, `shared/`, and `instances/<profile_id>/`. External updates to JSON stores and `settings.json` reload live in the running GUI.

Environment variables:

| Variable | Effect |
|---|---|
| `MUB_HOME` | Override the root data directory (portable or isolated setups) |
| `MUB_START_VIEW` | Initial GUI view (`wall`, `console`, `replays`, default `instances`) |
| `MUB_CURSEFORGE_API_KEY` | CurseForge API v1 key (overrides `settings.json`) |
| `MUB_GITHUB_TOKEN` / `GITHUB_TOKEN` | GitHub PAT for self-updates and GitHub mod/release API requests |

## Java Selection & Zero-Dependency Builds

- Release binaries statically link the MSVC CRT on Windows (`+crt-static`) and use pure-Rust TLS (`rustls`) everywhere — no external OpenSSL or Visual C++ Redistributable required.
- Required Java versions scale automatically (`Java 8` -> `Java 16/17` -> `Java 21` -> `Java 25`). Missing local runtimes are downloaded automatically from Adoptium/Temurin into `<data>/shared/runtimes/`.

## CI & Releases

Requirements: stable Rust toolchain (edition 2024). On Linux, install GUI/OpenGL dev packages (`pkg-config libxkbcommon-dev libwayland-dev libxrandr-dev libxi-dev libxcursor-dev libgl1-mesa-dev libfontconfig1-dev libssl-dev`).

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --release --locked --workspace
```

- **CI (`.github/workflows/ci.yml`):** Runs format check, strict Clippy (`-D warnings`), and locked workspace tests across Windows, Ubuntu, and macOS on pushes and PRs to `main`.
- **Releases (`.github/workflows/release.yml`):** Pushing a `v*` tag builds and attaches `modsundbots-windows-x86_64.zip`, `modsundbots-macos-arm64.tar.gz`, `modsundbots-macos-x86_64.tar.gz`, `modsundbots-linux-x86_64.tar.gz`, `modsundbots.exe`, and `mub.exe` to a GitHub Release.
