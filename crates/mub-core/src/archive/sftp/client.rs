use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use russh::Disconnect;
use russh::client::{self, AuthResult, DisconnectReason};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh_sftp::client::{Config as SftpConfig, SftpSession};
use russh_sftp::client::fs::{File, Metadata};
use tokio::sync::{Mutex as AsyncMutex, RwLock};

use crate::error::{MubError, Result};

use super::store::{KnownHostEntry, SftpKnownHostsStore, normalize_sftp_host_and_port};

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
    disconnect_reason: Arc<Mutex<Option<String>>>,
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

    async fn channel_eof(
        &mut self,
        _channel: russh::ChannelId,
        _session: &mut client::Session,
    ) -> std::result::Result<(), Self::Error> {
        if let Ok(mut slot) = self.disconnect_reason.lock()
            && slot.is_none()
        {
            *slot = Some("remote closed SFTP channel (EOF)".to_string());
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        _channel: russh::ChannelId,
        _session: &mut client::Session,
    ) -> std::result::Result<(), Self::Error> {
        if let Ok(mut slot) = self.disconnect_reason.lock()
            && slot.is_none()
        {
            *slot = Some("remote closed SFTP channel".to_string());
        }
        Ok(())
    }

    async fn disconnected(
        &mut self,
        reason: DisconnectReason<Self::Error>,
    ) -> std::result::Result<(), Self::Error> {
        match reason {
            DisconnectReason::ReceivedDisconnect(info) => {
                let msg = info.message.trim();
                let desc = if msg.is_empty() {
                    format!("server disconnected ({:?})", info.reason_code)
                } else {
                    format!("server disconnected ({:?}): {msg}", info.reason_code)
                };
                if let Ok(mut slot) = self.disconnect_reason.lock() {
                    *slot = Some(desc);
                }
                Ok(())
            }
            DisconnectReason::Error(err) => {
                if let Ok(mut slot) = self.disconnect_reason.lock() {
                    *slot = Some(format!("SSH transport error: {err}"));
                }
                Err(err)
            }
        }
    }
}

struct SftpConnection {
    generation: u64,
    ssh_handle: Option<client::Handle<ClientHandler>>,
    sftp: Arc<SftpSession>,
    disconnect_reason: Arc<Mutex<Option<String>>>,
}

fn format_sftp_err(
    action: &str,
    err: impl std::fmt::Display,
    disconnect_reason: &Mutex<Option<String>>,
) -> MubError {
    let reason = disconnect_reason.lock().ok().and_then(|g| g.clone());
    match reason {
        Some(r) => MubError::Sftp(format!("{action}: {err} ({r})")),
        None => MubError::Sftp(format!("{action}: {err}")),
    }
}

async fn establish_session(
    host: &str,
    port: u16,
    username: &str,
    credentials: &SftpCredentials,
    policy: &HostKeyPolicy,
) -> Result<(
    client::Handle<ClientHandler>,
    Arc<SftpSession>,
    KnownHostEntry,
    Arc<Mutex<Option<String>>>,
)> {
    let rejection = Arc::new(Mutex::new(None));
    let observed_host_key = Arc::new(Mutex::new(None));
    let disconnect_reason = Arc::new(Mutex::new(None));

    let handler = ClientHandler {
        host: host.to_string(),
        port,
        policy: policy.clone(),
        rejection: Arc::clone(&rejection),
        observed_host_key: Arc::clone(&observed_host_key),
        disconnect_reason: Arc::clone(&disconnect_reason),
    };

    let config = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(300)),
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 5,
        window_size: 8 * 1024 * 1024,
        nodelay: true,
        ..Default::default()
    });

    let connect_fut = client::connect(config, (host, port), handler);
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
            host: host.to_string(),
            port,
            algorithm: "unknown".into(),
            fingerprint: String::new(),
            first_seen_at: Utc::now(),
        });

    let auth_res = match credentials {
        SftpCredentials::Password(password) => handle
            .authenticate_password(username, password)
            .await
            .map_err(|e| MubError::Sftp(format!("Password authentication error: {e}")))?,
        SftpCredentials::KeyFile { path, passphrase } => {
            let pass = passphrase.as_deref().filter(|s| !s.is_empty());
            let key = load_secret_key(path, pass).map_err(|e| {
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
                .authenticate_publickey(username, key_with_alg)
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

    let sftp_cfg = SftpConfig {
        max_packet_len: 262_144,
        max_concurrent_reads: 8,
        request_timeout_secs: 60,
        ..Default::default()
    };
    let sftp = SftpSession::new_with_config(channel.into_stream(), sftp_cfg)
        .await
        .map_err(|e| MubError::Sftp(format!("Failed to initialize SFTP session: {e}")))?;

    Ok((handle, Arc::new(sftp), host_key, disconnect_reason))
}

/// Active SSH/SFTP client session.
pub struct SftpClient {
    host: String,
    port: u16,
    username: String,
    host_key: KnownHostEntry,
    credentials: SftpCredentials,
    reconnect_policy: HostKeyPolicy,
    conn: RwLock<SftpConnection>,
    reconnect_lock: AsyncMutex<()>,
    explicitly_disconnected: AtomicBool,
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
        let host_raw = host.into();
        let (host, port) = normalize_sftp_host_and_port(&host_raw, port);
        let username = username.into().trim().to_string();

        if host.is_empty() {
            return Err(MubError::Sftp("Host cannot be empty.".into()));
        }
        if username.is_empty() {
            return Err(MubError::Sftp("Username cannot be empty.".into()));
        }

        let (handle, sftp, host_key, disconnect_reason) =
            establish_session(&host, port, &username, &credentials, &policy).await?;

        let reconnect_policy = match &policy {
            HostKeyPolicy::AcceptAny => HostKeyPolicy::AcceptAny,
            _ if !host_key.fingerprint.is_empty() => {
                HostKeyPolicy::TrustFingerprint(host_key.fingerprint.clone())
            }
            _ => policy,
        };

        Ok(Self {
            host,
            port,
            username,
            host_key,
            credentials,
            reconnect_policy,
            conn: RwLock::new(SftpConnection {
                generation: 1,
                ssh_handle: Some(handle),
                sftp,
                disconnect_reason,
            }),
            reconnect_lock: AsyncMutex::new(()),
            explicitly_disconnected: AtomicBool::new(false),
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

    async fn current_sftp(&self) -> (Arc<SftpSession>, u64, Arc<Mutex<Option<String>>>) {
        let guard = self.conn.read().await;
        (
            Arc::clone(&guard.sftp),
            guard.generation,
            Arc::clone(&guard.disconnect_reason),
        )
    }

    pub async fn session_generation(&self) -> u64 {
        self.conn.read().await.generation
    }

    pub async fn last_disconnect_reason(&self) -> Option<String> {
        let reason_lock = {
            let guard = self.conn.read().await;
            Arc::clone(&guard.disconnect_reason)
        };
        let reason = reason_lock.lock().ok().and_then(|g| g.clone());
        reason
    }

    /// Re-establish the SSH/SFTP session if no other caller has already rotated past `failed_generation`.
    pub async fn reconnect_if_stale(&self, failed_generation: u64) -> Result<u64> {
        if self.explicitly_disconnected.load(Ordering::Relaxed) {
            return Err(MubError::Sftp("SFTP client was disconnected.".into()));
        }

        let _guard = self.reconnect_lock.lock().await;
        if self.explicitly_disconnected.load(Ordering::Relaxed) {
            return Err(MubError::Sftp("SFTP client was disconnected.".into()));
        }

        let cur_gen = self.conn.read().await.generation;
        if cur_gen > failed_generation {
            return Ok(cur_gen);
        }

        let (old_handle, old_sftp) = {
            let mut w = self.conn.write().await;
            (w.ssh_handle.take(), Arc::clone(&w.sftp))
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), async move {
            let _ = old_sftp.close().await;
            if let Some(h) = old_handle {
                let _ = h.disconnect(Disconnect::ByApplication, "", "en").await;
            }
        })
        .await;

        let (new_handle, new_sftp, _host_key, new_reason) = establish_session(
            &self.host,
            self.port,
            &self.username,
            &self.credentials,
            &self.reconnect_policy,
        )
        .await?;

        let mut w = self.conn.write().await;
        w.generation = w.generation.saturating_add(1);
        w.ssh_handle = Some(new_handle);
        w.sftp = new_sftp;
        w.disconnect_reason = new_reason;
        Ok(w.generation)
    }

    pub fn is_closed(&self) -> bool {
        if self.explicitly_disconnected.load(Ordering::Relaxed) {
            return true;
        }
        self.conn
            .try_read()
            .map(|g| {
                g.ssh_handle.as_ref().is_none_or(|h| h.is_closed())
                    || g.disconnect_reason
                        .lock()
                        .ok()
                        .is_some_and(|r| r.is_some())
            })
            .unwrap_or(false)
    }

    /// Resolve a remote path (e.g. `.` or `~/world`) to its canonical absolute POSIX path.
    pub async fn canonicalize(&self, path: &str) -> Result<String> {
        let target = if path.trim().is_empty() {
            "."
        } else {
            path.trim()
        };
        let (sftp, _, reason) = self.current_sftp().await;
        sftp.canonicalize(target)
            .await
            .map_err(|e| format_sftp_err(&format!("canonicalize('{target}') failed"), e, &reason))
    }

    pub async fn metadata(&self, path: &str) -> Result<Metadata> {
        let (sftp, _, reason) = self.current_sftp().await;
        sftp.metadata(path)
            .await
            .map_err(|e| format_sftp_err(&format!("stat('{path}') failed"), e, &reason))
    }

    pub async fn symlink_metadata(&self, path: &str) -> Result<Metadata> {
        let (sftp, _, reason) = self.current_sftp().await;
        sftp.symlink_metadata(path)
            .await
            .map_err(|e| format_sftp_err(&format!("lstat('{path}') failed"), e, &reason))
    }

    pub async fn open_read_with_gen(&self, path: &str) -> Result<(File, u64)> {
        let (sftp, session_gen, reason) = self.current_sftp().await;
        let file = sftp
            .open(path)
            .await
            .map_err(|e| format_sftp_err(&format!("open('{path}') failed"), e, &reason))?;
        Ok((file, session_gen))
    }

    pub async fn open_read(&self, path: &str) -> Result<File> {
        let (file, _) = self.open_read_with_gen(path).await?;
        Ok(file)
    }

    /// List entries inside `path`, filtering `.` / `..`, resolving symlink targets, and sorting
    /// directories first then case-insensitively by name.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<SftpEntry>> {
        let dir_path = if path.trim().is_empty() {
            "/"
        } else {
            path.trim()
        };
        let (sftp, _, reason) = self.current_sftp().await;
        let rd = sftp
            .read_dir(dir_path)
            .await
            .map_err(|e| format_sftp_err(&format!("read_dir('{dir_path}') failed"), e, &reason))?;

        let mut raw_entries = Vec::new();
        let mut symlink_indices = Vec::new();
        for item in rd {
            let name = item.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let full_path = join_remote_path(dir_path, &name);
            let raw_meta = item.metadata();
            let is_symlink = raw_meta.is_symlink();
            if is_symlink {
                symlink_indices.push(raw_entries.len());
            }
            raw_entries.push((name, full_path, raw_meta, is_symlink));
        }

        // Resolve symlink targets concurrently (bounded) instead of sequentially awaiting one RTT per link.
        if !symlink_indices.is_empty() {
            use futures_util::stream::{self, StreamExt};
            let targets: Vec<(usize, String)> = symlink_indices
                .into_iter()
                .map(|idx| (idx, raw_entries[idx].1.clone()))
                .collect();
            let resolved: Vec<(usize, Option<Metadata>)> = stream::iter(targets)
                .map(|(idx, full_path)| {
                    let sftp = Arc::clone(&sftp);
                    async move {
                        let meta = sftp.metadata(&full_path).await.ok();
                        (idx, meta)
                    }
                })
                .buffer_unordered(16)
                .collect()
                .await;

            for (idx, meta_opt) in resolved {
                if let Some(meta) = meta_opt {
                    raw_entries[idx].2 = meta;
                }
            }
        }

        let mut entries: Vec<SftpEntry> = raw_entries
            .into_iter()
            .map(|(name, path, meta, is_symlink)| SftpEntry {
                name,
                path,
                is_dir: meta.is_dir(),
                is_symlink,
                size: meta.size.unwrap_or(0),
                modified: meta.mtime.map(|m| m as i64),
            })
            .collect();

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
        self.explicitly_disconnected.store(true, Ordering::Relaxed);
        let (handle, sftp) = {
            let mut guard = self.conn.write().await;
            (guard.ssh_handle.take(), Arc::clone(&guard.sftp))
        };
        let _ = sftp.close().await;
        if let Some(handle) = handle {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
        }
        Ok(())
    }
}
