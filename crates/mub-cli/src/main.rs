mod mcp;

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use mub_core::{
    Account, AccountRole, AccountStore, AppPaths, BotCollection, BotCollectionStore,
    CatalogClient, CatalogSort, CatalogVersion, ContentKind, ContentSource, CurseForgeClient,
    InstanceManager, LauncherSettings, ModLoader, MsaAuthClient, MubError, Profile, ProfileKind,
    ProfileStore, SourceFilter, SpliceOptions, archive_raw_session, delete_raw_session,
    detect_java_installations, ensure_java_for_mc, export_mrpack, import_curseforge_pack, import_mrpack,
    install_modpack_from_catalog, list_installed_content, prepare_profile_version,
    record_replay_export, recover_orphaned_recording, remove_installed_content,
    resolve_replay_target_dir, resolve_spliced_replay_path,
    scan_replay_workspace, send_replay_to_target, splice_session,
};

#[derive(Parser)]
#[command(name = "mub", about = "ModsUndBots CLI — multi-instance & bot launcher")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage Minecraft accounts
    Account {
        #[command(subcommand)]
        action: AccountAction,
    },
    /// Manage instance profiles
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Launch one or more profiles and wait until they exit
    Launch {
        /// Profile names or IDs to launch
        #[arg(required = true)]
        profiles: Vec<String>,
    },
    /// Launch all profiles matching a kind (player or bot)
    LaunchAll {
        #[arg(value_enum)]
        kind: CliKind,
    },
    /// Search, install, update, and manage mods & content from Modrinth / CurseForge
    Mods {
        #[command(subcommand)]
        action: ModsAction,
    },
    /// Import or export modpacks (.mrpack and CurseForge .zip)
    Pack {
        #[command(subcommand)]
        action: PackAction,
    },
    /// Detect and inspect Java installations
    Java {
        #[command(subcommand)]
        action: JavaAction,
    },
    /// Manage bot collections (grouped instances with Start All)
    Collection {
        #[command(subcommand)]
        action: CollectionAction,
    },
    /// Hide, show or list the game windows of running instances (see the WALL tab in the GUI)
    Windows {
        #[command(subcommand)]
        action: WindowsAction,
    },
    /// Scan, recover, splice, send, and clean up Flashback replay sessions
    Replay {
        #[command(subcommand)]
        action: ReplayAction,
    },
    /// Manage Soho world archive repositories (init, backup, restore, index, verify, repair)
    Archive {
        #[command(subcommand)]
        action: ArchiveAction,
    },
    /// Run an MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio
    Mcp,
    /// Check for and install ModsUndBots updates from GitHub Releases
    Update {
        /// Only check if an update is available without installing
        #[arg(long)]
        check: bool,
        /// Optional GitHub PAT (overrides settings / MUB_GITHUB_TOKEN for private repo)
        #[arg(long)]
        token: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CliSohoMode {
    Zstd,
    Chunk,
    Whole,
}

impl From<CliSohoMode> for mub_core::SohoBackupMode {
    fn from(m: CliSohoMode) -> Self {
        match m {
            CliSohoMode::Zstd => Self::Zstd,
            CliSohoMode::Chunk => Self::Chunk,
            CliSohoMode::Whole => Self::Whole,
        }
    }
}

#[derive(Subcommand)]
enum ArchiveAction {
    /// Initialize a new empty Soho repository
    Init { repo: PathBuf },
    /// Back up a world folder or .zip into a Soho repository
    Backup {
        repo: PathBuf,
        input: PathBuf,
        id: String,
        #[arg(long, value_enum, default_value_t = CliSohoMode::Zstd)]
        mode: CliSohoMode,
    },
    /// List snapshots in a Soho repository
    List { repo: PathBuf },
    /// Show repository snapshot count, generations, and total disk usage
    Stats { repo: PathBuf },
    /// Restore a snapshot to a new folder or .zip file
    Restore {
        repo: PathBuf,
        id: String,
        output: PathBuf,
    },
    /// Build per-generation lookup tables and the memory-mapped restore index
    Index { repo: PathBuf },
    /// Verify all manifests and packs in a Soho repository
    Verify { repo: PathBuf },
    /// Verify and repair single-pack or single-manifest corruption
    Repair { repo: PathBuf },
}

#[derive(Subcommand)]
enum WindowsAction {
    /// List running instances and whether their window is hidden
    List,
    /// Hide the window of a running instance (name or ID)
    Hide { profile: String },
    /// Show a running instance's window and bring it to the front
    Show { profile: String },
    /// Show every hidden Java game window on this PC (safety net if the GUI crashed)
    Unhide {
        /// Required: show all of them
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum ReplayAction {
    /// List discovered Flashback replay sessions and orphaned crashed recordings
    List,
    /// Inspect clips, gaps, bots, and spliced outputs for a session
    Inspect { session: String },
    /// Recover orphaned crashed Flashback temp recordings into raw clips
    Recover,
    /// Splice raw clips into a single deduplicated Flashback replay .zip per session.
    /// Several sessions (or --all-ready) are queued and spliced one after another,
    /// each one multithreaded.
    Splice {
        /// One or more session IDs, spliced in the order given
        #[arg(required_unless_present = "all_ready")]
        sessions: Vec<String>,
        /// Queue every session that is ready (not live) and not yet spliced
        #[arg(long)]
        all_ready: bool,
        /// Worker threads per splice (default: one per CPU core)
        #[arg(long, default_value_t = 0)]
        threads: usize,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        send_to: Option<String>,
        #[arg(long)]
        no_markers: bool,
        #[arg(long)]
        no_dedup: bool,
        #[arg(long, value_delimiter = ',')]
        drop_clips: Vec<String>,
    },
    /// Send a spliced replay .zip to a MUB profile, Modrinth profile, or folder path
    Send {
        spliced: String,
        #[arg(long)]
        to: String,
    },
    /// Archive or delete raw clips for a session
    Cleanup {
        session: String,
        #[arg(long, group = "cleanup_mode", required = true)]
        archive: bool,
        #[arg(long, group = "cleanup_mode", required = true)]
        delete: bool,
    },
}

#[derive(Subcommand)]
enum ModsAction {
    /// Search Modrinth and/or CurseForge for content
    Search {
        query: String,
        #[arg(long)]
        mc_version: Option<String>,
        #[arg(long)]
        fabric: bool,
        #[arg(long, value_enum, default_value_t = CliSource::All)]
        source: CliSource,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
        #[arg(long, default_value_t = 10)]
        limit: u32,
    },
    /// Install content (by slug or project ID) with dependencies into a profile (or all bot profiles)
    Install {
        project: String,
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        all_bots: bool,
        #[arg(long, value_enum, default_value_t = CliSource::All)]
        source: CliSource,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
    },
    /// Check for and apply content updates in a profile
    Update {
        profile: String,
        #[arg(long, value_enum)]
        kind: Option<CliContentKind>,
    },
    /// List installed content in a profile
    List {
        profile: String,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
    },
    /// Remove installed content from a profile
    Remove {
        profile: String,
        filename: String,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
    },
}

#[derive(Subcommand)]
enum PackAction {
    /// Import a .mrpack or CurseForge .zip modpack into a new profile
    Import {
        file: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_enum, default_value_t = CliKind::Player)]
        kind: CliKind,
    },
    /// Export a profile and its tracked content/overrides to a .mrpack archive
    Export {
        profile: String,
        output: PathBuf,
        #[arg(long, default_value = "1.0.0")]
        version: String,
        #[arg(long)]
        summary: Option<String>,
    },
}

#[derive(Subcommand)]
enum CollectionAction {
    /// List all bot collections
    List,
    /// Create a new bot collection
    Create {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        stagger_ms: Option<u64>,
        /// Profile IDs or names to add initially
        #[arg(long)]
        profiles: Vec<String>,
    },
    /// Add profiles to a bot collection
    Add {
        collection: String,
        #[arg(required = true)]
        profiles: Vec<String>,
    },
    /// Remove profiles from a bot collection
    Remove {
        collection: String,
        #[arg(required = true)]
        profiles: Vec<String>,
    },
    /// Delete a bot collection
    Delete {
        collection: String,
    },
    /// Prepare (download MC/loader/assets) for all profiles in a bot collection
    Prepare {
        collection: String,
    },
    /// Start all profiles in a bot collection and wait until they exit
    Start {
        collection: String,
    },
}

#[derive(Subcommand)]
enum JavaAction {
    /// Detect Java installations on this system
    Detect,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliSource {
    All,
    Modrinth,
    Curseforge,
    Github,
}

impl From<CliSource> for SourceFilter {
    fn from(s: CliSource) -> Self {
        match s {
            CliSource::All => SourceFilter::All,
            CliSource::Modrinth => SourceFilter::Modrinth,
            CliSource::Curseforge => SourceFilter::CurseForge,
            CliSource::Github => SourceFilter::GitHub,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliContentKind {
    Mod,
    Modpack,
    Resourcepack,
    Shader,
    Datapack,
}

impl From<CliContentKind> for ContentKind {
    fn from(k: CliContentKind) -> Self {
        match k {
            CliContentKind::Mod => ContentKind::Mod,
            CliContentKind::Modpack => ContentKind::Modpack,
            CliContentKind::Resourcepack => ContentKind::ResourcePack,
            CliContentKind::Shader => ContentKind::Shader,
            CliContentKind::Datapack => ContentKind::DataPack,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliRole {
    Player,
    Bot,
}

impl From<CliRole> for AccountRole {
    fn from(r: CliRole) -> Self {
        match r {
            CliRole::Player => AccountRole::Player,
            CliRole::Bot => AccountRole::Bot,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CliKind {
    Player,
    Bot,
}

impl From<CliKind> for ProfileKind {
    fn from(k: CliKind) -> Self {
        match k {
            CliKind::Player => ProfileKind::Player,
            CliKind::Bot => ProfileKind::Bot,
        }
    }
}

#[derive(Subcommand)]
enum AccountAction {
    List,
    /// Add a Microsoft account via OAuth2 (Live browser or Device Code flow)
    AddMsa {
        #[arg(long, value_enum, default_value_t = CliRole::Player)]
        role: CliRole,
    },
    /// Add an offline/local bot account
    AddOffline {
        username: String,
        #[arg(long, value_enum, default_value_t = CliRole::Bot)]
        role: CliRole,
    },
    Refresh {
        username_or_id: String,
    },
    Remove {
        username_or_id: String,
    },
}

#[derive(Subcommand)]
enum ProfileAction {
    List,
    Create {
        name: String,
        #[arg(long, value_enum, default_value_t = CliKind::Bot)]
        kind: CliKind,
        #[arg(long, default_value = "1.21.4")]
        mc_version: String,
        #[arg(long, group = "loader")]
        fabric: Option<String>,
        #[arg(long, group = "loader")]
        quilt: Option<String>,
        #[arg(long, group = "loader")]
        neoforge: Option<String>,
        #[arg(long, group = "loader")]
        forge: Option<String>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        server: Option<String>,
        /// Automatically restart with a fresh auth token on Invalid session errors or crashes
        #[arg(long)]
        auto_restart: bool,
    },
    /// Clone an existing profile's configuration under a new name
    Clone {
        source: String,
        new_name: String,
    },
    Remove {
        name_or_id: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    mub_core::cleanup_old_update_files();
    let cli = Cli::parse();
    if matches!(cli.command, Commands::Mcp) {
        return mcp::run_mcp_server().await;
    }
    let paths = AppPaths::default_root()?;
    paths.ensure_dirs()?;
    let settings = LauncherSettings::load(&paths.settings_file())?;

    match cli.command {
        Commands::Account { action } => handle_account(action, &paths, &settings).await?,
        Commands::Profile { action } => handle_profile(action, &paths)?,
        Commands::Launch { profiles } => {
            let mut acc_store = AccountStore::load(&paths.accounts_file())?;
            let prof_store = ProfileStore::load(&paths.profiles_file())?;
            let mut to_launch = Vec::new();
            for query in profiles {
                let p = prof_store
                    .get(&query)
                    .or_else(|| prof_store.find_by_name(&query))
                    .with_context(|| format!("Profile '{query}' not found"))?
                    .clone();
                let acc = resolve_account(&p, &mut acc_store, &settings, &paths).await?;
                to_launch.push((p, acc));
            }
            run_and_wait(&paths, &settings, to_launch).await?;
        }
        Commands::LaunchAll { kind } => {
            let mut acc_store = AccountStore::load(&paths.accounts_file())?;
            let prof_store = ProfileStore::load(&paths.profiles_file())?;
            let target_kind: ProfileKind = kind.into();
            let mut to_launch = Vec::new();
            for p in prof_store.profiles.iter().filter(|p| p.kind == target_kind) {
                let acc = resolve_account(p, &mut acc_store, &settings, &paths).await?;
                to_launch.push((p.clone(), acc));
            }
            if to_launch.is_empty() {
                println!("No {target_kind} profiles found.");
                return Ok(());
            }
            run_and_wait(&paths, &settings, to_launch).await?;
        }
        Commands::Mods { action } => handle_mods(action, &paths, &settings).await?,
        Commands::Pack { action } => handle_pack(action, &paths, &settings).await?,
        Commands::Java { action } => handle_java(action),
        Commands::Collection { action } => handle_collection(action, &paths, &settings).await?,
        Commands::Windows { action } => handle_windows(action, &paths)?,
        Commands::Replay { action } => handle_replay(action, &paths, &settings)?,
        Commands::Archive { action } => handle_archive(action)?,
        Commands::Mcp => unreachable!(),
        Commands::Update { check, token } => handle_update(check, token, &settings).await?,
    }

    Ok(())
}

async fn handle_update(check_only: bool, token: Option<String>, settings: &LauncherSettings) -> Result<()> {
    let effective_token = token
        .filter(|t| !t.trim().is_empty())
        .or_else(|| settings.effective_github_update_token());
    let token_ref = effective_token.as_deref();

    println!("Current version: v{}", mub_core::APP_VERSION);
    println!("Checking GitHub Releases...");
    let info = mub_core::check_for_updates(token_ref).await?;
    println!("Latest release:  {} ({})", info.tag_name, info.html_url);

    if !info.update_available {
        println!("ModsUndBots is already up to date.");
        return Ok(());
    }

    if !info.release_notes.trim().is_empty() {
        println!("\nRelease notes:\n{}", info.release_notes.trim());
    }

    if check_only {
        println!("\nRun `mub update` to download and install {}.", info.tag_name);
        return Ok(());
    }

    let asset = info
        .asset_name
        .as_deref()
        .unwrap_or("(unknown asset for this OS/arch)");
    println!("\nDownloading {asset}...");
    let installed = mub_core::download_and_install_update(&info, token_ref).await?;
    println!("Successfully updated to v{}!", installed.new_version);
    for path in installed.updated_binaries {
        println!("  Updated: {}", path.display());
    }
    Ok(())
}

async fn handle_account(
    action: AccountAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut store = AccountStore::load(&paths.accounts_file())?;
    match action {
        AccountAction::List => {
            if store.accounts.is_empty() {
                println!("No accounts configured.");
            } else {
                for a in &store.accounts {
                    let kind = if a.is_msa() { "MSA" } else { "Offline" };
                    let valid = if a.is_msa() {
                        if a.is_token_valid() { "valid" } else { "needs refresh" }
                    } else {
                        "n/a"
                    };
                    println!("{} | {} | {} | {} | {}", a.id, a.username, a.role, kind, valid);
                }
            }
        }
        AccountAction::AddMsa { role } => {
            let client = MsaAuthClient::new(&settings.msa_client_id);
            let acc = if client.uses_live_flow() {
                println!(
                    "Open this URL in your browser and sign in:\n{}",
                    MsaAuthClient::live_authorize_url()
                );
                print!("Paste the final redirect URL (or ?code=...) here: ");
                std::io::stdout().flush()?;
                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;
                client.exchange_live_code(&input, role.into()).await?
            } else {
                let dev = client.request_device_code().await?;
                println!(
                    "Open {} and enter code: {}",
                    dev.verification_uri, dev.user_code
                );
                client.poll_device_code(&dev, role.into()).await?
            };
            println!("Signed in as {} ({})", acc.username, acc.mc_uuid);
            store.upsert(acc);
            store.save(&paths.accounts_file())?;
        }
        AccountAction::AddOffline { username, role } => {
            let acc = Account::new_offline(username, role.into());
            println!("Added offline account {} ({})", acc.username, acc.id);
            store.upsert(acc);
            store.save(&paths.accounts_file())?;
        }
        AccountAction::Refresh { username_or_id } => {
            let acc = store
                .get(&username_or_id)
                .or_else(|| store.find_by_username(&username_or_id))
                .with_context(|| format!("Account '{username_or_id}' not found"))?
                .clone();
            let client = MsaAuthClient::new(&settings.msa_client_id);
            let refreshed = client.refresh_account(&acc).await?;
            println!("Refreshed token for {}", refreshed.username);
            store.upsert(refreshed);
            store.save(&paths.accounts_file())?;
        }
        AccountAction::Remove { username_or_id } => {
            let id = store
                .get(&username_or_id)
                .or_else(|| store.find_by_username(&username_or_id))
                .map(|a| a.id.clone())
                .with_context(|| format!("Account '{username_or_id}' not found"))?;
            store.remove(&id);
            store.save(&paths.accounts_file())?;
            println!("Removed account {id}");
        }
    }
    Ok(())
}

fn handle_profile(action: ProfileAction, paths: &AppPaths) -> Result<()> {
    let mut store = ProfileStore::load(&paths.profiles_file())?;
    let acc_store = AccountStore::load(&paths.accounts_file())?;

    match action {
        ProfileAction::List => {
            if store.profiles.is_empty() {
                println!("No profiles configured.");
            } else {
                for p in &store.profiles {
                    let acc_name = p
                        .account_id
                        .as_deref()
                        .and_then(|id| acc_store.get(id))
                        .map(|a| a.username.as_str())
                        .unwrap_or("<unassigned>");
                    let group_suffix = p
                        .group
                        .as_deref()
                        .map(|g| format!(" | group: {g}"))
                        .unwrap_or_default();
                    println!(
                        "{} | {} | {} | {} ({}) | account: {}{}",
                        p.id, p.name, p.kind, p.mc_version, p.mod_loader, acc_name, group_suffix
                    );
                }
            }
        }
        ProfileAction::Create {
            name,
            kind,
            mc_version,
            fabric,
            quilt,
            neoforge,
            forge,
            group,
            account,
            server,
            auto_restart,
        } => {
            let loader = if let Some(v) = fabric {
                ModLoader::Fabric { loader_version: v }
            } else if let Some(v) = quilt {
                ModLoader::Quilt { loader_version: v }
            } else if let Some(v) = neoforge {
                ModLoader::NeoForge { loader_version: v }
            } else if let Some(v) = forge {
                ModLoader::Forge { loader_version: v }
            } else {
                ModLoader::Vanilla
            };
            let mut profile = Profile::new(name, kind.into(), mc_version, loader);
            if let Some(acc_q) = account {
                let acc = acc_store
                    .get(&acc_q)
                    .or_else(|| acc_store.find_by_username(&acc_q))
                    .with_context(|| format!("Account '{acc_q}' not found"))?;
                profile.account_id = Some(acc.id.clone());
            }
            profile.group = group;
            profile.quick_connect = server;
            profile.auto_restart = auto_restart;
            println!("Created profile {} ({})", profile.name, profile.id);
            store.upsert(profile);
            store.save(&paths.profiles_file())?;
        }
        ProfileAction::Clone { source, new_name } => {
            let src = store
                .get(&source)
                .or_else(|| store.find_by_name(&source))
                .with_context(|| format!("Profile '{source}' not found"))?
                .clone();
            let cloned = src.clone_with_name(new_name);
            println!(
                "Cloned '{}' into '{}' ({})",
                src.name, cloned.name, cloned.id
            );
            store.upsert(cloned);
            store.save(&paths.profiles_file())?;
        }
        ProfileAction::Remove { name_or_id } => {
            let id = store
                .get(&name_or_id)
                .or_else(|| store.find_by_name(&name_or_id))
                .map(|p| p.id.clone())
                .with_context(|| format!("Profile '{name_or_id}' not found"))?;
            store.remove(&id);
            store.save(&paths.profiles_file())?;
            println!("Removed profile {id}");
        }
    }
    Ok(())
}

async fn resolve_account(
    profile: &Profile,
    acc_store: &mut AccountStore,
    settings: &LauncherSettings,
    paths: &AppPaths,
) -> Result<Account> {
    let acc_id = profile
        .account_id
        .as_deref()
        .with_context(|| format!("Profile '{}' has no assigned account", profile.name))?;
    let acc = acc_store
        .get(acc_id)
        .with_context(|| format!("Assigned account '{acc_id}' not found"))?
        .clone();

    if acc.is_msa()
        && (!acc.is_token_valid()
            || (profile.auto_restart
                && acc.needs_proactive_refresh(chrono::Duration::hours(6))))
    {
        println!("Refreshing MSA token for {}...", acc.username);
        let client = MsaAuthClient::new(&settings.msa_client_id);
        let refreshed = client.refresh_account(&acc).await?;
        acc_store.upsert(refreshed.clone());
        acc_store.save(&paths.accounts_file())?;
        return Ok(refreshed);
    }
    if !acc.is_msa() && acc.mc_access_token.is_none() {
        return Ok(acc);
    }
    if acc.is_msa() && !acc.is_token_valid() {
        bail!("Unable to validate token for {}", acc.username);
    }
    Ok(acc)
}

fn handle_windows(action: WindowsAction, paths: &AppPaths) -> Result<()> {
    use mub_core::{RunningStore, window};
    let running = RunningStore::alive(&paths.running_file());
    let find = |query: &str| -> Result<mub_core::RunningRecord> {
        let profiles = ProfileStore::load(&paths.profiles_file()).unwrap_or_default();
        let id = profiles
            .get(query)
            .or_else(|| profiles.find_by_name(query))
            .map(|p| p.id.clone())
            .unwrap_or_else(|| query.to_string());
        running
            .iter()
            .find(|r| r.profile_id == id || r.profile_name.eq_ignore_ascii_case(query))
            .cloned()
            .with_context(|| format!("'{query}' is not running (or was not started by mub)"))
    };
    match action {
        WindowsAction::List => {
            if running.is_empty() {
                println!("No running instances started by mub.");
            }
            for r in &running {
                let state = match window::pid_hidden(r.pid) {
                    Some(true) => "hidden",
                    Some(false) => "shown",
                    None => "no window",
                };
                println!("{:<24} pid {:<7} {:<9} {}", r.profile_name, r.pid, state, r.account_name);
            }
        }
        WindowsAction::Hide { profile } => {
            let r = find(&profile)?;
            let n = window::hide_pid(r.pid);
            println!("Hid {n} window(s) of {}", r.profile_name);
        }
        WindowsAction::Show { profile } => {
            let r = find(&profile)?;
            let n = window::show_pid(r.pid, true);
            println!("Showed {n} window(s) of {}", r.profile_name);
        }
        WindowsAction::Unhide { all } => {
            if !all {
                bail!("use `mub windows unhide --all` (or `mub windows show <profile>` for one)");
            }
            let n = window::unhide_all_java();
            println!("Showed {n} hidden game window(s)");
        }
    }
    Ok(())
}

async fn run_and_wait(
    paths: &AppPaths,
    settings: &LauncherSettings,
    items: Vec<(Profile, Account)>,
) -> Result<()> {
    let manager = InstanceManager::new();
    println!("Launching {} instance(s)...", items.len());
    let results = manager.launch_batch(paths, settings, items).await;
    for (id, res) in results {
        if let Err(e) = res {
            eprintln!("Failed to launch {id}: {e}");
        }
    }

    loop {
        let statuses = manager.list_statuses().await;
        let any_active = statuses.iter().any(|s| {
            matches!(
                s.state,
                mub_core::InstanceState::Preparing
                    | mub_core::InstanceState::Running
                    | mub_core::InstanceState::Restarting { .. }
            )
        });
        if !any_active {
            for s in &statuses {
                let failed = match &s.state {
                    mub_core::InstanceState::Failed { error } => {
                        eprintln!("{}: failed: {error}", s.profile_name);
                        true
                    }
                    mub_core::InstanceState::Stopped { exit_code } => {
                        println!("{}: exited with code {exit_code:?}", s.profile_name);
                        !matches!(exit_code, Some(0) | None)
                    }
                    _ => false,
                };
                if failed {
                    let tail: Vec<&String> = s.logs.iter().rev().take(15).collect();
                    for line in tail.into_iter().rev() {
                        eprintln!("  | {line}");
                    }
                }
            }
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    println!("All instances exited.");
    Ok(())
}

async fn resolve_catalog_version(
    catalog: &CatalogClient,
    source_filter: SourceFilter,
    kind: ContentKind,
    project: &str,
    mc_version: Option<&str>,
    loader: Option<&ModLoader>,
) -> Result<CatalogVersion> {
    match source_filter {
        SourceFilter::Modrinth => {
            let versions = catalog
                .list_versions(ContentSource::Modrinth, project, kind, mc_version, loader)
                .await?;
            versions
                .into_iter()
                .next()
                .with_context(|| format!("No compatible Modrinth version found for '{project}'"))
        }
        SourceFilter::CurseForge => {
            let cf_id = resolve_curseforge_project_id(catalog, kind, project, mc_version, loader).await?;
            let versions = catalog
                .list_versions(ContentSource::CurseForge, &cf_id, kind, mc_version, loader)
                .await?;
            versions
                .into_iter()
                .next()
                .with_context(|| format!("No compatible CurseForge version found for '{project}'"))
        }
        SourceFilter::GitHub => {
            let versions = catalog
                .list_versions(ContentSource::GitHub, project, kind, mc_version, loader)
                .await?;
            versions
                .into_iter()
                .next()
                .with_context(|| format!("No compatible GitHub release found for '{project}'"))
        }
        SourceFilter::All => {
            if mub_core::github::parse_repo_spec(project).is_some()
                && let Ok(versions) = catalog
                    .list_versions(ContentSource::GitHub, project, kind, mc_version, loader)
                    .await
                && let Some(first) = versions.into_iter().next()
            {
                return Ok(first);
            }
            let is_numeric = project.chars().all(|c| c.is_ascii_digit()) && !project.is_empty();
            if is_numeric
                && catalog.has_curseforge()
                && let Ok(versions) = catalog
                    .list_versions(ContentSource::CurseForge, project, kind, mc_version, loader)
                    .await
                && let Some(first) = versions.into_iter().next()
            {
                return Ok(first);
            }
            if let Ok(versions) = catalog
                .list_versions(ContentSource::Modrinth, project, kind, mc_version, loader)
                .await
                && let Some(first) = versions.into_iter().next()
            {
                return Ok(first);
            }
            if catalog.has_curseforge() {
                let cf_id =
                    resolve_curseforge_project_id(catalog, kind, project, mc_version, loader).await?;
                let versions = catalog
                    .list_versions(ContentSource::CurseForge, &cf_id, kind, mc_version, loader)
                    .await?;
                if let Some(first) = versions.into_iter().next() {
                    return Ok(first);
                }
            }
            bail!("No compatible version found for '{project}'");
        }
    }
}

async fn resolve_curseforge_project_id(
    catalog: &CatalogClient,
    kind: ContentKind,
    project: &str,
    mc_version: Option<&str>,
    loader: Option<&ModLoader>,
) -> Result<String> {
    if project.chars().all(|c| c.is_ascii_digit()) && !project.is_empty() {
        return Ok(project.to_string());
    }
    let resp = catalog
        .search(
            SourceFilter::CurseForge,
            kind,
            project,
            mc_version,
            loader,
            &[],
            CatalogSort::Relevance,
            0,
            10,
        )
        .await?;
    let hit = resp
        .hits
        .iter()
        .find(|h| h.slug.eq_ignore_ascii_case(project))
        .or_else(|| resp.hits.first())
        .with_context(|| format!("CurseForge project '{project}' not found"))?;
    hit.curseforge_id
        .map(|id| id.to_string())
        .with_context(|| format!("CurseForge hit '{}' missing project ID", hit.title))
}

async fn handle_mods(
    action: ModsAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut prof_store = ProfileStore::load(&paths.profiles_file())?;
    let catalog = CatalogClient::with_github(
        settings.effective_curseforge_api_key(),
        settings.effective_github_update_token(),
        settings.github_mod_repos.clone(),
    );

    match action {
        ModsAction::Search {
            query,
            mc_version,
            fabric,
            source,
            kind,
            limit,
        } => {
            let loader = fabric.then(|| ModLoader::Fabric {
                loader_version: String::new(),
            });
            let resp = catalog
                .search(
                    source.into(),
                    kind.into(),
                    &query,
                    mc_version.as_deref(),
                    loader.as_ref(),
                    &[],
                    CatalogSort::Relevance,
                    0,
                    limit,
                )
                .await?;
            if resp.hits.is_empty() {
                println!("No results found.");
            } else {
                for h in resp.hits {
                    let sources_str: Vec<String> =
                        h.sources.iter().map(|s| s.to_string()).collect();
                    let ids = match (&h.modrinth_id, h.curseforge_id) {
                        (Some(mr), Some(cf)) => format!("mr:{mr}, cf:{cf}"),
                        (Some(mr), None) => format!("mr:{mr}"),
                        (None, Some(cf)) => format!("cf:{cf}"),
                        (None, None) => h.slug.clone(),
                    };
                    println!(
                        "{} ({}) [{} | {}] by {} | {} downloads\n  {}",
                        h.title,
                        h.slug,
                        sources_str.join("+"),
                        ids,
                        h.author,
                        h.downloads,
                        h.description
                    );
                }
            }
        }
        ModsAction::Install {
            project,
            profile,
            all_bots,
            source,
            kind,
        } => {
            let content_kind: ContentKind = kind.into();
            if content_kind == ContentKind::Modpack {
                let pack_kind = if all_bots {
                    ProfileKind::Bot
                } else {
                    ProfileKind::Player
                };
                let latest = resolve_catalog_version(
                    &catalog,
                    source.into(),
                    content_kind,
                    &project,
                    None,
                    None,
                )
                .await?;
                let res = install_modpack_from_catalog(
                    paths,
                    &catalog,
                    &latest,
                    profile.as_deref(),
                    pack_kind,
                    settings.max_concurrent_downloads,
                    |msg| println!("{msg}"),
                )
                .await?;
                println!(
                    "Installed modpack '{}' ({}) — {} file(s), {} override(s).",
                    res.profile.name, res.profile.id, res.downloaded_files, res.extracted_overrides
                );
                for rf in &res.restricted_files {
                    eprintln!(
                        "Warning: '{}' has third-party distribution disabled; download manually at {}",
                        rf.filename, rf.website_url
                    );
                }
                prof_store.upsert(res.profile);
                prof_store.save(&paths.profiles_file())?;
                return Ok(());
            }

            let targets: Vec<&Profile> = if all_bots {
                prof_store
                    .profiles
                    .iter()
                    .filter(|p| p.kind == ProfileKind::Bot)
                    .collect()
            } else {
                let q = profile.context("Provide --profile <name> or --all-bots")?;
                let p = prof_store
                    .get(&q)
                    .or_else(|| prof_store.find_by_name(&q))
                    .with_context(|| format!("Profile '{q}' not found"))?;
                vec![p]
            };

            if targets.is_empty() {
                println!("No matching target profiles found.");
                return Ok(());
            }

            let reference = targets[0];
            let latest = resolve_catalog_version(
                &catalog,
                source.into(),
                content_kind,
                &project,
                Some(&reference.mc_version),
                Some(&reference.mod_loader),
            )
            .await?;

            let ids: Vec<String> = targets.iter().map(|p| p.id.clone()).collect();
            let installed = catalog
                .install_with_dependencies(
                    paths,
                    &ids,
                    content_kind,
                    &latest,
                    Some(&reference.mc_version),
                    Some(&reference.mod_loader),
                )
                .await?;
            println!(
                "Installed {} ({}) [+{} dependencies] to {} profile(s): {}",
                installed.first().map(String::as_str).unwrap_or(&project),
                latest.version_number,
                installed.len().saturating_sub(1),
                ids.len(),
                installed.join(", ")
            );
        }
        ModsAction::Update { profile, kind } => {
            let p = prof_store
                .get(&profile)
                .or_else(|| prof_store.find_by_name(&profile))
                .with_context(|| format!("Profile '{profile}' not found"))?;
            let kinds: Vec<ContentKind> = match kind {
                Some(k) => vec![k.into()],
                None => vec![
                    ContentKind::Mod,
                    ContentKind::ResourcePack,
                    ContentKind::Shader,
                    ContentKind::DataPack,
                ],
            };

            let mut total_updates = 0usize;
            for k in kinds {
                let updates = catalog
                    .identify_and_check_updates(paths, &p.id, k, &p.mc_version, &p.mod_loader)
                    .await?;
                if updates.is_empty() {
                    continue;
                }
                for u in updates {
                    match catalog
                        .update_all_content(
                            paths,
                            &p.id,
                            std::slice::from_ref(&u),
                            Some(&p.mc_version),
                            Some(&p.mod_loader),
                        )
                        .await
                    {
                        Ok(updated_names) => {
                            total_updates += updated_names.len();
                            for name in updated_names {
                                println!(
                                    "[{}] Updated {} ({} -> {})",
                                    u.source,
                                    name,
                                    u.current_version,
                                    u.latest_version.version_number
                                );
                            }
                        }
                        Err(MubError::CurseForgeDistributionRestricted {
                            filename,
                            website_url,
                        }) => {
                            eprintln!(
                                "Warning: '{filename}' has third-party distribution disabled; download manually at {website_url}"
                            );
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            if total_updates == 0 {
                println!("All content in '{}' is up to date.", p.name);
            }
        }
        ModsAction::List { profile, kind } => {
            let p = prof_store
                .get(&profile)
                .or_else(|| prof_store.find_by_name(&profile))
                .with_context(|| format!("Profile '{profile}' not found"))?;
            let content_kind: ContentKind = kind.into();
            let items = list_installed_content(paths, &p.id, content_kind)?;
            if items.is_empty() {
                println!("No {} installed in '{}'.", content_kind.label(), p.name);
            } else {
                for m in items {
                    let state = if m.enabled { "enabled" } else { "disabled" };
                    println!(
                        "{} ({:.1} KB, {})",
                        m.filename,
                        m.size_bytes as f64 / 1024.0,
                        state
                    );
                }
            }
        }
        ModsAction::Remove {
            profile,
            filename,
            kind,
        } => {
            let p = prof_store
                .get(&profile)
                .or_else(|| prof_store.find_by_name(&profile))
                .with_context(|| format!("Profile '{profile}' not found"))?;
            remove_installed_content(paths, &p.id, kind.into(), &filename)?;
            println!("Removed '{}' from '{}'.", filename, p.name);
        }
    }

    Ok(())
}

async fn handle_pack(
    action: PackAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut prof_store = ProfileStore::load(&paths.profiles_file())?;

    match action {
        PackAction::Import { file, name, kind } => {
            if !file.is_file() {
                bail!("Modpack file '{}' does not exist", file.display());
            }
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();

            let res = match ext.as_str() {
                "mrpack" => {
                    import_mrpack(
                        paths,
                        &file,
                        name.as_deref(),
                        kind.into(),
                        settings.max_concurrent_downloads,
                        |msg| println!("{msg}"),
                    )
                    .await?
                }
                "zip" => {
                    let cf_key = settings.effective_curseforge_api_key().context(
                        "Importing a CurseForge .zip pack requires a CurseForge API key (set curseforge_api_key in settings.json or MUB_CURSEFORGE_API_KEY).",
                    )?;
                    let cf_client = CurseForgeClient::new(cf_key);
                    import_curseforge_pack(
                        paths,
                        &file,
                        &cf_client,
                        name.as_deref(),
                        kind.into(),
                        settings.max_concurrent_downloads,
                        |msg| println!("{msg}"),
                    )
                    .await?
                }
                _ => bail!(
                    "Unsupported modpack file '{}': expected .mrpack or .zip",
                    file.display()
                ),
            };

            println!(
                "Imported '{}' ({}) — {} file(s) downloaded, {} override(s) extracted.",
                res.profile.name, res.profile.id, res.downloaded_files, res.extracted_overrides
            );
            for rf in &res.restricted_files {
                eprintln!(
                    "Warning: '{}' has third-party distribution disabled; download manually at {}",
                    rf.filename, rf.website_url
                );
            }
            prof_store.upsert(res.profile);
            prof_store.save(&paths.profiles_file())?;
        }
        PackAction::Export {
            profile,
            output,
            version,
            summary,
        } => {
            let p = prof_store
                .get(&profile)
                .or_else(|| prof_store.find_by_name(&profile))
                .with_context(|| format!("Profile '{profile}' not found"))?;
            export_mrpack(paths, p, &output, &version, summary.as_deref())?;
            println!("Exported '{}' to {}", p.name, output.display());
        }
    }

    Ok(())
}

fn handle_java(action: JavaAction) {
    match action {
        JavaAction::Detect => {
            let installs = detect_java_installations();
            if installs.is_empty() {
                println!("No Java installations detected.");
            } else {
                for j in installs {
                    println!(
                        "Java {} ({}) | {} | {}",
                        j.major,
                        j.version,
                        j.vendor,
                        j.path.display()
                    );
                }
            }
        }
    }
}

async fn handle_collection(
    action: CollectionAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut store = BotCollectionStore::load(&paths.collections_file())?;
    let prof_store = ProfileStore::load(&paths.profiles_file())?;

    match action {
        CollectionAction::List => {
            if store.collections.is_empty() {
                println!("No bot collections configured.");
            } else {
                for c in &store.collections {
                    println!(
                        "{} | {} | {} profile(s) | stagger={}ms",
                        c.id,
                        c.name,
                        c.profile_ids.len(),
                        c.stagger_ms.unwrap_or(settings.batch_launch_stagger_ms)
                    );
                }
            }
        }
        CollectionAction::Create {
            name,
            description,
            stagger_ms,
            profiles,
        } => {
            if store.find_by_name(&name).is_some() {
                bail!("Collection '{name}' already exists");
            }
            let mut col = BotCollection::new(&name);
            col.description = description;
            col.stagger_ms = stagger_ms;
            for q in profiles {
                let p = prof_store
                    .get(&q)
                    .or_else(|| prof_store.find_by_name(&q))
                    .with_context(|| format!("Profile '{q}' not found"))?;
                col.add_profile(&p.id);
            }
            println!("Created collection '{}' ({})", col.name, col.id);
            store.upsert(col);
            store.save(&paths.collections_file())?;
        }
        CollectionAction::Add {
            collection,
            profiles,
        } => {
            let id = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .id
                .clone();
            let col = store.get_mut(&id).unwrap();
            for q in profiles {
                let p = prof_store
                    .get(&q)
                    .or_else(|| prof_store.find_by_name(&q))
                    .with_context(|| format!("Profile '{q}' not found"))?;
                col.add_profile(&p.id);
            }
            println!(
                "Updated collection '{}' ({} profiles)",
                col.name,
                col.profile_ids.len()
            );
            store.save(&paths.collections_file())?;
        }
        CollectionAction::Remove {
            collection,
            profiles,
        } => {
            let id = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .id
                .clone();
            let col = store.get_mut(&id).unwrap();
            for q in profiles {
                if let Some(p) = prof_store.get(&q).or_else(|| prof_store.find_by_name(&q)) {
                    col.remove_profile(&p.id);
                } else {
                    col.remove_profile(&q);
                }
            }
            println!(
                "Updated collection '{}' ({} profiles)",
                col.name,
                col.profile_ids.len()
            );
            store.save(&paths.collections_file())?;
        }
        CollectionAction::Delete { collection } => {
            let id = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .id
                .clone();
            let removed = store.remove(&id).unwrap();
            store.save(&paths.collections_file())?;
            println!("Deleted collection '{}'", removed.name);
        }
        CollectionAction::Prepare { collection } => {
            let col = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?;
            let mut join_set = tokio::task::JoinSet::new();
            for pid in &col.profile_ids {
                if let Some(p) = prof_store.get(pid).cloned() {
                    let paths = paths.clone();
                    let settings = settings.clone();
                    join_set.spawn(async move {
                        println!("Preparing '{}'...", p.name);
                        let pname_java = p.name.clone();
                        let java_bin = ensure_java_for_mc(
                            &paths,
                            p.java_path.as_deref(),
                            &settings.default_java_path,
                            &p.mc_version,
                            move |msg| println!("  [{pname_java}] {msg}"),
                        )
                        .await?;
                        let pname = p.name.clone();
                        prepare_profile_version(&paths, &settings, &p, &java_bin, move |msg| {
                            println!("  [{pname}] {msg}");
                        })
                        .await
                    });
                }
            }
            while let Some(res) = join_set.join_next().await {
                res??;
            }
            println!("Collection '{}' prepared.", col.name);
        }
        CollectionAction::Start { collection } => {
            let col_id = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .id
                .clone();
            let col = store.get(&col_id).unwrap().clone();
            let mut acc_store = AccountStore::load(&paths.accounts_file())?;
            let mut to_launch = Vec::new();
            for pid in &col.profile_ids {
                if let Some(p) = prof_store.get(pid) {
                    let acc = resolve_account(p, &mut acc_store, settings, paths).await?;
                    to_launch.push((p.clone(), acc));
                }
            }
            if to_launch.is_empty() {
                println!("Collection '{}' has no profiles to launch.", col.name);
                return Ok(());
            }
            if let Some(c) = store.get_mut(&col_id) {
                c.last_started_at = Some(chrono::Utc::now());
            }
            store.save(&paths.collections_file())?;

            let effective_settings = LauncherSettings {
                batch_launch_stagger_ms: col.stagger_ms.unwrap_or(settings.batch_launch_stagger_ms),
                ..settings.clone()
            };
            run_and_wait(paths, &effective_settings, to_launch).await?;
        }
    }

    Ok(())
}

fn handle_replay(
    action: ReplayAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let prof_store = ProfileStore::load(&paths.profiles_file())?;
    match action {
        ReplayAction::List => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            if scan.sessions.is_empty() && scan.orphaned_temps.is_empty() {
                println!("No Flashback replay sessions or orphaned recordings found.");
                return Ok(());
            }
            for s in &scan.sessions {
                let dur_sec = s.total_duration_ms / 1000;
                let mb = s.total_raw_bytes as f64 / (1024.0 * 1024.0);
                println!(
                    "{} | status={} | project={} | clips={} | gaps={} | {}s | {:.2} MB | bots=[{}]",
                    s.session_id,
                    s.status,
                    s.project_name,
                    s.clips.len(),
                    s.gaps.len(),
                    dur_sec,
                    mb,
                    s.bots.join(", ")
                );
            }
            if !scan.orphaned_temps.is_empty() {
                println!(
                    "\nOrphaned crashed recordings ({}):",
                    scan.orphaned_temps.len()
                );
                for o in &scan.orphaned_temps {
                    println!(
                        "  {} | profile={} | ticks={} | chunks={}/{} | {} bytes",
                        o.temp_dir.display(),
                        o.profile_name.as_deref().unwrap_or(&o.profile_id),
                        o.total_ticks,
                        o.existing_chunk_count,
                        o.chunk_count,
                        o.size_bytes
                    );
                }
            }
        }
        ReplayAction::Inspect { session } => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            let s = scan
                .sessions
                .iter()
                .find(|s| s.session_id == session)
                .with_context(|| format!("Replay session '{session}' not found"))?;
            println!("Session:     {}", s.session_id);
            println!("Project:     {} (job={})", s.project_name, s.job_id);
            println!("Status:      {}", s.status);
            println!("MC / Dim:    {} / {}", s.mc_version, s.dimension);
            println!("Bots:        {}", s.bots.join(", "));
            println!(
                "Duration:    {} ms ({} ticks, {} bytes raw)",
                s.total_duration_ms, s.total_ticks, s.total_raw_bytes
            );
            println!("\nClips ({}):", s.clips.len());
            for c in &s.clips {
                println!(
                    "  {} | seq={} slot={} bot={} | {} ticks | {}->{} | {} bytes | {}",
                    c.clip_id,
                    c.sidecar.segment_seq,
                    c.sidecar.slot_id,
                    c.sidecar.bot_name,
                    c.sidecar.duration_ticks,
                    c.sidecar.start_reason,
                    c.sidecar.end_reason,
                    c.file_size_bytes,
                    c.zip_path.display()
                );
            }
            if !s.gaps.is_empty() {
                println!("\nTimeline gaps ({}):", s.gaps.len());
                for g in &s.gaps {
                    println!(
                        "  after {} -> before {} ({} ms)",
                        g.after_clip_id, g.before_clip_id, g.duration_ms
                    );
                }
            }
            if !s.spliced_records.is_empty() {
                println!("\nSpliced outputs ({}):", s.spliced_records.len());
                for r in &s.spliced_records {
                    println!(
                        "  {} | {} | {} bytes | {}",
                        r.id,
                        r.name,
                        r.output_bytes,
                        r.output_path.display()
                    );
                }
            }
        }
        ReplayAction::Recover => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            if scan.orphaned_temps.is_empty() {
                println!("No orphaned crashed Flashback recordings found.");
                return Ok(());
            }
            for orphan in &scan.orphaned_temps {
                let clip = recover_orphaned_recording(paths, orphan)?;
                println!(
                    "Recovered '{}' -> {} ({} ticks, {} bytes)",
                    orphan.temp_dir.display(),
                    clip.zip_path.display(),
                    clip.sidecar.duration_ticks,
                    clip.file_size_bytes
                );
            }
        }
        ReplayAction::Splice {
            sessions,
            all_ready,
            threads,
            name,
            output,
            send_to,
            no_markers,
            no_dedup,
            drop_clips,
        } => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            let mut queue: Vec<&mub_core::ReplaySession> = Vec::new();
            for id in &sessions {
                let s = scan
                    .sessions
                    .iter()
                    .find(|s| &s.session_id == id)
                    .with_context(|| format!("Replay session '{id}' not found"))?;
                if !queue.iter().any(|q| q.session_id == s.session_id) {
                    queue.push(s);
                }
            }
            if all_ready {
                for s in &scan.sessions {
                    if s.status == mub_core::ReplaySessionStatus::Ready
                        && !s.clips.is_empty()
                        && !queue.iter().any(|q| q.session_id == s.session_id)
                    {
                        queue.push(s);
                    }
                }
            }
            if queue.is_empty() {
                println!("No replay sessions to splice.");
                return Ok(());
            }
            if queue.len() > 1 && (name.is_some() || output.is_some()) {
                anyhow::bail!("--name and --output only work when splicing a single session");
            }

            let total = queue.len();
            let mut failures = 0usize;
            for (pos, s) in queue.into_iter().enumerate() {
                if total > 1 {
                    println!("== Queue {}/{}: session {} ==", pos + 1, total, s.session_id);
                }
                let output_name = name.clone().unwrap_or_else(|| {
                    if s.project_name.is_empty() {
                        s.session_id.clone()
                    } else {
                        s.project_name.clone()
                    }
                });
                let opts = SpliceOptions {
                    output_name,
                    deduplicate_chunks: !no_dedup,
                    insert_handoff_markers: !no_markers,
                    drop_clip_ids: drop_clips.clone(),
                    threads,
                };
                let res = splice_session(
                    paths,
                    s,
                    output.as_deref(),
                    &opts,
                    |p| {
                        println!(
                            "[{}] {:>3.0}% {}",
                            p.phase,
                            p.fraction * 100.0,
                            p.message
                        )
                    },
                    None,
                );
                let res = match res {
                    Ok((res, _rec)) => res,
                    Err(e) if total > 1 => {
                        eprintln!("Splice of session '{}' failed: {e}", s.session_id);
                        failures += 1;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                };
                println!(
                    "Spliced {} clip(s) ({} chunks, {} ticks) -> {} ({} bytes; chunk packets {}/{} unique; {:.1}s on {} threads)",
                    res.clip_count,
                    res.chunk_count,
                    res.total_ticks,
                    res.output_path.display(),
                    res.output_bytes,
                    res.unique_chunk_packets,
                    res.total_chunk_packets,
                    res.elapsed_ms as f64 / 1000.0,
                    res.threads_used
                );
                if let Some(target_query) = &send_to {
                    let target_dir =
                        resolve_replay_target_dir(paths, &prof_store, settings, target_query);
                    let dest = send_replay_to_target(&res.output_path, &target_dir)?;
                    record_replay_export(paths, &res.output_path, &dest)?;
                    println!("Sent spliced replay to {}", dest.display());
                }
            }
            if failures > 0 {
                anyhow::bail!("{failures} of {total} queued splice(s) failed");
            }
        }
        ReplayAction::Send { spliced, to } => {
            let src = resolve_spliced_replay_path(paths, &spliced)?;
            let target_dir = resolve_replay_target_dir(paths, &prof_store, settings, &to);
            let dest = send_replay_to_target(&src, &target_dir)?;
            record_replay_export(paths, &src, &dest)?;
            println!("Sent '{}' -> '{}'", src.display(), dest.display());
        }
        ReplayAction::Cleanup {
            session,
            archive,
            delete,
        } => {
            let scan = scan_replay_workspace(paths, &prof_store.profiles)?;
            let s = scan
                .sessions
                .iter()
                .find(|s| s.session_id == session)
                .with_context(|| format!("Replay session '{session}' not found"))?;
            if archive {
                let dest = archive_raw_session(paths, s)?;
                println!("Archived raw clips for '{}' to {}", s.session_id, dest.display());
            } else if delete {
                let freed = delete_raw_session(s)?;
                println!(
                    "Deleted raw clips for '{}' (freed {} bytes)",
                    s.session_id, freed
                );
            }
        }
    }
    Ok(())
}

fn handle_archive(action: ArchiveAction) -> Result<()> {
    match action {
        ArchiveAction::Init { repo } => {
            mub_core::soho::init(&repo)?;
            println!("Initialized Soho repository at {}", repo.display());
        }
        ArchiveAction::Backup {
            repo,
            input,
            id,
            mode,
        } => {
            let report =
                mub_core::soho::backup_snapshot(&repo, &input, id, mode.into(), None, &mut |_, _| {
                })?;
            println!(
                "Snapshot '{}' backed up: world={} B, new={} B, parity={} B, objects={}, reused={}, chunks={}, {:.2}s",
                report.id,
                report.world_bytes,
                report.new_bytes,
                report.parity_bytes,
                report.objects,
                report.reused_files,
                report.scanned_chunks,
                report.seconds
            );
        }
        ArchiveAction::List { repo } => {
            let stats = mub_core::soho::list(&repo)?;
            for s in &stats.snapshots {
                println!("{}  {} files  {} bytes", s.id, s.file_count, s.total_bytes);
            }
            println!(
                "{} snapshot(s), {} generation(s), {} total bytes",
                stats.snapshots.len(),
                stats.generation_count,
                stats.total_bytes
            );
        }
        ArchiveAction::Stats { repo } => {
            let stats = mub_core::soho::list(&repo)?;
            println!(
                "snapshots={} generations={} total_bytes={}",
                stats.snapshots.len(),
                stats.generation_count,
                stats.total_bytes
            );
        }
        ArchiveAction::Restore { repo, id, output } => {
            let zip_out = output
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
            mub_core::soho::restore_snapshot(&repo, &id, &output, zip_out, None, &mut |_, _| {})?;
            println!("Restored '{}' to {}", id, output.display());
        }
        ArchiveAction::Index { repo } => {
            let report = mub_core::soho::index_repo(&repo)?;
            println!(
                "Indexed {} generation(s) (mapped_index={})",
                report.generations, report.has_mapped_index
            );
        }
        ArchiveAction::Verify { repo } => {
            let report = mub_core::soho::verify_repo(&repo)?;
            println!(
                "Verified {} generation(s): OK",
                report.generations_checked
            );
        }
        ArchiveAction::Repair { repo } => {
            let report = mub_core::soho::repair_repo(&repo)?;
            println!(
                "Checked {} generation(s), repaired {} generation(s)",
                report.generations_checked, report.repaired_generations
            );
        }
    }
    Ok(())
}
