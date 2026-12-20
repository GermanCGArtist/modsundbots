use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use mub_core::{
    AppPaths, PowerSignal, ProviderKind, PterodactylClient, ServerProvider, ServerProviderConfig,
    ServerProviderStore, open_url_in_browser,
};

#[derive(Subcommand)]
pub enum ServerAction {
    /// Manage saved server providers (Pterodactyl hosts or browser bookmarks)
    Provider {
        #[command(subcommand)]
        action: ProviderAction,
    },
    /// List servers accessible through a provider API
    List {
        /// Provider name or ID
        provider: String,
        /// Optional one-off API key override
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Show live state and resource usage for a server
    Status {
        provider: String,
        server: String,
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Send a power signal (start, stop, restart, kill)
    Power {
        provider: String,
        server: String,
        #[arg(value_enum)]
        signal: CliPowerSignal,
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Send a console command to a running server
    Cmd {
        provider: String,
        server: String,
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
        #[arg(long)]
        api_key: Option<String>,
    },
    /// Browse, read, write, create folders, or delete remote files
    Files {
        #[command(subcommand)]
        action: FilesAction,
    },
    /// List, create, restore, delete, or get download URLs for server backups
    Backups {
        #[command(subcommand)]
        action: BackupsAction,
    },
}

#[derive(Subcommand)]
pub enum ProviderAction {
    /// List saved server providers (API keys redacted)
    List,
    /// Add a new Pterodactyl API provider or browser bookmark
    Add {
        #[arg(long)]
        name: String,
        #[arg(long, value_enum, default_value_t = CliProviderKind::Pterodactyl)]
        kind: CliProviderKind,
        #[arg(long)]
        url: String,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        no_save_key: bool,
        #[arg(long)]
        notes: Option<String>,
    },
    /// Remove a saved server provider by name or ID
    Remove { provider: String },
    /// Open the provider panel (or specific server) in the default browser
    Open {
        provider: String,
        #[arg(long)]
        server: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum FilesAction {
    List {
        provider: String,
        server: String,
        #[arg(default_value = "/")]
        directory: String,
        #[arg(long)]
        api_key: Option<String>,
    },
    Read {
        provider: String,
        server: String,
        file: String,
        #[arg(long)]
        api_key: Option<String>,
    },
    Write {
        provider: String,
        server: String,
        file: String,
        #[arg(long)]
        content: String,
        #[arg(long)]
        api_key: Option<String>,
    },
    Mkdir {
        provider: String,
        server: String,
        #[arg(long, default_value = "/")]
        root: String,
        name: String,
        #[arg(long)]
        api_key: Option<String>,
    },
    Delete {
        provider: String,
        server: String,
        #[arg(long, default_value = "/")]
        root: String,
        #[arg(required = true)]
        files: Vec<String>,
        #[arg(long)]
        api_key: Option<String>,
    },
    DownloadUrl {
        provider: String,
        server: String,
        file: String,
        #[arg(long)]
        api_key: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BackupsAction {
    List {
        provider: String,
        server: String,
        #[arg(long)]
        api_key: Option<String>,
    },
    Create {
        provider: String,
        server: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        locked: bool,
        #[arg(long)]
        api_key: Option<String>,
    },
    Restore {
        provider: String,
        server: String,
        backup_uuid: String,
        #[arg(long)]
        truncate: bool,
        #[arg(long)]
        api_key: Option<String>,
    },
    Delete {
        provider: String,
        server: String,
        backup_uuid: String,
        #[arg(long)]
        api_key: Option<String>,
    },
    DownloadUrl {
        provider: String,
        server: String,
        backup_uuid: String,
        #[arg(long)]
        api_key: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum CliProviderKind {
    Pterodactyl,
    Bookmark,
}

impl From<CliProviderKind> for ProviderKind {
    fn from(k: CliProviderKind) -> Self {
        match k {
            CliProviderKind::Pterodactyl => Self::Pterodactyl,
            CliProviderKind::Bookmark => Self::Bookmark,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum CliPowerSignal {
    Start,
    Stop,
    Restart,
    Kill,
}

impl From<CliPowerSignal> for PowerSignal {
    fn from(s: CliPowerSignal) -> Self {
        match s {
            CliPowerSignal::Start => Self::Start,
            CliPowerSignal::Stop => Self::Stop,
            CliPowerSignal::Restart => Self::Restart,
            CliPowerSignal::Kill => Self::Kill,
        }
    }
}

fn load_client(
    paths: &AppPaths,
    provider_query: &str,
    api_key_override: Option<&str>,
) -> Result<(ServerProviderConfig, PterodactylClient)> {
    let store = ServerProviderStore::load(&paths.server_providers_file())?;
    let cfg = store
        .resolve(provider_query)
        .cloned()
        .with_context(|| format!("Server provider '{provider_query}' not found"))?;
    if !cfg.kind.supports_api() {
        bail!(
            "Provider '{}' is a browser bookmark without API access. Use `mub server provider open \"{}\"` instead.",
            cfg.name,
            cfg.name
        );
    }
    let key = cfg.resolve_api_key(api_key_override).with_context(|| {
        format!(
            "No API key configured for '{}'. Pass --api-key, set MUB_PTERODACTYL_API_KEY, or save a key in the GUI.",
            cfg.name
        )
    })?;
    let client = PterodactylClient::new(&cfg.panel_url, key)?;
    Ok((cfg, client))
}

pub async fn handle_server(action: ServerAction, paths: &AppPaths) -> Result<()> {
    match action {
        ServerAction::Provider { action } => match action {
            ProviderAction::List => {
                let store = ServerProviderStore::load(&paths.server_providers_file())?;
                if store.providers.is_empty() {
                    println!("No server providers configured.");
                    return Ok(());
                }
                for s in store.summaries() {
                    let key_flag = if s.kind.supports_api() {
                        if s.has_saved_api_key {
                            "key:saved"
                        } else {
                            "key:none"
                        }
                    } else {
                        "bookmark"
                    };
                    println!(
                        "{}  [{}]  {}  ({})  id={}",
                        s.name,
                        s.kind.label(),
                        s.panel_url,
                        key_flag,
                        s.id
                    );
                }
            }
            ProviderAction::Add {
                name,
                kind,
                url,
                api_key,
                no_save_key,
                notes,
            } => {
                let mut store = ServerProviderStore::load(&paths.server_providers_file())?;
                let cfg = ServerProviderConfig::new(
                    name,
                    kind.into(),
                    url,
                    !no_save_key,
                    api_key,
                    notes,
                )?;
                println!(
                    "Saved provider '{}' ({}) -> {}",
                    cfg.name,
                    cfg.kind.label(),
                    cfg.panel_url
                );
                store.upsert(cfg);
                store.save(&paths.server_providers_file())?;
            }
            ProviderAction::Remove { provider } => {
                let mut store = ServerProviderStore::load(&paths.server_providers_file())?;
                let removed = store
                    .remove(&provider)
                    .with_context(|| format!("Server provider '{provider}' not found"))?;
                store.save(&paths.server_providers_file())?;
                println!("Removed provider '{}'.", removed.name);
            }
            ProviderAction::Open { provider, server } => {
                let store = ServerProviderStore::load(&paths.server_providers_file())?;
                let cfg = store
                    .resolve(&provider)
                    .with_context(|| format!("Server provider '{provider}' not found"))?;
                let url = cfg.browser_url(server.as_deref());
                open_url_in_browser(&url)?;
                println!("Opened {url}");
            }
        },
        ServerAction::List { provider, api_key } => {
            let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
            let servers = client.list_servers().await?;
            if servers.is_empty() {
                println!("No servers found.");
                return Ok(());
            }
            for s in servers {
                let addr = s.address.as_deref().unwrap_or("-");
                println!(
                    "{}  {}  addr={}  ram={}MB  disk={}MB  node={}",
                    s.identifier, s.name, addr, s.limits.memory_mb, s.limits.disk_mb, s.node
                );
            }
        }
        ServerAction::Status {
            provider,
            server,
            api_key,
        } => {
            let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
            let r = client.get_resources(&server).await?;
            println!(
                "state={}  cpu={:.1}%  mem={:.1}MB  disk={:.1}MB  rx={:.1}MB  tx={:.1}MB  uptime={}s",
                r.state.label(),
                r.cpu_absolute,
                r.memory_bytes as f64 / (1024.0 * 1024.0),
                r.disk_bytes as f64 / (1024.0 * 1024.0),
                r.network_rx_bytes as f64 / (1024.0 * 1024.0),
                r.network_tx_bytes as f64 / (1024.0 * 1024.0),
                r.uptime_ms / 1000
            );
        }
        ServerAction::Power {
            provider,
            server,
            signal,
            api_key,
        } => {
            let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
            let sig: PowerSignal = signal.into();
            client.send_power(&server, sig).await?;
            println!("Sent power signal '{}' to {server}.", sig.as_str());
        }
        ServerAction::Cmd {
            provider,
            server,
            command,
            api_key,
        } => {
            let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
            let cmd = command.join(" ");
            client.send_command(&server, &cmd).await?;
            println!("Sent command to {server}: {cmd}");
        }
        ServerAction::Files { action } => match action {
            FilesAction::List {
                provider,
                server,
                directory,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                for e in client.list_files(&server, &directory).await? {
                    let kind = if e.is_file { "FILE" } else { "DIR " };
                    println!("{kind}  {:>10}  {}", e.size, e.name);
                }
            }
            FilesAction::Read {
                provider,
                server,
                file,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                print!("{}", client.read_file(&server, &file).await?);
            }
            FilesAction::Write {
                provider,
                server,
                file,
                content,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                client.write_file(&server, &file, &content).await?;
                println!("Wrote {file}.");
            }
            FilesAction::Mkdir {
                provider,
                server,
                root,
                name,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                client.create_folder(&server, &root, &name).await?;
                println!("Created folder {name} in {root}.");
            }
            FilesAction::Delete {
                provider,
                server,
                root,
                files,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                client.delete_files(&server, &root, &files).await?;
                println!("Deleted {} item(s) from {root}.", files.len());
            }
            FilesAction::DownloadUrl {
                provider,
                server,
                file,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                println!("{}", client.file_download_url(&server, &file).await?);
            }
        },
        ServerAction::Backups { action } => match action {
            BackupsAction::List {
                provider,
                server,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                for b in client.list_backups(&server).await? {
                    let status = if b.is_successful { "OK" } else { "PENDING" };
                    println!(
                        "{}  {}  {}  {:.1}MB  locked={}",
                        b.uuid,
                        status,
                        b.name,
                        b.bytes as f64 / (1024.0 * 1024.0),
                        b.is_locked
                    );
                }
            }
            BackupsAction::Create {
                provider,
                server,
                name,
                locked,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                let b = client
                    .create_backup(&server, name.as_deref(), locked)
                    .await?;
                println!("Started backup {} ({}).", b.uuid, b.name);
            }
            BackupsAction::Restore {
                provider,
                server,
                backup_uuid,
                truncate,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                client
                    .restore_backup(&server, &backup_uuid, truncate)
                    .await?;
                println!("Restore requested for backup {backup_uuid}.");
            }
            BackupsAction::Delete {
                provider,
                server,
                backup_uuid,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                client.delete_backup(&server, &backup_uuid).await?;
                println!("Deleted backup {backup_uuid}.");
            }
            BackupsAction::DownloadUrl {
                provider,
                server,
                backup_uuid,
                api_key,
            } => {
                let (_cfg, client) = load_client(paths, &provider, api_key.as_deref())?;
                println!(
                    "{}",
                    client.backup_download_url(&server, &backup_uuid).await?
                );
            }
        },
    }
    Ok(())
}
