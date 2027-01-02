mod commands;
mod mcp;

// Windows' own allocator makes many threads wait on each other while map chunks are decoded.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use mub_archive::SohoBackupMode;
use mub_core::{AccountRole, AppPaths, ContentKind, LauncherSettings, ProfileKind, SourceFilter};

use commands::{
    account::{AccountAction, handle_account},
    archive::{ArchiveAction, handle_archive},
    collection::{CollectionAction, handle_collection},
    launch::{handle_launch, handle_launch_all, handle_logs, handle_stop},
    manhattan::{ManhattanAction, handle_manhattan},
    mods::{ModsAction, handle_mods},
    pack::{PackAction, handle_pack},
    profile::{ProfileAction, handle_profile},
    replay::{ReplayAction, handle_replay},
    server::{ServerAction, handle_server},
    update::{JavaAction, handle_java, handle_update},
    windows::{WindowsAction, handle_windows},
};

#[derive(Parser)]
#[command(
    name = "mub",
    about = "ModsUndBots CLI — multi-instance & bot launcher"
)]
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
    /// Stop one or more running instances (or all with --all)
    Stop {
        /// Profile names or IDs to stop
        #[arg(required_unless_present = "all")]
        profiles: Vec<String>,
        /// Stop all running instances tracked by ModsUndBots
        #[arg(long)]
        all: bool,
    },
    /// Print recent lines from an instance's latest.log
    Logs {
        /// Profile name or ID
        profile: String,
        /// Number of trailing lines to print
        #[arg(long, default_value_t = 80)]
        tail: usize,
    },
    /// Search, install, update, and manage mods & content from Modrinth / CurseForge / GitHub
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
    /// Run pure-Rust Manhattan protocol bots using configured MUB accounts
    Manhattan {
        #[command(subcommand)]
        action: ManhattanAction,
    },
    /// Manage Minecraft server providers (Pterodactyl hosts like WiseHosting, bookmarks, files, backups)
    Server {
        #[command(subcommand)]
        action: ServerAction,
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
pub enum CliSohoMode {
    Zstd,
    Chunk,
    Whole,
}

impl From<CliSohoMode> for SohoBackupMode {
    fn from(m: CliSohoMode) -> Self {
        match m {
            CliSohoMode::Zstd => Self::Zstd,
            CliSohoMode::Chunk => Self::Chunk,
            CliSohoMode::Whole => Self::Whole,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum CliSource {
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
pub enum CliContentKind {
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
pub enum CliRole {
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
pub enum CliKind {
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

#[tokio::main]
async fn main() -> Result<()> {
    mub_core::set_app_version(env!("CARGO_PKG_VERSION"));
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
        Commands::Profile { action } => handle_profile(action, &paths).await?,
        Commands::Launch { profiles } => handle_launch(profiles, &paths, &settings).await?,
        Commands::LaunchAll { kind } => handle_launch_all(kind.into(), &paths, &settings).await?,
        Commands::Stop { profiles, all } => handle_stop(profiles, all, &paths).await?,
        Commands::Logs { profile, tail } => handle_logs(profile, tail, &paths)?,
        Commands::Mods { action } => handle_mods(action, &paths, &settings).await?,
        Commands::Pack { action } => handle_pack(action, &paths, &settings).await?,
        Commands::Java { action } => handle_java(action),
        Commands::Collection { action } => handle_collection(action, &paths, &settings).await?,
        Commands::Windows { action } => handle_windows(action, &paths)?,
        Commands::Replay { action } => handle_replay(action, &paths, &settings)?,
        Commands::Archive { action } => handle_archive(action, &paths).await?,
        Commands::Manhattan { action } => handle_manhattan(action, &paths, &settings).await?,
        Commands::Server { action } => handle_server(action, &paths).await?,
        Commands::Mcp => unreachable!(),
        Commands::Update { check, token } => handle_update(check, token, &settings).await?,
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_new_profile_mods_stop_and_logs_subcommands() {
        assert!(
            Cli::try_parse_from([
                "mub",
                "profile",
                "update",
                "Miner-1",
                "--ram-max",
                "2048",
                "--resolution",
                "1280x720",
                "--auto-restart",
                "true",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["mub", "profile", "assign-account", "Miner-1", "Bot01"]).is_ok()
        );
        assert!(
            Cli::try_parse_from(["mub", "profile", "assign-account", "Miner-1", "--none"]).is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "mub",
                "profile",
                "clone",
                "Miner-1",
                "Miner-2",
                "--no-content"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from(["mub", "mods", "update", "--all-bots", "--check-only"]).is_ok()
        );
        assert!(Cli::try_parse_from(["mub", "mods", "update", "--collection", "Workers"]).is_ok());
        assert!(Cli::try_parse_from(["mub", "stop", "Miner-1", "Miner-2"]).is_ok());
        assert!(Cli::try_parse_from(["mub", "stop", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["mub", "logs", "Miner-1", "--tail", "150"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "mub",
                "archive",
                "sftp",
                "ls",
                "--host",
                "sftp.example.com",
                "--port",
                "2022",
                "--user",
                "admin",
                "--password",
                "secret",
                "/world"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "mub", "archive", "sftp", "download", "--server", "SMP", "--out", "./out", "/world"
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "mub",
                "archive",
                "sftp",
                "backup",
                "--server",
                "SMP",
                "--repo",
                "./repo",
                "--id",
                "Day_01",
                "/world",
                "/world_nether"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["mub", "manhattan", "accounts"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "mub",
                "manhattan",
                "run",
                "--server",
                "127.0.0.1:25565",
                "--all-bots",
                "--mode",
                "worker",
                "--tags",
                "mub,deming"
            ])
            .is_ok()
        );
    }
}
