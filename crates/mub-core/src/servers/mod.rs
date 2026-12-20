pub mod pterodactyl;
pub mod store;

pub use pterodactyl::{PterodactylClient, strip_ansi_codes};
pub use store::{
    ProviderKind, ServerProviderConfig, ServerProviderStore, ServerProviderSummary,
    normalize_panel_url,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Power action sent to a remote Minecraft server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSignal {
    Start,
    Stop,
    Restart,
    Kill,
}

impl PowerSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Kill => "kill",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::Restart => "Restart",
            Self::Kill => "Kill",
        }
    }
}

/// Current lifecycle state of a remote server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    Running,
    Starting,
    Stopping,
    Offline,
    #[default]
    Unknown,
}

impl ServerState {
    pub fn from_api_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "running" | "online" => Self::Running,
            "starting" => Self::Starting,
            "stopping" => Self::Stopping,
            "offline" | "stopped" => Self::Offline,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "RUNNING",
            Self::Starting => "STARTING",
            Self::Stopping => "STOPPING",
            Self::Offline => "OFFLINE",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Resource limits configured on a remote server.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerLimits {
    pub memory_mb: u64,
    pub swap_mb: i64,
    pub disk_mb: u64,
    pub cpu_percent: u64,
}

/// Summary of a remote server returned by a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteServerSummary {
    pub identifier: String,
    pub uuid: String,
    pub name: String,
    pub description: String,
    pub node: String,
    pub is_suspended: bool,
    pub limits: ServerLimits,
    pub address: Option<String>,
}

/// Live resource usage snapshot for a remote server.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerResources {
    pub state: ServerState,
    pub is_suspended: bool,
    pub uptime_ms: u64,
    pub memory_bytes: u64,
    pub cpu_absolute: f64,
    pub disk_bytes: u64,
    pub network_rx_bytes: u64,
    pub network_tx_bytes: u64,
}

/// Remote file or directory entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteFileEntry {
    pub name: String,
    pub mode: String,
    pub size: u64,
    pub is_file: bool,
    pub is_symlink: bool,
    pub mimetype: String,
    pub created_at: Option<DateTime<Utc>>,
    pub modified_at: Option<DateTime<Utc>>,
}

/// Remote server backup record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteBackup {
    pub uuid: String,
    pub name: String,
    pub checksum: Option<String>,
    pub bytes: u64,
    pub is_successful: bool,
    pub is_locked: bool,
    pub created_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Events emitted by a live console WebSocket stream.
#[derive(Debug, Clone)]
pub enum ConsoleEvent {
    Connected,
    Output(String),
    Status(ServerState),
    Stats(ServerResources),
    Error(String),
    Disconnected,
}

/// Extensible backend trait for Minecraft server hosting providers.
#[allow(async_fn_in_trait)]
pub trait ServerProvider: Send + Sync {
    async fn list_servers(&self) -> Result<Vec<RemoteServerSummary>>;
    async fn get_resources(&self, server_id: &str) -> Result<ServerResources>;
    async fn send_power(&self, server_id: &str, signal: PowerSignal) -> Result<()>;
    async fn send_command(&self, server_id: &str, command: &str) -> Result<()>;
    async fn list_files(&self, server_id: &str, directory: &str) -> Result<Vec<RemoteFileEntry>>;
    async fn read_file(&self, server_id: &str, file_path: &str) -> Result<String>;
    async fn write_file(&self, server_id: &str, file_path: &str, contents: &str) -> Result<()>;
    async fn create_folder(&self, server_id: &str, root: &str, name: &str) -> Result<()>;
    async fn delete_files(&self, server_id: &str, root: &str, files: &[String]) -> Result<()>;
    async fn list_backups(&self, server_id: &str) -> Result<Vec<RemoteBackup>>;
    async fn create_backup(
        &self,
        server_id: &str,
        name: Option<&str>,
        is_locked: bool,
    ) -> Result<RemoteBackup>;
    async fn backup_download_url(&self, server_id: &str, backup_uuid: &str) -> Result<String>;
    async fn restore_backup(
        &self,
        server_id: &str,
        backup_uuid: &str,
        truncate: bool,
    ) -> Result<()>;
    async fn delete_backup(&self, server_id: &str, backup_uuid: &str) -> Result<()>;
}

/// Join a remote POSIX path cleanly (always `/` separated, leading `/`).
pub fn join_panel_path(dir: &str, name: &str) -> String {
    let base = dir.trim_end_matches('/');
    let leaf = name.trim_start_matches('/');
    if base.is_empty() || base == "/" {
        format!("/{leaf}")
    } else {
        format!("{base}/{leaf}")
    }
}

/// Parent directory of a remote POSIX path.
pub fn parent_panel_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    match trimmed.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((parent, _)) => parent.to_string(),
        None => "/".to_string(),
    }
}
