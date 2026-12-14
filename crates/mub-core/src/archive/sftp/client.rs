use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use russh::Disconnect;
use russh::client::{self, AuthResult};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh_sftp::client::SftpSession;
use russh_sftp::client::fs::{File, Metadata};
use tokio::sync::Mutex as AsyncMutex;

use crate::error::{MubError, Result};

use super::store::{KnownHostEntry, SftpKnownHostsStore};

/// Credentials used to authenticate an SFTP session.
#[derive(Debug, Clone)]
pub enum SftpCredentials {
    Password(String),
    KeyFile {
        path: PathBuf,
        passphrase: Option<String>,
    },
}

/// SSH host key verification policy for `SftpClient::connect`.
#[derive(Debug, Clone)]
pub enum HostKeyPolicy {
    /// Verify against `<MUB_HOME>/sftp_known_hosts.json`. Unknown or mismatched keys return
    /// `MubError::SftpHostKeyUnknown` / `MubError::SftpHostKeyMismatch`.
    CheckKnownHosts(SftpKnownHostsStore),
    /// Accept a specific expected `SHA256:...` fingerprint (e.g. after user confirms TOFU prompt).
    TrustFingerprint(String),
    /// Accept any host key without verification (CLI `--trust-host-key`).
    AcceptAny,
}

/// Remote directory entry returned by [`SftpClient::list_dir`].
#[derive(Debug, Clone)]
pub struct SftpEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified: Option<i64>,
}

/// Join a POSIX remote base path and child name cleanly without duplicate slashes.
pub fn join_remote_path(base: &str, name: &str) -> String {
    let clean_name = name.trim_start_matches('/');
    if clean_name.is_empty() {
        return if base.is_empty() {
            "/".to_string()
        } else {
            base.to_string()
        };
    }
    if base.is_empty() || base == "/" {
        format!("/{clean_name}")
    } else {
        format!("{}/{clean_name}", base.trim_end_matches('/'))
    }
}

/// Parent directory of a POSIX remote path.
pub fn parent_remote_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

struct ClientHandler {
    host: String,
    port: u16,
    policy: HostKeyPolicy,
    rejection: Arc<Mutex<Option<MubError>>>,
    observed_host_key: Arc<Mutex<Option<KnownHostEntry>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let pub_key = server_public_key.public_key();
        let algorithm = pub_key.algorithm().to_string();
        let fingerprint = pub_key.fingerprint(HashAlg::Sha256).to_string();

        let entry = KnownHostEntry {
            host: self.host.clone(),
            port: self.port,
            algorithm: algorithm.clone(),
            fingerprint: fingerprint.clone(),
            first_seen_at: Utc::now(),
        };
        if let Ok(mut slot) = self.observed_host_key.lock() {
            *slot = Some(entry);
        }

        let decision = match &self.policy {
            HostKeyPolicy::AcceptAny => Ok(()),
            HostKeyPolicy::TrustFingerprint(expected) => {
                if expected.trim() == fingerprint {
                    Ok(())
                } else {
                    Err(MubError::SftpHostKeyMismatch {
                        host: self.host.clone(),
                        port: self.port,
                        algorithm,
                        expected_fingerprint: expected.clone(),
                        actual_fingerprint: fingerprint,
                    })
                }
            }
            HostKeyPolicy::CheckKnownHosts(store) => match store.lookup(&self.host, self.port) {
                None => Err(MubError::SftpHostKeyUnknown {
                    host: self.host.clone(),
                    port: self.port,
                    algorithm,
                    fingerprint,
                }),
                Some(known) if known.fingerprint == fingerprint => Ok(()),
                Some(known) => Err(MubError::SftpHostKeyMismatch {
                    host: self.host.clone(),
                    port: self.port,
                    algorithm,
                    expected_fingerprint: known.fingerprint.clone(),
                    actual_fingerprint: fingerprint,
                }),
            },
        };

        match decision {
            Ok(()) => Ok(true),
            Err(err) => {
                if let Ok(mut slot) = self.rejection.lock() {
                    *slot = Some(err);
                }
                Ok(false)
            }
        }
    }
}

/// Active SSH/SFTP client session.
pub struct SftpClient {
    host: String,
    port: u16,
    username: String,
    host_key: KnownHostEntry,
    ssh_handle: AsyncMutex<Option<client::Handle<ClientHandler>>>,
    sftp: Arc<SftpSession>,
}

impl SftpClient {
    /// Connect to an SFTP server, verify its host key according to `policy`, authenticate,
    /// and initialize the SFTP subsystem.
    pub async fn connect(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        credentials: SftpCredentials,
        policy: HostKeyPolicy,
    ) -> Result<Self> {
        let host = host.into().trim().to_string();
        let port = if port == 0 { 22 } else { port };
        let username = username.into().trim().to_string();

        if host.is_empty() {
            return Err(MubError::Sftp("Host cannot be empty.".into()));
        }
        if username.is_empty() {
            return Err(MubError::Sftp("Username cannot be empty.".into()));
        }

        let rejection = Arc::new(Mutex::new(None));
        let observed_host_key = Arc::new(Mutex::new(None));

        let handler = ClientHandler {
            host: host.clone(),
            port,
            policy,
            rejection: Arc::clone(&rejection),
            observed_host_key: Arc::clone(&observed_host_key),
        };

        let config = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(300)),
            keepalive_interval: Some(Duration::from_secs(15)),
            keepalive_max: 3,
            nodelay: true,
            ..Default::default()
        });

        let connect_fut = client::connect(config, (host.as_str(), port), handler);
        let mut handle = match tokio::time::timeout(Duration::from_secs(20), connect_fut).await {
            Ok(Ok(h)) => h,
            Ok(Err(err)) => {
                if let Some(host_err) = rejection.lock().ok().and_then(|mut g| g.take()) {
                    return Err(host_err);
                }
                return Err(MubError::Sftp(format!(
                    "SSH connection to {host}:{port} failed: {err}"
                )));
            }
            Err(_) => {
                return Err(MubError::Sftp(format!(
                    "Timed out connecting to {host}:{port}"
                )));
            }
        };

        let host_key = observed_host_key
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| KnownHostEntry {
                host: host.clone(),
                port,
                algorithm: "unknown".into(),
                fingerprint: String::new(),
                first_seen_at: Utc::now(),
            });

        let auth_res = match credentials {
            SftpCredentials::Password(password) => handle
                .authenticate_password(username.as_str(), password)
                .await
                .map_err(|e| MubError::Sftp(format!("Password authentication error: {e}")))?,
            SftpCredentials::KeyFile { path, passphrase } => {
                let pass = passphrase.as_deref().filter(|s| !s.is_empty());
                let key = load_secret_key(&path, pass).map_err(|e| {
                    MubError::Sftp(format!(
                        "Failed to load SSH private key {}: {e}",
                        path.display()
                    ))
                })?;
                let rsa_hash = handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
                handle
                    .authenticate_publickey(username.as_str(), key_with_alg)
                    .await
                    .map_err(|e| MubError::Sftp(format!("Public key authentication error: {e}")))?
            }
        };

        match auth_res {
            AuthResult::Success => {}
            AuthResult::Failure {
                remaining_methods, ..
            } => {
                let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
                return Err(MubError::Auth(format!(
                    "SSH authentication failed for '{username}@{host}:{port}' (server allows: {remaining_methods:?})"
                )));
            }
        }

        let channel = handle
            .channel_open_session()
            .await
            .map_err(|e| MubError::Sftp(format!("Failed to open SSH session channel: {e}")))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| MubError::Sftp(format!("Failed to start SFTP subsystem: {e}")))?;

        let sftp = SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| MubError::Sftp(format!("Failed to initialize SFTP session: {e}")))?;
        sftp.set_timeout(30);

        Ok(Self {
            host,
            port,
            username,
            host_key,
            ssh_handle: AsyncMutex::new(Some(handle)),
            sftp: Arc::new(sftp),
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn host_key(&self) -> &KnownHostEntry {
        &self.host_key
    }

    pub fn is_closed(&self) -> bool {
        self.ssh_handle
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(|h| h.is_closed()))
            .unwrap_or(false)
    }

    /// Resolve a remote path (e.g. `.` or `~/world`) to its canonical absolute POSIX path.
    pub async fn canonicalize(&self, path: &str) -> Result<String> {
        let target = if path.trim().is_empty() {
            "."
        } else {
            path.trim()
        };
        self.sftp
            .canonicalize(target)
            .await
            .map_err(|e| MubError::Sftp(format!("canonicalize('{target}') failed: {e}")))
    }

    pub async fn metadata(&self, path: &str) -> Result<Metadata> {
        self.sftp
            .metadata(path)
            .await
            .map_err(|e| MubError::Sftp(format!("stat('{path}') failed: {e}")))
    }

    pub async fn symlink_metadata(&self, path: &str) -> Result<Metadata> {
        self.sftp
            .symlink_metadata(path)
            .await
            .map_err(|e| MubError::Sftp(format!("lstat('{path}') failed: {e}")))
    }

    pub async fn open_read(&self, path: &str) -> Result<File> {
        self.sftp
            .open(path)
            .await
            .map_err(|e| MubError::Sftp(format!("open('{path}') failed: {e}")))
    }

    /// List entries inside `path`, filtering `.` / `..`, resolving symlink targets, and sorting
    /// directories first then case-insensitively by name.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<SftpEntry>> {
        let dir_path = if path.trim().is_empty() {
            "/"
        } else {
            path.trim()
        };
        let rd = self
            .sftp
            .read_dir(dir_path)
            .await
            .map_err(|e| MubError::Sftp(format!("read_dir('{dir_path}') failed: {e}")))?;

        let mut entries = Vec::new();
        for item in rd {
            let name = item.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let full_path = join_remote_path(dir_path, &name);
            let raw_meta = item.metadata();
            let is_symlink = raw_meta.is_symlink();
            let resolved_meta = if is_symlink {
                self.sftp.metadata(&full_path).await.unwrap_or(raw_meta)
            } else {
                raw_meta
            };
            entries.push(SftpEntry {
                name,
                path: full_path,
                is_dir: resolved_meta.is_dir(),
                is_symlink,
                size: resolved_meta.size.unwrap_or(0),
                modified: resolved_meta.mtime.map(|m| m as i64),
            });
        }

        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                })
                .then_with(|| a.name.cmp(&b.name))
        });

        Ok(entries)
    }

    /// Gracefully close the SFTP subsystem and SSH transport.
    pub async fn disconnect(&self) -> Result<()> {
        let _ = self.sftp.close().await;
        if let Some(handle) = self.ssh_handle.lock().await.take() {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
        }
        Ok(())
    }
}
