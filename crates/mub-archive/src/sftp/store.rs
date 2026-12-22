use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use mub_base::error::Result;
use mub_base::fs_util;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SftpAuthKind {
    #[default]
    Password,
    KeyFile,
}

impl SftpAuthKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Password => "Password",
            Self::KeyFile => "SSH Key",
        }
    }
}

/// Saved SFTP server connection profile (`sftp_servers.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SftpServerConfig {
    pub id: String,
    pub name: String,
    pub host: String,
    #[serde(default = "default_sftp_port")]
    pub port: u16,
    pub username: String,
    #[serde(default)]
    pub auth_kind: SftpAuthKind,
    #[serde(default)]
    pub remember_password: bool,
    #[serde(default)]
    pub saved_password: Option<String>,
    #[serde(default)]
    pub key_path: Option<PathBuf>,
    #[serde(default = "default_remote_path")]
    pub default_remote_path: String,
    pub created_at: DateTime<Utc>,
}

fn default_sftp_port() -> u16 {
    22
}

fn default_remote_path() -> String {
    "/".to_string()
}

pub fn normalize_sftp_host_and_port(raw_host: &str, port: u16) -> (String, u16) {
    let trimmed = raw_host.trim();
    let mut had_scheme = false;
    let rest = if let Some(r) = trimmed
        .strip_prefix("sftp://")
        .or_else(|| trimmed.strip_prefix("SFTP://"))
        .or_else(|| trimmed.strip_prefix("ssh://"))
        .or_else(|| trimmed.strip_prefix("SSH://"))
        .or_else(|| trimmed.strip_prefix("ftp://"))
        .or_else(|| trimmed.strip_prefix("FTP://"))
    {
        had_scheme = true;
        r
    } else if let Some(idx) = trimmed.find("://") {
        let scheme = &trimmed[..idx];
        if scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        {
            had_scheme = true;
            &trimmed[idx + 3..]
        } else {
            trimmed
        }
    } else {
        trimmed
    };

    // Strip any userinfo@ if pasted like user@host:port
    let after_user = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    // Strip any trailing path
    let authority = after_user.split('/').next().unwrap_or(after_user).trim();

    let (host, parsed_port) = if let Some(inner) = authority.strip_prefix('[') {
        if let Some((h, tail)) = inner.split_once(']') {
            let p = tail
                .strip_prefix(':')
                .and_then(|ps| ps.trim().parse::<u16>().ok())
                .filter(|&p| p > 0);
            (h.trim().to_string(), p)
        } else {
            (authority.to_string(), None)
        }
    } else if let Some((h, p_str)) = authority.rsplit_once(':')
        && !h.contains(':')
        && let Ok(p) = p_str.trim().parse::<u16>()
        && p > 0
    {
        (h.trim().to_string(), Some(p))
    } else {
        (authority.to_string(), None)
    };

    let final_port = match parsed_port {
        Some(p) if had_scheme || port == 0 || port == 22 => p,
        _ => {
            if port == 0 {
                22
            } else {
                port
            }
        }
    };
    (host, final_port)
}

impl SftpServerConfig {
    pub fn new(
        name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        auth_kind: SftpAuthKind,
    ) -> Self {
        let remote = default_remote_path();
        let raw_host = host.into();
        let (norm_host, norm_port) = normalize_sftp_host_and_port(&raw_host, port);
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            host: norm_host,
            port: norm_port,
            username: username.into(),
            auth_kind,
            remember_password: false,
            saved_password: None,
            key_path: None,
            default_remote_path: remote,
            created_at: Utc::now(),
        }
    }

    /// Clear any persisted password if `remember_password` is disabled.
    pub fn normalize(&mut self) {
        self.name = self.name.trim().to_string();
        let (norm_host, norm_port) = normalize_sftp_host_and_port(&self.host, self.port);
        self.host = norm_host;
        self.port = norm_port;
        self.username = self.username.trim().to_string();
        let rp = self.default_remote_path.trim();
        self.default_remote_path = if rp.is_empty() {
            "/".to_string()
        } else {
            rp.to_string()
        };
        if !self.remember_password || self.auth_kind != SftpAuthKind::Password {
            self.saved_password = None;
        }
        if self.auth_kind != SftpAuthKind::KeyFile {
            // Keep key_path if switching tabs in UI? Only clear empty strings.
            if self
                .key_path
                .as_ref()
                .is_some_and(|p| p.as_os_str().is_empty())
            {
                self.key_path = None;
            }
        }
    }
}

/// Collection of saved SFTP server profiles (`sftp_servers.json`).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SftpServerStore {
    #[serde(default)]
    pub servers: Vec<SftpServerConfig>,
}

impl SftpServerStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut normalized = self.clone();
        for s in &mut normalized.servers {
            s.normalize();
        }
        fs_util::atomic_write_json(path, &normalized)
    }

    pub fn get(&self, id: &str) -> Option<&SftpServerConfig> {
        self.servers.iter().find(|s| s.id == id)
    }

    pub fn find_by_name_or_id(&self, query: &str) -> Option<&SftpServerConfig> {
        let q = query.trim();
        self.servers
            .iter()
            .find(|s| s.id == q)
            .or_else(|| self.servers.iter().find(|s| s.name.eq_ignore_ascii_case(q)))
    }

    pub fn upsert(&mut self, mut server: SftpServerConfig) {
        server.normalize();
        if let Some(slot) = self.servers.iter_mut().find(|s| s.id == server.id) {
            *slot = server;
        } else {
            self.servers.push(server);
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.servers.len();
        self.servers.retain(|s| s.id != id);
        self.servers.len() != before
    }
}

/// Trusted SSH host key fingerprint recorded via Trust-On-First-Use (TOFU).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownHostEntry {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
    pub first_seen_at: DateTime<Utc>,
}

/// Persistent TOFU host key store (`sftp_known_hosts.json`).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SftpKnownHostsStore {
    #[serde(default)]
    pub hosts: Vec<KnownHostEntry>,
}

impl SftpKnownHostsStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        fs_util::atomic_write_json(path, self)
    }

    pub fn lookup(&self, host: &str, port: u16) -> Option<&KnownHostEntry> {
        let h = host.trim();
        self.hosts
            .iter()
            .find(|e| e.host.eq_ignore_ascii_case(h) && e.port == port)
    }

    pub fn trust_or_replace(&mut self, entry: KnownHostEntry) {
        if let Some(slot) = self
            .hosts
            .iter_mut()
            .find(|e| e.host.eq_ignore_ascii_case(&entry.host) && e.port == entry.port)
        {
            *slot = entry;
        } else {
            self.hosts.push(entry);
        }
    }

    pub fn remove(&mut self, host: &str, port: u16) -> bool {
        let before = self.hosts.len();
        self.hosts
            .retain(|e| !(e.host.eq_ignore_ascii_case(host.trim()) && e.port == port));
        self.hosts.len() != before
    }
}
