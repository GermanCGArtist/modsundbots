use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Semaphore, mpsc};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{MubError, Result};

pub type SohoBackupMode = soho::BackupMode;
pub type SohoIndexReport = soho::IndexReport;
pub type SohoVerifyReport = soho::VerifyReport;

/// Storage backend engine for a World Archive repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveEngine {
    #[default]
    Restic,
    Soho,
}

impl ArchiveEngine {
    pub fn label(self) -> &'static str {
        match self {
            Self::Restic => "Restic",
            Self::Soho => "Soho",
        }
    }
}

/// Configuration for a single named world-archive repository (Soho or Restic).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveRepoConfig {
    pub id: String,
    pub name: String,
    pub project_tag: String,
    #[serde(default)]
    pub engine: ArchiveEngine,
    #[serde(default)]
    pub soho_mode: SohoBackupMode,
    #[serde(default = "default_true")]
    pub soho_auto_index: bool,
    #[serde(default)]
    pub local_repo_path: Option<PathBuf>,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub rclone_remote: Option<String>,
    #[serde(default = "default_true")]
    pub upload_after_archive: bool,
    #[serde(default)]
    pub staging_dir: Option<PathBuf>,
    #[serde(default = "default_min_free_gb")]
    pub min_free_gb: f64,
    /// Optional linked existing source folder (e.g. `D:\mc_world_archive\...\worlds`) for 1-click re-scan.
    #[serde(default)]
    pub source_world_folder: Option<PathBuf>,
    /// Unzip concurrency: `0` = Auto (2 if staging has >50 GB free, else 1), or `1..=4` manual.
    #[serde(default)]
    pub unzip_workers: u8,
    pub created_at: DateTime<Utc>,
}

fn default_true() -> bool {
    true
}

fn default_min_free_gb() -> f64 {
    50.0
}

impl ArchiveRepoConfig {
    pub fn new(
        name: impl Into<String>,
        project_tag: impl Into<String>,
        local_repo_path: Option<PathBuf>,
        password: impl Into<String>,
        rclone_remote: Option<String>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            project_tag: project_tag.into(),
            engine: ArchiveEngine::Restic,
            soho_mode: SohoBackupMode::Zstd,
            soho_auto_index: true,
            local_repo_path,
            password: password.into(),
            rclone_remote: rclone_remote.and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() { None } else { Some(t) }
            }),
            upload_after_archive: true,
            staging_dir: None,
            min_free_gb: 50.0,
            source_world_folder: None,
            unzip_workers: 0,
            created_at: Utc::now(),
        }
    }

    pub fn new_soho(
        name: impl Into<String>,
        project_tag: impl Into<String>,
        local_repo_path: Option<PathBuf>,
        soho_mode: SohoBackupMode,
        rclone_remote: Option<String>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            project_tag: project_tag.into(),
            engine: ArchiveEngine::Soho,
            soho_mode,
            soho_auto_index: true,
            local_repo_path,
            password: String::new(),
            rclone_remote: rclone_remote.and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() { None } else { Some(t) }
            }),
            upload_after_archive: true,
            staging_dir: None,
            min_free_gb: 2.0,
            source_world_folder: None,
            unzip_workers: 0,
            created_at: Utc::now(),
        }
    }

    pub fn effective_staging_dir(&self, default_staging: &Path) -> PathBuf {
        self.staging_dir
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .unwrap_or_else(|| default_staging.to_path_buf())
    }

    pub fn target_for(&self, source: RepoSource) -> Result<String> {
        match source {
            RepoSource::Local => self
                .local_repo_path
                .as_ref()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().to_string())
                .ok_or_else(|| {
                    MubError::Launch("No local repository path configured for this archive.".into())
                }),
            RepoSource::GoogleDrive => self
                .rclone_remote
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(normalize_rclone_repo_target)
                .ok_or_else(|| {
                    MubError::Launch(
                        "No Google Drive rclone remote configured for this archive.".into(),
                    )
                }),
        }
    }

    pub fn has_local(&self) -> bool {
        self.local_repo_path
            .as_ref()
            .is_some_and(|p| !p.as_os_str().is_empty())
    }

    pub fn has_remote(&self) -> bool {
        self.rclone_remote
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }
}

/// Persistent collection of configured Archive Repositories (`archives.json`).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ArchiveRepoStore {
    #[serde(default)]
    pub repos: Vec<ArchiveRepoConfig>,
}

impl ArchiveRepoStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&ArchiveRepoConfig> {
        self.repos.iter().find(|r| r.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut ArchiveRepoConfig> {
        self.repos.iter_mut().find(|r| r.id == id)
    }

    pub fn upsert(&mut self, repo: ArchiveRepoConfig) {
        if let Some(slot) = self.repos.iter_mut().find(|r| r.id == repo.id) {
            *slot = repo;
        } else {
            self.repos.push(repo);
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.repos.len();
        self.repos.retain(|r| r.id != id);
        self.repos.len() != before
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoSource {
    Local,
    GoogleDrive,
}

#[derive(Debug, Clone, Default)]
pub struct ToolHealth {
    pub restic_version: Option<String>,
    pub rclone_version: Option<String>,
    pub rclone_remotes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveItemMode {
    Standard,
    MultiZip,
    RendersOrExtrasOnly,
    EmptySkip,
}

impl ArchiveItemMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "WORLD",
            Self::MultiZip => "MULTI-ZIP",
            Self::RendersOrExtrasOnly => "RENDERS",
            Self::EmptySkip => "EMPTY",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveQueueItem {
    pub id: String,
    pub label: String,
    pub source_dir: PathBuf,
    pub mode: ArchiveItemMode,
    pub primary_zip: Option<PathBuf>,
    pub secondary_world_zips: Vec<PathBuf>,
    pub non_world_zips: Vec<PathBuf>,
    pub fallback_world_dir: Option<PathBuf>,
    pub renders: Vec<PathBuf>,
    pub other_files: Vec<PathBuf>,
    pub total_source_bytes: u64,
    pub already_in_repo: bool,
    pub selected: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ArchiveSnapshot {
    pub id: String,
    pub short_id: String,
    pub time: String,
    pub day_tag: Option<String>,
    pub project_tag: Option<String>,
    pub tags: Vec<String>,
    pub hostname: String,
}

impl ArchiveSnapshot {
    pub fn display_label(&self) -> &str {
        self.day_tag.as_deref().unwrap_or(&self.short_id)
    }
}

#[derive(Debug, Clone)]
pub struct ImportedResticInfo {
    pub repo_target: String,
    pub snapshot_count: usize,
    pub suggested_name: String,
    pub suggested_project_tag: String,
    pub latest_snapshot_time: Option<String>,
    pub snapshots: Vec<ArchiveSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildScope {
    WorldOnly,
    FullSnapshot,
}

#[derive(Debug, Clone)]
pub enum RebuildTarget {
    ExtractToFolder(PathBuf),
    ExportAsZip(PathBuf),
    IntoInstanceSaves {
        saves_dir: PathBuf,
        world_name_prefix: String,
    },
}

#[derive(Debug, Clone)]
pub enum ArchiveProgressEvent {
    Stage {
        index: usize,
        total: usize,
        label: String,
        message: String,
    },
    ItemProgress {
        label: String,
        phase: String,
        percent: f32,
        detail: String,
    },
    ItemFinished {
        index: usize,
        total: usize,
        label: String,
        mode: ArchiveItemMode,
        snapshot_id: String,
        raw_bytes: u64,
        packed_added: u64,
        elapsed_secs: f64,
    },
    ItemSkipped {
        index: usize,
        total: usize,
        label: String,
        reason: String,
    },
    SyncProgress {
        line: String,
    },
    Paused(bool),
    Log(String),
    Completed {
        processed: usize,
        total_raw: u64,
        total_packed_added: u64,
        cancelled: bool,
    },
    SyncCompleted {
        cancelled: bool,
    },
    RebuildFinished {
        rebuilt: usize,
        output_paths: Vec<PathBuf>,
    },
    Error(String),
}

pub fn normalize_rclone_repo_target(remote: &str) -> String {
    let trimmed = remote.trim();
    if trimmed.starts_with("rclone:") {
        trimmed.to_string()
    } else {
        format!("rclone:{trimmed}")
    }
}

pub fn strip_rclone_prefix(remote: &str) -> &str {
    let trimmed = remote.trim();
    trimmed.strip_prefix("rclone:").unwrap_or(trimmed)
}

/// Resolve a CLI tool binary (`restic` or `rclone`), preferring ModsUndBots's `shared/tools/`
/// directory and falling back to the system `PATH`.
pub fn resolve_tool_binary(name: &str, tools_dir: &Path) -> PathBuf {
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let managed = tools_dir.join(&bin_name);
    if managed.is_file() {
        managed
    } else {
        PathBuf::from(bin_name)
    }
}

fn configure_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn restic_command(tools_dir: &Path, repo_target: &str, password: &str) -> Command {
    let bin = resolve_tool_binary("restic", tools_dir);
    let mut cmd = Command::new(bin);
    configure_no_window(&mut cmd);
    cmd.arg("-r").arg(repo_target);
    cmd.env("RESTIC_PASSWORD", password);
    cmd
}

fn rclone_command(tools_dir: &Path) -> Command {
    let bin = resolve_tool_binary("rclone", tools_dir);
    let mut cmd = Command::new(bin);
    configure_no_window(&mut cmd);
    cmd
}

/// Check if `restic` and `rclone` are available (managed in `tools_dir` or on PATH)
/// and list configured rclone remotes.
pub async fn check_tool_health(tools_dir: &Path) -> ToolHealth {
    let mut health = ToolHealth::default();

    let restic_bin = resolve_tool_binary("restic", tools_dir);
    let mut rc = Command::new(restic_bin);
    configure_no_window(&mut rc);
    rc.arg("version");
    if let Ok(out) = rc.output().await
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        health.restic_version = s.lines().next().map(|l| l.trim().to_string());
    }

    let mut rclone_ver = rclone_command(tools_dir);
    rclone_ver.arg("version");
    if let Ok(out) = rclone_ver.output().await
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        health.rclone_version = s.lines().next().map(|l| l.trim().to_string());
    }

    let mut rclone_rem = rclone_command(tools_dir);
    rclone_rem.arg("listremotes");
    if let Ok(out) = rclone_rem.output().await
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        health.rclone_remotes = s
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
    }

    health
}

#[derive(Debug, Deserialize)]
struct GhLatestRelease {
    tag_name: String,
    assets: Vec<GhReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct GhReleaseAsset {
    name: String,
    browser_download_url: String,
}

fn extract_binary_from_zip_bytes(bytes: &[u8], expected_bin: &str, dest_path: &Path) -> Result<()> {
    let cursor = io::Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let fname = rel
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if fname.eq_ignore_ascii_case(expected_bin) {
            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(dest_path)?;
            io::copy(&mut entry, &mut out)?;
            set_executable_permission(dest_path)?;
            return Ok(());
        }
    }
    Err(MubError::Download(format!(
        "Downloaded zip did not contain '{expected_bin}'"
    )))
}

fn set_executable_permission(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Download and install the official `restic` binary into `tools_dir`.
pub async fn install_restic_tool(tools_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(tools_dir)?;
    let client = reqwest::Client::builder()
        .user_agent("ModsUndBots")
        .build()?;
    let rel: GhLatestRelease = client
        .get("https://api.github.com/repos/restic/restic/releases/latest")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let suffix = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows_amd64.zip",
        ("windows", "aarch64") => "windows_arm64.zip",
        ("macos", "aarch64") => "darwin_arm64.bz2",
        ("macos", "x86_64") => "darwin_amd64.bz2",
        ("linux", "x86_64") => "linux_amd64.bz2",
        ("linux", "aarch64") => "linux_arm64.bz2",
        (os, arch) => {
            return Err(MubError::Launch(format!(
                "Unsupported platform for auto-installing restic: {os}/{arch}"
            )));
        }
    };

    let asset = rel
        .assets
        .iter()
        .find(|a| a.name.ends_with(suffix))
        .ok_or_else(|| {
            MubError::Download(format!(
                "No restic asset matching '{suffix}' in release {}",
                rel.tag_name
            ))
        })?;

    let bytes = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    let bin_name = if cfg!(windows) { "restic.exe" } else { "restic" };
    let dest = tools_dir.join(bin_name);

    if asset.name.ends_with(".zip") {
        let dest_c = dest.clone();
        tokio::task::spawn_blocking(move || extract_binary_from_zip_bytes(&bytes, bin_name, &dest_c))
            .await
            .map_err(|e| MubError::Launch(e.to_string()))??;
    } else if asset.name.ends_with(".bz2") {
        let bz_path = tools_dir.join(format!("restic_{}.bz2", Uuid::new_v4()));
        fs::write(&bz_path, &bytes)?;
        let out = Command::new("bunzip2")
            .arg("-f")
            .arg(&bz_path)
            .output()
            .await
            .map_err(|e| MubError::Launch(format!("Failed to run bunzip2: {e}")))?;
        if !out.status.success() {
            let _ = fs::remove_file(&bz_path);
            return Err(MubError::Launch(format!(
                "bunzip2 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        let decompressed = bz_path.with_extension("");
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        fs::rename(&decompressed, &dest)?;
        set_executable_permission(&dest)?;
    }

    let check = Command::new(&dest)
        .arg("version")
        .output()
        .await
        .map_err(|e| MubError::Launch(format!("Installed restic failed to run: {e}")))?;
    if !check.status.success() {
        return Err(MubError::Launch("Installed restic returned non-zero on version".into()));
    }
    Ok(dest)
}

/// Download and install the official `rclone` binary into `tools_dir`.
pub async fn install_rclone_tool(tools_dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(tools_dir)?;
    let client = reqwest::Client::builder()
        .user_agent("ModsUndBots")
        .build()?;
    let rel: GhLatestRelease = client
        .get("https://api.github.com/repos/rclone/rclone/releases/latest")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let suffix = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-amd64.zip",
        ("windows", "aarch64") => "windows-arm64.zip",
        ("macos", "aarch64") => "osx-arm64.zip",
        ("macos", "x86_64") => "osx-amd64.zip",
        ("linux", "x86_64") => "linux-amd64.zip",
        ("linux", "aarch64") => "linux-arm64.zip",
        (os, arch) => {
            return Err(MubError::Launch(format!(
                "Unsupported platform for auto-installing rclone: {os}/{arch}"
            )));
        }
    };

    let asset = rel
        .assets
        .iter()
        .find(|a| a.name.ends_with(suffix))
        .ok_or_else(|| {
            MubError::Download(format!(
                "No rclone asset matching '{suffix}' in release {}",
                rel.tag_name
            ))
        })?;

    let bytes = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    let bin_name = if cfg!(windows) { "rclone.exe" } else { "rclone" };
    let dest = tools_dir.join(bin_name);
    let dest_c = dest.clone();
    tokio::task::spawn_blocking(move || extract_binary_from_zip_bytes(&bytes, bin_name, &dest_c))
        .await
        .map_err(|e| MubError::Launch(e.to_string()))??;

    let check = Command::new(&dest)
        .arg("version")
        .output()
        .await
        .map_err(|e| MubError::Launch(format!("Installed rclone failed to run: {e}")))?;
    if !check.status.success() {
        return Err(MubError::Launch("Installed rclone returned non-zero on version".into()));
    }
    Ok(dest)
}

/// One-click Google Drive OAuth setup via `rclone config create <remote_name> drive`.
/// Auto-installs `rclone` into `tools_dir` if missing, opens the browser directly for sign-in,
/// and verifies the remote was saved.
pub async fn connect_google_drive(
    tools_dir: &Path,
    remote_name: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
) -> Result<String> {
    let clean_name = sanitize_tag(remote_name.trim().trim_end_matches(':'));
    if clean_name.is_empty() {
        return Err(MubError::Auth("Remote name cannot be empty.".into()));
    }

    let health = check_tool_health(tools_dir).await;
    if health.rclone_version.is_none() {
        install_rclone_tool(tools_dir).await?;
    }

    let mut cmd = rclone_command(tools_dir);
    cmd.args([
        "config",
        "create",
        &clean_name,
        "drive",
        "scope=drive",
        "config_is_local=true",
    ]);
    if let Some(cid) = client_id.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg(format!("client_id={cid}"));
    }
    if let Some(csec) = client_secret.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg(format!("client_secret={csec}"));
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| MubError::Auth(format!("Failed to start rclone OAuth: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        // Answer "y\n" if rclone prompts on shared client_id notice or browser confirmation.
        let _ = stdin.write_all(b"y\nn\n").await;
        let _ = stdin.shutdown().await;
    }

    let wait_res = tokio::time::timeout(Duration::from_secs(300), child.wait_with_output())
        .await
        .map_err(|_| MubError::Auth("Google Drive sign-in timed out after 5 minutes.".into()))?
        .map_err(|e| MubError::Auth(format!("rclone OAuth wait failed: {e}")))?;

    if !wait_res.status.success() {
        let stderr = String::from_utf8_lossy(&wait_res.stderr);
        let stdout = String::from_utf8_lossy(&wait_res.stdout);
        return Err(MubError::Auth(format!(
            "Google Drive sign-in failed: {stderr} {stdout}"
        )));
    }

    let updated = check_tool_health(tools_dir).await;
    let expected = format!("{clean_name}:");
    if !updated.rclone_remotes.iter().any(|r| r == &expected) {
        return Err(MubError::Auth(format!(
            "OAuth completed but remote '{expected}' was not found in rclone listremotes."
        )));
    }
    Ok(expected)
}

/// Initialize a new local Soho repository if `SOHO` marker does not yet exist.
pub fn init_local_soho_repo(path: &Path) -> Result<()> {
    if soho::is_repo(path) {
        return Ok(());
    }
    soho::init(path).map_err(|e| MubError::Launch(format!("soho init failed: {e}")))?;
    Ok(())
}

/// Validate and inspect an existing local Soho repository.
pub fn import_existing_soho_repo(path: &Path) -> Result<ImportedResticInfo> {
    if !soho::is_repo(path) {
        return Err(MubError::Launch(format!(
            "No Soho repository marker (SOHO) found at {}",
            path.display()
        )));
    }
    let stats = soho::list(path)
        .map_err(|e| MubError::Launch(format!("Failed to inspect Soho repo: {e}")))?;
    let snapshots = soho_stats_to_snapshots(&stats);
    let fallback_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty() && *s != "soho_repo")
        .or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
        })
        .unwrap_or("soho_world_archive")
        .to_string();
    let latest_snapshot_time = snapshots.last().map(|s| s.time.clone());
    Ok(ImportedResticInfo {
        repo_target: path.to_string_lossy().to_string(),
        snapshot_count: snapshots.len(),
        suggested_name: fallback_name.clone(),
        suggested_project_tag: sanitize_tag(&fallback_name),
        latest_snapshot_time,
        snapshots,
    })
}

fn soho_stats_to_snapshots(stats: &soho::RepoStats) -> Vec<ArchiveSnapshot> {
    let mut snaps: Vec<ArchiveSnapshot> = stats
        .snapshots
        .iter()
        .map(|s| {
            let short_id: String = s.id.chars().take(16).collect();
            let mb = s.total_bytes as f64 / (1024.0 * 1024.0);
            let time = format!("{} files ({:.1} MiB)", s.file_count, mb);
            ArchiveSnapshot {
                id: s.id.clone(),
                short_id,
                time,
                day_tag: Some(s.id.clone()),
                project_tag: None,
                tags: vec![
                    format!("files:{}", s.file_count),
                    format!("bytes:{}", s.total_bytes),
                ],
                hostname: "soho".to_string(),
            }
        })
        .collect();
    snaps.sort_by(|a, b| compare_day_labels(a.display_label(), b.display_label()));
    snaps
}

/// Build per-generation lookup tables and the memory-mapped restore index for a Soho repository.
pub async fn index_soho_repo(cfg: &ArchiveRepoConfig) -> Result<SohoIndexReport> {
    if cfg.engine != ArchiveEngine::Soho {
        return Err(MubError::Launch("Repository is not a Soho repository.".into()));
    }
    let local_repo = cfg
        .local_repo_path
        .clone()
        .ok_or_else(|| MubError::Launch("No local repository path configured.".into()))?;
    tokio::task::spawn_blocking(move || soho::index_repo(&local_repo))
        .await
        .map_err(|e| MubError::Launch(format!("Soho index task failed: {e}")))?
        .map_err(|e| MubError::Launch(format!("Soho index failed: {e}")))
}

/// Verify and repair single-pack or single-manifest corruption in a Soho repository.
pub async fn repair_soho_repo(cfg: &ArchiveRepoConfig) -> Result<SohoVerifyReport> {
    if cfg.engine != ArchiveEngine::Soho {
        return Err(MubError::Launch("Repository is not a Soho repository.".into()));
    }
    let local_repo = cfg
        .local_repo_path
        .clone()
        .ok_or_else(|| MubError::Launch("No local repository path configured.".into()))?;
    tokio::task::spawn_blocking(move || soho::repair_repo(&local_repo))
        .await
        .map_err(|e| MubError::Launch(format!("Soho repair task failed: {e}")))?
        .map_err(|e| MubError::Launch(format!("Soho repair failed: {e}")))
}

/// Initialize a new local Restic repository if `config` does not yet exist.
pub async fn init_local_repo(tools_dir: &Path, path: &Path, password: &str) -> Result<()> {
    if password.is_empty() {
        return Err(MubError::Launch(
            "Restic requires a non-empty repository password.".into(),
        ));
    }
    fs::create_dir_all(path)?;
    if path.join("config").is_file() {
        return Ok(());
    }
    let out = restic_command(tools_dir, &path.to_string_lossy(), password)
        .arg("init")
        .output()
        .await
        .map_err(|e| MubError::Launch(format!("Failed to execute restic: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(MubError::Launch(format!(
            "restic init failed: {stderr} {stdout}"
        )));
    }
    Ok(())
}

/// Validate and inspect an existing Restic repository (either local path or `rclone:...` remote).
pub async fn import_existing_restic_repo(
    tools_dir: &Path,
    raw_target: &str,
    is_remote: bool,
    password: &str,
) -> Result<ImportedResticInfo> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return Err(MubError::Launch("Repository path or remote is empty.".into()));
    }
    if password.is_empty() {
        return Err(MubError::Launch("Repository password is required.".into()));
    }

    let repo_target = if is_remote {
        normalize_rclone_repo_target(trimmed)
    } else {
        let p = Path::new(trimmed);
        if !p.join("config").is_file() {
            return Err(MubError::Launch(format!(
                "No Restic repository config found at {}",
                p.display()
            )));
        }
        trimmed.to_string()
    };

    let snapshots = list_snapshots_target(tools_dir, &repo_target, password).await?;

    let mut project_counts: HashMap<String, usize> = HashMap::new();
    for s in &snapshots {
        if let Some(proj) = &s.project_tag {
            *project_counts.entry(proj.clone()).or_insert(0) += 1;
        }
    }
    let detected_project = project_counts
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(k, _)| k);

    let fallback_name = Path::new(strip_rclone_prefix(trimmed))
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty() && *s != "restic_repo")
        .or_else(|| {
            Path::new(strip_rclone_prefix(trimmed))
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
        })
        .unwrap_or("imported_world_archive")
        .to_string();

    let suggested_name = detected_project.clone().unwrap_or_else(|| fallback_name.clone());
    let suggested_project_tag = detected_project.unwrap_or_else(|| sanitize_tag(&fallback_name));
    let latest_snapshot_time = snapshots.last().map(|s| s.time.clone());

    Ok(ImportedResticInfo {
        repo_target,
        snapshot_count: snapshots.len(),
        suggested_name,
        suggested_project_tag,
        latest_snapshot_time,
        snapshots,
    })
}

#[derive(Debug, Deserialize)]
struct RawResticSnapshot {
    id: String,
    #[serde(default)]
    short_id: String,
    #[serde(default)]
    time: String,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    hostname: String,
}

/// List snapshots in the configured repository (Local or Google Drive).
pub async fn list_snapshots(
    tools_dir: &Path,
    cfg: &ArchiveRepoConfig,
    source: RepoSource,
) -> Result<Vec<ArchiveSnapshot>> {
    if cfg.engine == ArchiveEngine::Soho {
        if source == RepoSource::GoogleDrive {
            return Err(MubError::Launch(
                "Soho repositories are inspected locally. Switch Source to Local.".into(),
            ));
        }
        let local_repo = cfg
            .local_repo_path
            .clone()
            .ok_or_else(|| MubError::Launch("No local repository path configured.".into()))?;
        let stats = tokio::task::spawn_blocking(move || soho::list(&local_repo))
            .await
            .map_err(|e| MubError::Launch(format!("Soho list task failed: {e}")))?
            .map_err(|e| MubError::Launch(format!("Soho list failed: {e}")))?;
        return Ok(soho_stats_to_snapshots(&stats));
    }
    let target = cfg.target_for(source)?;
    list_snapshots_target(tools_dir, &target, &cfg.password).await
}

pub async fn list_snapshots_target(
    tools_dir: &Path,
    repo_target: &str,
    password: &str,
) -> Result<Vec<ArchiveSnapshot>> {
    let out = restic_command(tools_dir, repo_target, password)
        .args(["snapshots", "--json"])
        .output()
        .await
        .map_err(|e| MubError::Launch(format!("Failed to run restic snapshots: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(MubError::Launch(format!(
            "restic snapshots failed: {}",
            stderr.trim()
        )));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    let parsed: Vec<RawResticSnapshot> = serde_json::from_str(trimmed)?;
    let mut snaps: Vec<ArchiveSnapshot> = parsed
        .into_iter()
        .map(|r| {
            let tags = r.tags.unwrap_or_default();
            let day_tag = tags
                .iter()
                .find_map(|t| t.strip_prefix("day:").map(str::to_string));
            let project_tag = tags
                .iter()
                .find_map(|t| t.strip_prefix("project:").map(str::to_string));
            let short_id = if r.short_id.is_empty() {
                r.id.chars().take(8).collect()
            } else {
                r.short_id
            };
            ArchiveSnapshot {
                id: r.id,
                short_id,
                time: r.time,
                day_tag,
                project_tag,
                tags,
                hostname: r.hostname,
            }
        })
        .collect();

    snaps.sort_by(|a, b| compare_day_labels(a.display_label(), b.display_label()));
    Ok(snaps)
}

pub async fn check_repo(
    tools_dir: &Path,
    cfg: &ArchiveRepoConfig,
    source: RepoSource,
) -> Result<String> {
    if cfg.engine == ArchiveEngine::Soho {
        if source == RepoSource::GoogleDrive {
            return Err(MubError::Launch(
                "Soho verify runs on the local repository. Switch Source to Local.".into(),
            ));
        }
        let local_repo = cfg
            .local_repo_path
            .clone()
            .ok_or_else(|| MubError::Launch("No local repository path configured.".into()))?;
        let report = tokio::task::spawn_blocking(move || soho::verify_repo(&local_repo))
            .await
            .map_err(|e| MubError::Launch(format!("Soho verify task failed: {e}")))?
            .map_err(|e| MubError::Launch(format!("Soho verify failed: {e}")))?;
        return Ok(format!(
            "Soho verify OK: {} generation(s) verified.",
            report.generations_checked
        ));
    }
    let target = cfg.target_for(source)?;
    let out = restic_command(tools_dir, &target, &cfg.password)
        .arg("check")
        .output()
        .await
        .map_err(|e| MubError::Launch(format!("Failed to run restic check: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        return Err(MubError::Launch(format!(
            "restic check failed: {stderr}\n{stdout}"
        )));
    }
    Ok(format!("{stdout}\n{stderr}").trim().to_string())
}

/// Measure local Restic repo disk size (bytes) and file count synchronously.
pub fn measure_local_repo_bytes(path: &Path) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut files = 0usize;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(meta) = entry.metadata() {
                bytes = bytes.saturating_add(meta.len());
                files += 1;
            }
        }
    }
    (bytes, files)
}

/// Check available free disk bytes for the volume containing `path`.
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let mut probe = path.to_path_buf();
        while !probe.exists() {
            if !probe.pop() {
                break;
            }
        }
        let target = if probe.as_os_str().is_empty() {
            Path::new("C:\\")
        } else {
            probe.as_path()
        };
        let wide: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            )
        };
        if ok != 0 { Some(free_avail) } else { None }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

fn parse_day_number(name: &str) -> Option<u64> {
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("day_")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok()
}

pub fn compare_day_labels(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_day_number(a), parse_day_number(b)) {
        (Some(na), Some(nb)) => na.cmp(&nb).then_with(|| a.cmp(b)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()),
    }
}

fn sanitize_tag(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
            out.push(c);
        } else if c.is_whitespace() {
            out.push('_');
        }
    }
    if out.is_empty() {
        "world_archive".to_string()
    } else {
        out
    }
}

fn sanitize_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "snapshot".to_string()
    } else {
        trimmed.to_string()
    }
}

fn fmt_bytes_short(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GB {
        format!("{:.2} GB", bytes as f64 / GB)
    } else if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// Fast central-directory check of a `.zip` file to see if it contains a Minecraft world.
pub fn inspect_zip_is_world(zip_path: &Path) -> std::result::Result<bool, String> {
    let file = File::open(zip_path).map_err(|e| format!("open failed: {e}"))?;
    let archive = ZipArchive::new(file).map_err(|e| format!("zip header error: {e}"))?;
    for name in archive.file_names() {
        let norm = name.replace('\\', "/").to_ascii_lowercase();
        if norm == "level.dat"
            || norm.ends_with("/level.dat")
            || norm.starts_with("region/")
            || norm.contains("/region/")
            || norm.ends_with(".mca")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn find_existing_world_dir(day_dir: &Path) -> Option<PathBuf> {
    let Ok(rd) = fs::read_dir(day_dir) else {
        return None;
    };
    let mut children: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    children.sort();

    for child in &children {
        if child.join("level.dat").exists() || child.join("region").is_dir() {
            return Some(child.clone());
        }
        if let Ok(sub_rd) = fs::read_dir(child) {
            for sub in sub_rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
                if sub.join("level.dat").exists() || sub.join("region").is_dir() {
                    return Some(child.clone());
                }
            }
        }
    }
    None
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = entry.metadata() {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

fn classify_day_dir(day_dir: &Path, existing_day_tags: &HashSet<String>) -> ArchiveQueueItem {
    let label = day_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Day")
        .to_string();

    let mut zips: Vec<PathBuf> = Vec::new();
    let mut pngs: Vec<PathBuf> = Vec::new();
    let mut other_files: Vec<PathBuf> = Vec::new();

    if let Ok(rd) = fs::read_dir(day_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            match ext.as_str() {
                "zip" => zips.push(p),
                "png" => pngs.push(p),
                _ => other_files.push(p),
            }
        }
    }

    zips.sort();
    pngs.sort();
    other_files.sort();

    let mut world_zips: Vec<(PathBuf, u64)> = Vec::new();
    let mut non_world_zips: Vec<PathBuf> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    for zp in zips {
        let size = fs::metadata(&zp).map(|m| m.len()).unwrap_or(0);
        match inspect_zip_is_world(&zp) {
            Ok(true) => world_zips.push((zp, size)),
            Ok(false) => non_world_zips.push(zp),
            Err(err) => {
                let fname = zp
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("zip")
                    .to_string();
                notes.push(format!("{fname}: {err}"));
                non_world_zips.push(zp);
            }
        }
    }

    world_zips.sort_by(|a, b| b.1.cmp(&a.1));
    let primary_zip = world_zips.first().map(|(p, _)| p.clone());
    let secondary_world_zips: Vec<PathBuf> = world_zips.into_iter().skip(1).map(|(p, _)| p).collect();

    let mut fallback_world_dir = None;
    if primary_zip.is_none() {
        fallback_world_dir = find_existing_world_dir(day_dir);
        if let Some(ref fd) = fallback_world_dir {
            let fname = fd
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("dir")
                .to_string();
            notes.push(format!("0_zip_fallback_dir:{fname}"));
        }
    }

    let has_content = primary_zip.is_some()
        || fallback_world_dir.is_some()
        || !pngs.is_empty()
        || !other_files.is_empty()
        || !non_world_zips.is_empty();

    let mode = if !has_content {
        ArchiveItemMode::EmptySkip
    } else if primary_zip.is_none() && fallback_world_dir.is_none() {
        ArchiveItemMode::RendersOrExtrasOnly
    } else if !secondary_world_zips.is_empty() || !non_world_zips.is_empty() {
        ArchiveItemMode::MultiZip
    } else {
        ArchiveItemMode::Standard
    };

    let mut total_source_bytes = 0u64;
    if let Some(ref pz) = primary_zip {
        total_source_bytes =
            total_source_bytes.saturating_add(fs::metadata(pz).map(|m| m.len()).unwrap_or(0));
    } else if let Some(ref fd) = fallback_world_dir {
        total_source_bytes = total_source_bytes.saturating_add(dir_size_bytes(fd));
    }
    for f in secondary_world_zips
        .iter()
        .chain(non_world_zips.iter())
        .chain(pngs.iter())
        .chain(other_files.iter())
    {
        total_source_bytes =
            total_source_bytes.saturating_add(fs::metadata(f).map(|m| m.len()).unwrap_or(0));
    }

    let already_in_repo = existing_day_tags.contains(&label);
    let selected = !already_in_repo && mode != ArchiveItemMode::EmptySkip;

    ArchiveQueueItem {
        id: Uuid::new_v4().to_string(),
        label,
        source_dir: day_dir.to_path_buf(),
        mode,
        primary_zip,
        secondary_world_zips,
        non_world_zips,
        fallback_world_dir,
        renders: pngs,
        other_files,
        total_source_bytes,
        already_in_repo,
        selected,
        notes,
    }
}

fn item_from_single_zip(zip_path: &Path, existing_day_tags: &HashSet<String>) -> ArchiveQueueItem {
    let stem = zip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("world")
        .to_string();
    let size = fs::metadata(zip_path).map(|m| m.len()).unwrap_or(0);
    let mut notes = Vec::new();
    let is_world = match inspect_zip_is_world(zip_path) {
        Ok(b) => b,
        Err(err) => {
            notes.push(err);
            false
        }
    };
    let (mode, primary_zip, non_world_zips) = if is_world {
        (ArchiveItemMode::Standard, Some(zip_path.to_path_buf()), Vec::new())
    } else {
        notes.push("zip does not contain level.dat or region/".to_string());
        (
            ArchiveItemMode::RendersOrExtrasOnly,
            None,
            vec![zip_path.to_path_buf()],
        )
    };
    let already_in_repo = existing_day_tags.contains(&stem);
    let selected = !already_in_repo && is_world;

    ArchiveQueueItem {
        id: Uuid::new_v4().to_string(),
        label: stem,
        source_dir: zip_path.parent().unwrap_or(zip_path).to_path_buf(),
        mode,
        primary_zip,
        secondary_world_zips: Vec::new(),
        non_world_zips,
        fallback_world_dir: None,
        renders: Vec::new(),
        other_files: Vec::new(),
        total_source_bytes: size,
        already_in_repo,
        selected,
        notes,
    }
}

/// Scan any mix of dropped `.zip` files and/or folders (such as a `worlds/` directory of `Day_*`
/// folders, a single `Day_*` folder, or a folder of loose world zips) without modifying anything.
pub fn scan_dropped_paths(
    paths: &[PathBuf],
    existing_day_tags: &HashSet<String>,
) -> Vec<ArchiveQueueItem> {
    let mut items: Vec<ArchiveQueueItem> = Vec::new();
    let mut seen_keys: HashSet<PathBuf> = HashSet::new();

    for path in paths {
        if path.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ext == "zip" && seen_keys.insert(path.clone()) {
                items.push(item_from_single_zip(path, existing_day_tags));
            }
            continue;
        }
        if !path.is_dir() {
            continue;
        }

        let mut day_subdirs: Vec<PathBuf> = Vec::new();
        let mut top_zips: Vec<PathBuf> = Vec::new();
        let mut has_direct_world =
            path.join("level.dat").exists() || path.join("region").is_dir();

        if let Ok(rd) = fs::read_dir(path) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if parse_day_number(name).is_some() {
                        day_subdirs.push(p);
                    } else if p.join("level.dat").exists() || p.join("region").is_dir() {
                        has_direct_world = true;
                    }
                } else if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                {
                    top_zips.push(p);
                }
            }
        }

        if !day_subdirs.is_empty() {
            day_subdirs.sort_by(|a, b| {
                let na = a.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let nb = b.file_name().and_then(|n| n.to_str()).unwrap_or("");
                compare_day_labels(na, nb)
            });
            for sd in day_subdirs {
                if seen_keys.insert(sd.clone()) {
                    items.push(classify_day_dir(&sd, existing_day_tags));
                }
            }
        } else {
            let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_single_day_dir = parse_day_number(dir_name).is_some();

            if is_single_day_dir
                || (top_zips.len() <= 1 && (has_direct_world || !top_zips.is_empty()))
            {
                if seen_keys.insert(path.clone()) {
                    items.push(classify_day_dir(path, existing_day_tags));
                }
            } else if !top_zips.is_empty() {
                top_zips.sort();
                for zp in top_zips {
                    if seen_keys.insert(zp.clone()) {
                        items.push(item_from_single_zip(&zp, existing_day_tags));
                    }
                }
            } else if seen_keys.insert(path.clone()) {
                items.push(classify_day_dir(path, existing_day_tags));
            }
        }
    }

    items.sort_by(|a, b| compare_day_labels(&a.label, &b.label));
    items
}

fn is_safe_staging_dir(dir: &Path) -> bool {
    let is_root_name = |n: &str| {
        n == "archive_stage" || n == "_staging" || n.starts_with("mub_archive_stage")
    };
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if is_root_name(name) {
        return true;
    }
    if name.starts_with("slot_") || name.starts_with("run_") {
        if let Some(p1) = dir.parent() {
            let p1_name = p1.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_root_name(p1_name) {
                return true;
            }
            if p1_name.starts_with("run_")
                && let Some(p2_name) = p1.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str())
                && is_root_name(p2_name)
            {
                return true;
            }
        }
    }
    false
}

/// Retry `fs::remove_dir_all` to survive transient Windows Defender / Explorer / indexer locks (`os error 32`).
fn remove_dir_all_with_retry(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let mut last_err = None;
    for attempt in 0..6 {
        match fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("remove_dir_all failed")))
}

/// Safely clear ONLY a dedicated staging directory (or `run_*` / `slot_*` child inside one).
pub fn clean_staging_dir(staging_dir: &Path) -> Result<()> {
    if !is_safe_staging_dir(staging_dir) {
        return Err(MubError::Launch(format!(
            "Refusing to clean unexpected staging path: {}",
            staging_dir.display()
        )));
    }
    remove_dir_all_with_retry(staging_dir).map_err(|e| {
        MubError::Launch(format!(
            "Failed to clean staging dir {}: {e}",
            staging_dir.display()
        ))
    })?;
    fs::create_dir_all(staging_dir)?;
    Ok(())
}

/// Create a fresh, uncontested `run_<id>` directory inside `base_staging` and best-effort prune old temp runs.
fn prepare_run_staging_root(base_staging: &Path) -> Result<PathBuf> {
    fs::create_dir_all(base_staging)?;
    if let Ok(rd) = fs::read_dir(base_staging) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() && is_safe_staging_dir(&p) {
                let _ = remove_dir_all_with_retry(&p);
            }
        }
    }
    let run_id = &Uuid::new_v4().to_string()[..8];
    let run_root = base_staging.join(format!("run_{run_id}"));
    fs::create_dir_all(&run_root)?;
    Ok(run_root)
}

fn remove_staging_slot(slot_dir: &Path) -> Result<()> {
    if !is_safe_staging_dir(slot_dir) {
        return Err(MubError::Launch(format!(
            "Refusing to remove unexpected staging slot: {}",
            slot_dir.display()
        )));
    }
    remove_dir_all_with_retry(slot_dir).map_err(|e| {
        MubError::Launch(format!(
            "Failed to remove staging slot {}: {e}",
            slot_dir.display()
        ))
    })
}

fn safe_extract_zip_with_progress(
    zip_path: &Path,
    dest_dir: &Path,
    label: &str,
    pause: &AtomicBool,
    cancel: &AtomicBool,
    progress_tx: Option<&mpsc::UnboundedSender<ArchiveProgressEvent>>,
) -> Result<()> {
    let file = {
        let mut last_err = None;
        let mut opened = None;
        for attempt in 0..4 {
            match File::open(zip_path) {
                Ok(f) => {
                    opened = Some(f);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 3 {
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            }
        }
        opened.ok_or_else(|| {
            MubError::Launch(format!(
                "Failed to open zip {}: {}",
                zip_path.display(),
                last_err.map(|e| e.to_string()).unwrap_or_default()
            ))
        })?
    };
    let mut archive = ZipArchive::new(file)?;
    fs::create_dir_all(dest_dir).map_err(|e| {
        MubError::Launch(format!(
            "Failed to create extract dir {}: {e}",
            dest_dir.display()
        ))
    })?;

    let total_bytes: u64 = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|e| e.size()))
        .sum::<u64>()
        .max(1);

    let mut done_bytes = 0u64;
    let start = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut buf = vec![0u8; 256 * 1024];

    for i in 0..archive.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(MubError::Launch("Cancelled during zip extraction".into()));
        }
        while pause.load(Ordering::Relaxed) {
            if cancel.load(Ordering::Relaxed) {
                return Err(MubError::Launch("Cancelled while paused".into()));
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        let mut entry = archive.by_index(i)?;
        let Some(rel_path) = entry.enclosed_name() else {
            continue;
        };
        let out_path = dest_dir.join(rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out_file = File::create(&out_path).map_err(|e| {
            MubError::Launch(format!(
                "Failed to create extracted file {}: {e}",
                out_path.display()
            ))
        })?;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(MubError::Launch("Cancelled during zip extraction".into()));
            }
            while pause.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    return Err(MubError::Launch("Cancelled while paused".into()));
                }
                std::thread::sleep(Duration::from_millis(120));
            }
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out_file.write_all(&buf[..n])?;
            done_bytes = done_bytes.saturating_add(n as u64);

            if let Some(tx) = progress_tx
                && last_emit.elapsed() >= Duration::from_millis(200)
            {
                last_emit = Instant::now();
                let pct = (done_bytes as f32 / total_bytes as f32).clamp(0.0, 1.0);
                let elapsed = start.elapsed().as_secs_f64().max(0.05);
                let mb_s = (done_bytes as f64 / (1024.0 * 1024.0)) / elapsed;
                let _ = tx.send(ArchiveProgressEvent::ItemProgress {
                    label: label.to_string(),
                    phase: "UNZIP".to_string(),
                    percent: pct,
                    detail: format!(
                        "{} / {} · {mb_s:.0} MB/s",
                        fmt_bytes_short(done_bytes),
                        fmt_bytes_short(total_bytes)
                    ),
                });
            }
        }
    }

    if let Some(tx) = progress_tx {
        let _ = tx.send(ArchiveProgressEvent::ItemProgress {
            label: label.to_string(),
            phase: "UNZIP".to_string(),
            percent: 1.0,
            detail: format!("Extracted {}", fmt_bytes_short(done_bytes)),
        });
    }
    Ok(())
}

/// Unwrap redundant outer wrapper directories (e.g. `world (44)/world/level.dat` -> `world/level.dat`)
/// while preserving multi-dimension roots (`world/` + `world_nether/` + `world_the_end/`).
pub fn unwrap_single_dir(root: &Path) -> PathBuf {
    let mut cur = root.to_path_buf();
    loop {
        if cur.join("level.dat").exists() || cur.join("region").is_dir() {
            break;
        }
        let Ok(rd) = fs::read_dir(&cur) else {
            break;
        };
        let children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        if children.len() == 1 && children[0].is_dir() {
            cur = children[0].clone();
        } else {
            break;
        }
    }
    cur
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else {
            fs::copy(&p, &target)?;
        }
    }
    Ok(())
}

fn move_or_copy_dir(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    for attempt in 0..4 {
        if fs::rename(src, dst).is_ok() {
            return Ok(());
        }
        if attempt < 3 {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    copy_dir_recursive(src, dst)
}

#[derive(Serialize)]
struct SnapshotMetadata<'a> {
    day_folder: &'a str,
    mode: &'a str,
    snapshot_time: &'a str,
    primary_zip: Option<ZipMeta>,
    secondary_world_zips: Vec<ZipMeta>,
    non_world_zips: Vec<ZipMeta>,
    renders: Vec<String>,
    other_files: Vec<String>,
    notes: &'a [String],
}

#[derive(Serialize)]
struct ZipMeta {
    name: String,
    size_bytes: u64,
}

fn format_mtime_str(path: &Path) -> String {
    let epoch = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_else(|| Utc::now().timestamp());
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| Local::now().format("%Y-%m-%d %H:%M:%S").to_string())
}

fn stage_queue_item(
    item: &ArchiveQueueItem,
    slot_dir: &Path,
    pause: &AtomicBool,
    cancel: &AtomicBool,
    progress_tx: Option<&mpsc::UnboundedSender<ArchiveProgressEvent>>,
) -> Result<String> {
    clean_staging_dir(slot_dir)?;

    let world_dest = slot_dir.join("world");
    let renders_dest = slot_dir.join("renders");
    let extras_dest = slot_dir.join("extras");

    if let Some(ref pz) = item.primary_zip {
        let raw_extract = slot_dir.join("_raw_extract");
        safe_extract_zip_with_progress(
            pz,
            &raw_extract,
            &item.label,
            pause,
            cancel,
            progress_tx,
        )?;
        let unwrapped = unwrap_single_dir(&raw_extract);
        if unwrapped == raw_extract {
            move_or_copy_dir(&raw_extract, &world_dest)?;
        } else {
            move_or_copy_dir(&unwrapped, &world_dest)?;
            let _ = remove_dir_all_with_retry(&raw_extract);
        }
    } else if let Some(ref fb) = item.fallback_world_dir {
        copy_dir_recursive(fb, &world_dest)?;
    }

    for (idx, sz) in item.secondary_world_zips.iter().enumerate() {
        let sec_raw = slot_dir.join(format!("_sec_raw_{idx}"));
        safe_extract_zip_with_progress(
            sz,
            &sec_raw,
            &item.label,
            pause,
            cancel,
            None,
        )?;
        let unwrapped = unwrap_single_dir(&sec_raw);
        let stem = sz
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("secondary");
        let sec_target = extras_dest.join("secondary_worlds").join(stem);
        if unwrapped == sec_raw {
            move_or_copy_dir(&sec_raw, &sec_target)?;
        } else {
            move_or_copy_dir(&unwrapped, &sec_target)?;
            let _ = remove_dir_all_with_retry(&sec_raw);
        }
    }

    if !item.renders.is_empty() {
        fs::create_dir_all(&renders_dest)?;
        for r in &item.renders {
            if let Some(name) = r.file_name() {
                let dst = renders_dest.join(name);
                fs::copy(r, &dst).map_err(|e| {
                    MubError::Launch(format!("Failed to copy {} -> {}: {e}", r.display(), dst.display()))
                })?;
            }
        }
    }

    if !item.non_world_zips.is_empty() || !item.other_files.is_empty() {
        fs::create_dir_all(&extras_dest)?;
        for f in item.non_world_zips.iter().chain(item.other_files.iter()) {
            if let Some(name) = f.file_name() {
                let dst = extras_dest.join(name);
                fs::copy(f, &dst).map_err(|e| {
                    MubError::Launch(format!("Failed to copy {} -> {}: {e}", f.display(), dst.display()))
                })?;
            }
        }
    }

    let ts_str = if let Some(ref pz) = item.primary_zip {
        format_mtime_str(pz)
    } else if let Some(first_png) = item.renders.first() {
        format_mtime_str(first_png)
    } else {
        format_mtime_str(&item.source_dir)
    };

    let zip_meta = |p: &Path| ZipMeta {
        name: p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string(),
        size_bytes: fs::metadata(p).map(|m| m.len()).unwrap_or(0),
    };

    let meta = SnapshotMetadata {
        day_folder: &item.label,
        mode: item.mode.label(),
        snapshot_time: &ts_str,
        primary_zip: item.primary_zip.as_deref().map(zip_meta),
        secondary_world_zips: item.secondary_world_zips.iter().map(|p| zip_meta(p)).collect(),
        non_world_zips: item.non_world_zips.iter().map(|p| zip_meta(p)).collect(),
        renders: item
            .renders
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect(),
        other_files: item
            .other_files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .collect(),
        notes: &item.notes,
    };
    let meta_json = serde_json::to_string_pretty(&meta)?;
    fs::write(slot_dir.join("metadata.json"), meta_json)?;

    Ok(ts_str)
}

#[derive(Debug, Deserialize)]
struct ResticJsonMsg {
    #[serde(default)]
    message_type: String,
    #[serde(default)]
    percent_done: f64,
    #[serde(default)]
    bytes_done: u64,
    #[serde(default)]
    total_bytes: u64,
    #[serde(default)]
    files_done: u64,
    #[serde(default)]
    total_files: u64,
    #[serde(default)]
    files_restored: u64,
    #[serde(default)]
    bytes_restored: u64,
    #[serde(default)]
    snapshot_id: String,
    #[serde(default)]
    total_bytes_processed: u64,
    #[serde(default)]
    data_added: u64,
    #[serde(default)]
    data_added_packed: u64,
}

async fn run_restic_backup_streaming(
    tools_dir: &Path,
    local_repo: &Path,
    password: &str,
    slot_dir: &Path,
    project_tag: &str,
    label: &str,
    ts_str: &str,
    progress_tx: &mpsc::UnboundedSender<ArchiveProgressEvent>,
) -> Result<(String, u64, u64)> {
    let mut cmd = restic_command(tools_dir, &local_repo.to_string_lossy(), password);
    cmd.current_dir(slot_dir)
        .args([
            "backup",
            ".",
            "--compression",
            "auto",
            "--tag",
            &format!("project:{}", sanitize_tag(project_tag)),
            "--tag",
            &format!("day:{label}"),
            "--time",
            ts_str,
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| MubError::Launch(format!("Failed to spawn restic: {e}")))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let tx_err = progress_tx.clone();
    let err_task = tokio::spawn(async move {
        let mut captured = String::new();
        if let Some(se) = stderr {
            let mut lines = BufReader::new(se).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if !t.is_empty() {
                    captured.push_str(t);
                    captured.push('\n');
                    let _ = tx_err.send(ArchiveProgressEvent::Log(format!("[restic] {t}")));
                }
            }
        }
        captured
    });

    let tx_out = progress_tx.clone();
    let label_owned = label.to_string();
    let out_task = tokio::spawn(async move {
        let mut summary: Option<ResticJsonMsg> = None;
        let mut raw_tail = String::new();
        if let Some(so) = stdout {
            let mut lines = BufReader::new(so).lines();
            let mut last_status = Instant::now() - Duration::from_secs(1);
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                if t.starts_with('{')
                    && let Ok(msg) = serde_json::from_str::<ResticJsonMsg>(t)
                {
                    if msg.message_type == "status" {
                        if last_status.elapsed() >= Duration::from_millis(200) {
                            last_status = Instant::now();
                            let _ = tx_out.send(ArchiveProgressEvent::ItemProgress {
                                label: label_owned.clone(),
                                phase: "RESTIC".to_string(),
                                percent: (msg.percent_done as f32).clamp(0.0, 1.0),
                                detail: format!(
                                    "{} / {} · {}/{} files",
                                    fmt_bytes_short(msg.bytes_done),
                                    fmt_bytes_short(msg.total_bytes),
                                    msg.files_done,
                                    msg.total_files
                                ),
                            });
                        }
                    } else if msg.message_type == "summary" {
                        summary = Some(msg);
                    }
                } else {
                    raw_tail.push_str(t);
                    raw_tail.push('\n');
                }
            }
        }
        (summary, raw_tail)
    });

    let status = child
        .wait()
        .await
        .map_err(|e| MubError::Launch(format!("restic wait failed: {e}")))?;
    let err_txt = err_task.await.unwrap_or_default();
    let (summary_opt, out_tail) = out_task.await.unwrap_or((None, String::new()));

    if !status.success() {
        return Err(MubError::Launch(format!(
            "restic backup failed on {label} ({status}): {err_txt} {out_tail}"
        )));
    }

    if let Some(s) = summary_opt {
        let packed = if s.data_added_packed > 0 {
            s.data_added_packed
        } else {
            s.data_added
        };
        let snap_id: String = s.snapshot_id.chars().take(8).collect();
        Ok((snap_id, s.total_bytes_processed, packed))
    } else {
        Ok(("ok".to_string(), 0, 0))
    }
}

/// Run `restic backup` on all selected queue items with producer-consumer parallel unzipping,
/// live streaming progress, pause/resume support, and disk free-space guards.
pub async fn run_archive_queue(
    cfg: ArchiveRepoConfig,
    tools_dir: PathBuf,
    default_staging: PathBuf,
    items: Vec<ArchiveQueueItem>,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    if cfg.engine == ArchiveEngine::Soho {
        run_soho_archive_queue(cfg, items, pause, cancel, progress_tx).await;
        return;
    }

    let selected: Vec<ArchiveQueueItem> = items.into_iter().filter(|i| i.selected).collect();
    let total = selected.len();
    if total == 0 {
        let _ = progress_tx.send(ArchiveProgressEvent::Completed {
            processed: 0,
            total_raw: 0,
            total_packed_added: 0,
            cancelled: false,
        });
        return;
    }

    let Some(local_repo) = cfg.local_repo_path.clone() else {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "Archiving requires a configured Local Repository path.".into(),
        ));
        return;
    };

    if let Err(e) = init_local_repo(&tools_dir, &local_repo, &cfg.password).await {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
            "Failed to initialize repository: {e}"
        )));
        return;
    }

    let base_staging = cfg.effective_staging_dir(&default_staging);
    let staging_dir = match prepare_run_staging_root(&base_staging) {
        Ok(r) => r,
        Err(e) => {
            let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                "Failed to prepare staging dir {}: {e}",
                base_staging.display()
            )));
            return;
        }
    };

    let effective_workers: usize = if cfg.unzip_workers == 0 {
        let free = available_disk_bytes(&staging_dir).unwrap_or(0);
        if free > 50 * 1024 * 1024 * 1024 { 2 } else { 1 }
    } else {
        (cfg.unzip_workers as usize).clamp(1, 4)
    };

    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
        "Pipeline started: {total} item(s), unzip_workers={effective_workers}, staging={}",
        staging_dir.display()
    )));

    struct PreparedSlot {
        index: usize,
        item: ArchiveQueueItem,
        slot_dir: PathBuf,
        ts_str: String,
        elapsed_extract: f64,
        _permit: tokio::sync::OwnedSemaphorePermit,
    }

    let sem = Arc::new(Semaphore::new(effective_workers));
    let (slot_tx, mut slot_rx) =
        mpsc::channel::<tokio::task::JoinHandle<Result<Option<PreparedSlot>>>>(effective_workers);

    let staging_prod = staging_dir.clone();
    let pause_prod = Arc::clone(&pause);
    let cancel_prod = Arc::clone(&cancel);
    let ptx_prod = progress_tx.clone();

    let producer = tokio::spawn(async move {
        for (idx_zero, item) in selected.into_iter().enumerate() {
            let index = idx_zero + 1;
            if cancel_prod.load(Ordering::Relaxed) {
                break;
            }
            while pause_prod.load(Ordering::Relaxed) {
                if cancel_prod.load(Ordering::Relaxed) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if cancel_prod.load(Ordering::Relaxed) {
                break;
            }

            if item.mode == ArchiveItemMode::EmptySkip {
                let handle = tokio::spawn(async move { Ok(None) });
                let _ = ptx_prod.send(ArchiveProgressEvent::ItemSkipped {
                    index,
                    total,
                    label: item.label,
                    reason: "empty directory".into(),
                });
                if slot_tx.send(handle).await.is_err() {
                    break;
                }
                continue;
            }

            let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                break;
            };

            // Backpressure guard: wait for staging drive space if multiple slots are active.
            let needed_bytes = item
                .total_source_bytes
                .saturating_mul(3)
                .saturating_div(2)
                .saturating_add(15 * 1024 * 1024 * 1024);
            loop {
                if cancel_prod.load(Ordering::Relaxed) {
                    break;
                }
                let Some(free_b) = available_disk_bytes(&staging_prod) else {
                    break;
                };
                if free_b >= needed_bytes || sem.available_permits() + 1 >= effective_workers {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }

            if cancel_prod.load(Ordering::Relaxed) {
                break;
            }

            let slot_dir = staging_prod.join(format!("slot_{index}"));
            let pause_w = Arc::clone(&pause_prod);
            let cancel_w = Arc::clone(&cancel_prod);
            let ptx_w = ptx_prod.clone();
            let handle = tokio::spawn(async move {
                let _ = ptx_w.send(ArchiveProgressEvent::Stage {
                    index,
                    total,
                    label: item.label.clone(),
                    message: format!("Extracting {}...", item.label),
                });
                let t0 = Instant::now();
                let item_c = item.clone();
                let slot_c = slot_dir.clone();
                let res = tokio::task::spawn_blocking(move || {
                    stage_queue_item(&item_c, &slot_c, &pause_w, &cancel_w, Some(&ptx_w))
                })
                .await
                .map_err(|e| MubError::Launch(format!("Extract task panicked: {e}")))?;
                match res {
                    Ok(ts_str) => Ok(Some(PreparedSlot {
                        index,
                        item,
                        slot_dir,
                        ts_str,
                        elapsed_extract: t0.elapsed().as_secs_f64(),
                        _permit: permit,
                    })),
                    Err(e) => {
                        let _ = remove_staging_slot(&slot_dir);
                        Err(e)
                    }
                }
            });

            if slot_tx.send(handle).await.is_err() {
                break;
            }
        }
    });

    let mut processed = 0usize;
    let mut total_raw = 0u64;
    let mut total_packed_added = 0u64;
    let mut was_cancelled = false;

    while let Some(handle) = slot_rx.recv().await {
        if cancel.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }
        let prepared = match handle.await {
            Ok(Ok(Some(p))) => p,
            Ok(Ok(None)) => continue,
            Ok(Err(e)) => {
                if cancel.load(Ordering::Relaxed) {
                    was_cancelled = true;
                    break;
                }
                let _ = remove_dir_all_with_retry(&staging_dir);
                let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                return;
            }
            Err(e) => {
                let _ = remove_dir_all_with_retry(&staging_dir);
                let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                    "Extraction join error: {e}"
                )));
                return;
            }
        };

        // Respect pause before starting Restic commit
        while pause.load(Ordering::Relaxed) {
            if cancel.load(Ordering::Relaxed) {
                was_cancelled = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if was_cancelled || cancel.load(Ordering::Relaxed) {
            let _ = remove_staging_slot(&prepared.slot_dir);
            was_cancelled = true;
            break;
        }

        if let Some(free_bytes) = available_disk_bytes(&local_repo) {
            let free_gb = free_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            if free_gb < cfg.min_free_gb {
                let _ = remove_staging_slot(&prepared.slot_dir);
                let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                    "Paused: free space at {} is {free_gb:.1} GB (below min_free_gb={:.1} GB).",
                    local_repo.display(),
                    cfg.min_free_gb
                )));
                return;
            }
        }

        let _ = progress_tx.send(ArchiveProgressEvent::Stage {
            index: prepared.index,
            total,
            label: prepared.item.label.clone(),
            message: format!("Deduplicating {} with Restic...", prepared.item.label),
        });

        let restic_start = Instant::now();
        let res = run_restic_backup_streaming(
            &tools_dir,
            &local_repo,
            &cfg.password,
            &prepared.slot_dir,
            &cfg.project_tag,
            &prepared.item.label,
            &prepared.ts_str,
            &progress_tx,
        )
        .await;

        let _ = remove_staging_slot(&prepared.slot_dir);

        let (snap_id, raw_bytes, packed_added) = match res {
            Ok(vals) => vals,
            Err(e) => {
                let _ = remove_dir_all_with_retry(&staging_dir);
                let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                return;
            }
        };

        let raw_final = if raw_bytes > 0 {
            raw_bytes
        } else {
            prepared.item.total_source_bytes
        };
        processed += 1;
        total_raw = total_raw.saturating_add(raw_final);
        total_packed_added = total_packed_added.saturating_add(packed_added);

        let _ = progress_tx.send(ArchiveProgressEvent::ItemFinished {
            index: prepared.index,
            total,
            label: prepared.item.label,
            mode: prepared.item.mode,
            snapshot_id: snap_id,
            raw_bytes: raw_final,
            packed_added,
            elapsed_secs: prepared.elapsed_extract + restic_start.elapsed().as_secs_f64(),
        });
    }

    let _ = producer.await;
    let _ = remove_dir_all_with_retry(&staging_dir);

    let _ = progress_tx.send(ArchiveProgressEvent::Completed {
        processed,
        total_raw,
        total_packed_added,
        cancelled: was_cancelled || cancel.load(Ordering::Relaxed),
    });
}

async fn run_soho_archive_queue(
    cfg: ArchiveRepoConfig,
    items: Vec<ArchiveQueueItem>,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    let selected: Vec<ArchiveQueueItem> = items.into_iter().filter(|i| i.selected).collect();
    let total = selected.len();
    if total == 0 {
        let _ = progress_tx.send(ArchiveProgressEvent::Completed {
            processed: 0,
            total_raw: 0,
            total_packed_added: 0,
            cancelled: false,
        });
        return;
    }

    let Some(local_repo) = cfg.local_repo_path.clone() else {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "Archiving requires a configured Local Repository path.".into(),
        ));
        return;
    };

    if let Err(e) = init_local_soho_repo(&local_repo) {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
            "Failed to initialize Soho repository: {e}"
        )));
        return;
    }

    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
        "Soho pipeline started: {total} item(s), mode={}, repo={}",
        cfg.soho_mode.as_str(),
        local_repo.display()
    )));

    let mut processed = 0usize;
    let mut total_raw = 0u64;
    let mut total_packed_added = 0u64;
    let mut was_cancelled = false;

    for (idx_zero, item) in selected.into_iter().enumerate() {
        let index = idx_zero + 1;
        if cancel.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }
        while pause.load(Ordering::Relaxed) {
            if cancel.load(Ordering::Relaxed) {
                was_cancelled = true;
                break;
            }
            let _ = progress_tx.send(ArchiveProgressEvent::Paused(true));
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        let _ = progress_tx.send(ArchiveProgressEvent::Paused(false));
        if was_cancelled || cancel.load(Ordering::Relaxed) {
            was_cancelled = true;
            break;
        }

        if item.mode == ArchiveItemMode::EmptySkip {
            let _ = progress_tx.send(ArchiveProgressEvent::ItemSkipped {
                index,
                total,
                label: item.label,
                reason: "empty directory".into(),
            });
            continue;
        }

        // Collect (snapshot_id, input_path) pairs for this item.
        // Soho reads .zip files and world folders directly without staging!
        let mut inputs: Vec<(String, PathBuf)> = Vec::new();
        let base_id = sanitize_filename(&item.label);
        if let Some(p) = &item.primary_zip {
            inputs.push((base_id.clone(), p.clone()));
            for sec in &item.secondary_world_zips {
                let stem = sec
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(sanitize_filename)
                    .unwrap_or_else(|| "extra".into());
                inputs.push((format!("{base_id}__{stem}"), sec.clone()));
            }
        } else if let Some(dir) = &item.fallback_world_dir {
            inputs.push((base_id.clone(), dir.clone()));
        } else {
            let _ = progress_tx.send(ArchiveProgressEvent::ItemSkipped {
                index,
                total,
                label: item.label,
                reason: "no world folder or .zip found for Soho".into(),
            });
            continue;
        }

        let _ = progress_tx.send(ArchiveProgressEvent::Stage {
            index,
            total,
            label: item.label.clone(),
            message: format!("Soho backing up {} ({})...", item.label, cfg.soho_mode.as_str()),
        });

        let mut item_raw = 0u64;
        let mut item_packed = 0u64;
        let mut item_secs = 0.0f64;
        let mut last_snap_id = String::new();
        let mut item_failed = false;

        let sub_total = inputs.len().max(1);
        for (sub_idx, (snap_id, src_path)) in inputs.into_iter().enumerate() {
            let repo_clone = local_repo.clone();
            let cancel_clone = Arc::clone(&cancel);
            let ptx = progress_tx.clone();
            let label_clone = item.label.clone();
            let mode = cfg.soho_mode;
            let snap_id_clone = snap_id.clone();

            let res = tokio::task::spawn_blocking(move || {
                let mut last_pct = -1.0f32;
                soho::backup_snapshot(
                    &repo_clone,
                    &src_path,
                    snap_id_clone,
                    mode,
                    Some(&cancel_clone),
                    &mut |done, count| {
                        let sub_frac = if count == 0 {
                            1.0
                        } else {
                            done as f32 / count as f32
                        };
                        let pct = ((sub_idx as f32 + sub_frac) / sub_total as f32).clamp(0.0, 1.0);
                        if (pct - last_pct).abs() >= 0.02 || done == count {
                            last_pct = pct;
                            let _ = ptx.send(ArchiveProgressEvent::ItemProgress {
                                label: label_clone.clone(),
                                phase: "SOHO".to_string(),
                                percent: pct,
                                detail: format!("{done}/{count} files"),
                            });
                        }
                    },
                )
            })
            .await;

            match res {
                Ok(Ok(report)) => {
                    item_raw = item_raw.saturating_add(report.world_bytes);
                    item_packed = item_packed.saturating_add(report.new_bytes + report.parity_bytes);
                    item_secs += report.seconds;
                    last_snap_id = report.id.clone();
                    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                        "[soho] {} -> {} new={}, parity={}, objects={}, reused={}, chunks={}, {:.2}s",
                        report.id,
                        item.label,
                        report.new_bytes,
                        report.parity_bytes,
                        report.objects,
                        report.reused_files,
                        report.scanned_chunks,
                        report.seconds
                    )));
                }
                Ok(Err(e)) => {
                    let msg = format!("{e:#}");
                    if msg.contains("cancelled") {
                        was_cancelled = true;
                    } else if msg.contains("duplicate snapshot") {
                        let _ = progress_tx.send(ArchiveProgressEvent::ItemSkipped {
                            index,
                            total,
                            label: item.label.clone(),
                            reason: format!("snapshot '{snap_id}' already exists"),
                        });
                    } else {
                        let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                            "Soho backup failed for {}: {msg}",
                            item.label
                        )));
                    }
                    item_failed = true;
                    break;
                }
                Err(e) => {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Soho worker panicked for {}: {e}",
                        item.label
                    )));
                    item_failed = true;
                    break;
                }
            }
        }

        if was_cancelled {
            break;
        }
        if item_failed {
            continue;
        }

        processed += 1;
        total_raw = total_raw.saturating_add(item_raw);
        total_packed_added = total_packed_added.saturating_add(item_packed);

        let _ = progress_tx.send(ArchiveProgressEvent::ItemFinished {
            index,
            total,
            label: item.label,
            mode: item.mode,
            snapshot_id: last_snap_id,
            raw_bytes: item_raw,
            packed_added: item_packed,
            elapsed_secs: item_secs,
        });
    }

    if processed > 0 && cfg.soho_auto_index && !was_cancelled {
        let _ = progress_tx.send(ArchiveProgressEvent::Log(
            "Building Soho restore index...".into(),
        ));
        let repo_clone = local_repo.clone();
        match tokio::task::spawn_blocking(move || soho::index_repo(&repo_clone)).await {
            Ok(Ok(idx)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Soho index ready ({} generation(s), mapped={}).",
                    idx.generations, idx.has_mapped_index
                )));
            }
            Ok(Err(e)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Warning: Soho index failed: {e}"
                )));
            }
            Err(e) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Warning: Soho index task panicked: {e}"
                )));
            }
        }
    }

    let _ = progress_tx.send(ArchiveProgressEvent::Completed {
        processed,
        total_raw,
        total_packed_added,
        cancelled: was_cancelled || cancel.load(Ordering::Relaxed),
    });
}

/// Sync the local Restic repository up to Google Drive via `rclone copy` (non-destructive).
pub async fn sync_repo_to_gdrive(
    tools_dir: PathBuf,
    cfg: ArchiveRepoConfig,
    cancel: Arc<AtomicBool>,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    let Some(local_repo) = cfg.local_repo_path.as_ref() else {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "Cannot sync: no Local Repository path configured.".into(),
        ));
        return;
    };
    let Some(remote_raw) = cfg
        .rclone_remote
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "Cannot sync: no Google Drive rclone remote configured.".into(),
        ));
        return;
    };

    let remote = strip_rclone_prefix(remote_raw);
    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
        "Starting rclone copy {} -> {}",
        local_repo.display(),
        remote
    )));

    let mut cmd = rclone_command(&tools_dir);
    cmd.args([
        "copy",
        &local_repo.to_string_lossy(),
        remote,
        "--transfers",
        "4",
        "--checkers",
        "8",
        "--drive-chunk-size",
        "64M",
        "--drive-stop-on-upload-limit",
        "--fast-list",
        "--stats",
        "2s",
        "--stats-one-line",
        "-v",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                "Failed to spawn rclone: {e}"
            )));
            return;
        }
    };

    let stderr = child.stderr.take();
    let tx_err = progress_tx.clone();
    let err_task = tokio::spawn(async move {
        if let Some(se) = stderr {
            let mut lines = BufReader::new(se).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if !t.is_empty() {
                    let _ = tx_err.send(ArchiveProgressEvent::SyncProgress {
                        line: t.to_string(),
                    });
                    let _ = tx_err.send(ArchiveProgressEvent::Log(format!("[rclone] {t}")));
                }
            }
        }
    });

    let mut cancelled = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill().await;
            cancelled = true;
            break;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = err_task.await;
                if !status.success() {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "rclone copy exited with status {status}"
                    )));
                    return;
                }
                break;
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(250)).await,
            Err(e) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                    "rclone wait failed: {e}"
                )));
                return;
            }
        }
    }

    let _ = progress_tx.send(ArchiveProgressEvent::SyncCompleted { cancelled });
}

fn zip_options_for_file(path: &Path) -> SimpleFileOptions {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let already_compressed = matches!(
        ext.as_deref(),
        Some(
            "mca"
                | "mcr"
                | "gz"
                | "zip"
                | "jar"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "ogg"
                | "xz"
                | "zst"
                | "lz4"
                | "bz2"
        )
    );
    if already_compressed {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    } else {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1))
    }
}

fn zip_directory(src_dir: &Path, zip_path: &Path) -> Result<()> {
    if let Some(parent) = zip_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(zip_path)?;
    let mut zip = ZipWriter::new(file);
    let dir_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    let mut stack = vec![src_dir.to_path_buf()];
    let mut buf = vec![0u8; 256 * 1024];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)?
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for p in entries {
            let rel = p
                .strip_prefix(src_dir)
                .map_err(|e| MubError::Launch(e.to_string()))?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if p.is_dir() {
                zip.add_directory(format!("{rel_str}/"), dir_opts)?;
                stack.push(p);
            } else {
                zip.start_file(rel_str, zip_options_for_file(&p))?;
                let mut f = File::open(&p)?;
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    zip.write_all(&buf[..n])?;
                }
            }
        }
    }
    zip.finish()?;
    Ok(())
}

fn unique_child_dir(parent: &Path, base_name: &str) -> PathBuf {
    let candidate = parent.join(base_name);
    if !candidate.exists() {
        return candidate;
    }
    for n in 2..1000 {
        let c = parent.join(format!("{base_name}_{n}"));
        if !c.exists() {
            return c;
        }
    }
    parent.join(format!("{base_name}_{}", Uuid::new_v4()))
}

#[allow(clippy::too_many_arguments)]
async fn run_restic_restore_streaming(
    tools_dir: &Path,
    repo_target: &str,
    password: &str,
    source: RepoSource,
    snap_id: &str,
    target_dir: &Path,
    world_only: bool,
    label: &str,
    progress_scale: f32,
    progress_tx: &mpsc::UnboundedSender<ArchiveProgressEvent>,
) -> Result<()> {
    let mut cmd = restic_command(tools_dir, repo_target, password);
    cmd.args([
        "restore",
        snap_id,
        "--target",
        &target_dir.to_string_lossy(),
        "--json",
    ]);
    if world_only {
        cmd.args(["--include", "/world"]);
    }
    if source == RepoSource::Local {
        cmd.args(["-o", "local.connections=8"]);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| MubError::Launch(format!("Failed to run restic restore: {e}")))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let tx_err = progress_tx.clone();
    let err_task = tokio::spawn(async move {
        let mut captured = String::new();
        if let Some(se) = stderr {
            let mut lines = BufReader::new(se).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if !t.is_empty() {
                    captured.push_str(t);
                    captured.push('\n');
                    let _ = tx_err.send(ArchiveProgressEvent::Log(format!("[restic] {t}")));
                }
            }
        }
        captured
    });

    let tx_out = progress_tx.clone();
    let label_owned = label.to_string();
    let out_task = tokio::spawn(async move {
        let mut summary: Option<ResticJsonMsg> = None;
        let mut raw_tail = String::new();
        if let Some(so) = stdout {
            let mut lines = BufReader::new(so).lines();
            let mut last_status = Instant::now() - Duration::from_secs(1);
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                if t.starts_with('{')
                    && let Ok(msg) = serde_json::from_str::<ResticJsonMsg>(t)
                {
                    if msg.message_type == "status" {
                        if last_status.elapsed() >= Duration::from_millis(200) {
                            last_status = Instant::now();
                            let p = (msg.percent_done as f32).clamp(0.0, 1.0) * progress_scale;
                            let detail = if msg.total_bytes > 0 || msg.total_files > 0 {
                                format!(
                                    "{} / {} · {}/{} files",
                                    fmt_bytes_short(msg.bytes_restored),
                                    fmt_bytes_short(msg.total_bytes),
                                    msg.files_restored,
                                    msg.total_files
                                )
                            } else {
                                "Restoring...".to_string()
                            };
                            let _ = tx_out.send(ArchiveProgressEvent::ItemProgress {
                                label: label_owned.clone(),
                                phase: "RESTORE".to_string(),
                                percent: p,
                                detail,
                            });
                        }
                    } else if msg.message_type == "summary" {
                        summary = Some(msg);
                    } else if msg.message_type == "error" {
                        raw_tail.push_str(t);
                        raw_tail.push('\n');
                    }
                } else {
                    raw_tail.push_str(t);
                    raw_tail.push('\n');
                }
            }
        }
        (summary, raw_tail)
    });

    let status = child
        .wait()
        .await
        .map_err(|e| MubError::Launch(format!("Failed to wait on restic restore: {e}")))?;
    let err_txt = err_task.await.unwrap_or_default();
    let (summary_opt, out_tail) = out_task.await.unwrap_or((None, String::new()));

    if !status.success() {
        return Err(MubError::Launch(format!(
            "restic restore failed on {label}: {err_txt} {out_tail}"
        )));
    }

    if let Some(s) = summary_opt {
        let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
            "restic restore {label}: {} across {}/{} files",
            fmt_bytes_short(s.bytes_restored),
            s.files_restored,
            s.total_files
        )));
    }
    Ok(())
}

/// Rebuild one or more snapshots from Local or Google Drive into a folder, a `.zip`, or an instance's `saves/`.
pub async fn rebuild_snapshots(
    tools_dir: PathBuf,
    cfg: ArchiveRepoConfig,
    source: RepoSource,
    snapshots: Vec<ArchiveSnapshot>,
    scope: RebuildScope,
    target: RebuildTarget,
    default_staging: PathBuf,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    if cfg.engine == ArchiveEngine::Soho {
        rebuild_soho_snapshots(cfg, source, snapshots, target, progress_tx).await;
        return;
    }

    let repo_target = match cfg.target_for(source) {
        Ok(t) => t,
        Err(e) => {
            let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
            return;
        }
    };

    let base_staging = cfg.effective_staging_dir(&default_staging);
    let staging_dir = match prepare_run_staging_root(&base_staging) {
        Ok(r) => r,
        Err(e) => {
            let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                "Failed to prepare staging dir {}: {e}",
                base_staging.display()
            )));
            return;
        }
    };
    let total = snapshots.len();
    let mut output_paths: Vec<PathBuf> = Vec::new();

    for (idx_zero, snap) in snapshots.into_iter().enumerate() {
        let index = idx_zero + 1;
        let label = sanitize_filename(snap.display_label());
        let _ = progress_tx.send(ArchiveProgressEvent::Stage {
            index,
            total,
            label: label.clone(),
            message: format!("Restoring {} ({})...", label, snap.short_id),
        });
        let _ = progress_tx.send(ArchiveProgressEvent::ItemProgress {
            label: label.clone(),
            phase: "RESTORE".to_string(),
            percent: 0.0,
            detail: format!("restic restore {}", snap.short_id),
        });

        let world_only = scope == RebuildScope::WorldOnly;

        match &target {
            RebuildTarget::ExtractToFolder(dest_root) => {
                let out_dir = unique_child_dir(dest_root, &label);
                if let Err(e) = fs::create_dir_all(&out_dir) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to create {}: {e}",
                        out_dir.display()
                    )));
                    return;
                }
                if let Err(e) = run_restic_restore_streaming(
                    &tools_dir,
                    &repo_target,
                    &cfg.password,
                    source,
                    &snap.id,
                    &out_dir,
                    world_only,
                    &label,
                    1.0,
                    &progress_tx,
                )
                .await
                {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Restored {label} -> {}",
                    out_dir.display()
                )));
                output_paths.push(out_dir);
            }
            RebuildTarget::ExportAsZip(dest_dir) => {
                let slot = staging_dir.join(format!("slot_rebuild_{index}"));
                if let Err(e) = clean_staging_dir(&slot) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }
                let restore_dir = slot.join("restore");
                if let Err(e) = fs::create_dir_all(&restore_dir) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }

                if let Err(e) = run_restic_restore_streaming(
                    &tools_dir,
                    &repo_target,
                    &cfg.password,
                    source,
                    &snap.id,
                    &restore_dir,
                    world_only,
                    &label,
                    0.7,
                    &progress_tx,
                )
                .await
                {
                    let _ = remove_staging_slot(&slot);
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }

                let zip_source =
                    if scope == RebuildScope::WorldOnly && restore_dir.join("world").is_dir() {
                        restore_dir.join("world")
                    } else {
                        restore_dir.clone()
                    };
                let mut zip_path = dest_dir.join(format!("{label}.zip"));
                if zip_path.exists() {
                    zip_path = dest_dir.join(format!("{label}_{}.zip", snap.short_id));
                }

                let _ = progress_tx.send(ArchiveProgressEvent::ItemProgress {
                    label: label.clone(),
                    phase: "ZIP".to_string(),
                    percent: 0.7,
                    detail: format!("Compressing {}", zip_path.display()),
                });

                let zp_clone = zip_path.clone();
                let z_res =
                    tokio::task::spawn_blocking(move || zip_directory(&zip_source, &zp_clone)).await;
                let _ = remove_staging_slot(&slot);

                match z_res {
                    Ok(Ok(())) => {
                        let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                            "Exported zip -> {}",
                            zip_path.display()
                        )));
                        output_paths.push(zip_path);
                    }
                    Ok(Err(e)) => {
                        let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                            "Failed to create zip: {e}"
                        )));
                        return;
                    }
                    Err(e) => {
                        let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                            "Zip task failed: {e}"
                        )));
                        return;
                    }
                }
            }
            RebuildTarget::IntoInstanceSaves {
                saves_dir,
                world_name_prefix,
            } => {
                let slot = staging_dir.join(format!("slot_save_{index}"));
                if let Err(e) = clean_staging_dir(&slot) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }
                let restore_dir = slot.join("restore");
                if let Err(e) = fs::create_dir_all(&restore_dir) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }
                if let Err(e) = run_restic_restore_streaming(
                    &tools_dir,
                    &repo_target,
                    &cfg.password,
                    source,
                    &snap.id,
                    &restore_dir,
                    true,
                    &label,
                    0.9,
                    &progress_tx,
                )
                .await
                {
                    let _ = remove_staging_slot(&slot);
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }

                let src_world = if restore_dir.join("world").is_dir() {
                    restore_dir.join("world")
                } else {
                    restore_dir.clone()
                };
                let unwrapped = unwrap_single_dir(&src_world);
                let prefix = sanitize_filename(world_name_prefix);
                let save_name = if prefix.is_empty() {
                    label.clone()
                } else {
                    format!("{prefix}_{label}")
                };
                if let Err(e) = fs::create_dir_all(saves_dir) {
                    let _ = remove_staging_slot(&slot);
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }
                let final_save = unique_child_dir(saves_dir, &save_name);
                let move_res = move_or_copy_dir(&unwrapped, &final_save);
                let _ = remove_staging_slot(&slot);
                if let Err(e) = move_res {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to write save folder: {e}"
                    )));
                    return;
                }
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "Restored save -> {}",
                    final_save.display()
                )));
                output_paths.push(final_save);
            }
        }
    }

    let _ = remove_dir_all_with_retry(&staging_dir);
    let _ = progress_tx.send(ArchiveProgressEvent::RebuildFinished {
        rebuilt: output_paths.len(),
        output_paths,
    });
}

async fn rebuild_soho_snapshots(
    cfg: ArchiveRepoConfig,
    source: RepoSource,
    snapshots: Vec<ArchiveSnapshot>,
    target: RebuildTarget,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    if source == RepoSource::GoogleDrive {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "Soho restore runs on the local repository. Switch Source to Local.".into(),
        ));
        return;
    }
    let Some(local_repo) = cfg.local_repo_path.clone() else {
        let _ = progress_tx.send(ArchiveProgressEvent::Error(
            "No local repository path configured.".into(),
        ));
        return;
    };

    let total = snapshots.len();
    let mut output_paths: Vec<PathBuf> = Vec::new();

    for (idx_zero, snap) in snapshots.into_iter().enumerate() {
        let index = idx_zero + 1;
        let label = sanitize_filename(snap.display_label());
        let _ = progress_tx.send(ArchiveProgressEvent::Stage {
            index,
            total,
            label: label.clone(),
            message: format!("Soho restoring {}...", snap.id),
        });

        let (dst, zip_out, is_instance_saves) = match &target {
            RebuildTarget::ExtractToFolder(dest_root) => {
                if let Err(e) = fs::create_dir_all(dest_root) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to create {}: {e}",
                        dest_root.display()
                    )));
                    return;
                }
                (unique_child_dir(dest_root, &label), false, false)
            }
            RebuildTarget::ExportAsZip(dest_dir) => {
                if let Err(e) = fs::create_dir_all(dest_dir) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to create {}: {e}",
                        dest_dir.display()
                    )));
                    return;
                }
                let mut zip_path = dest_dir.join(format!("{label}.zip"));
                if zip_path.exists() {
                    zip_path = dest_dir.join(format!("{label}_{}.zip", snap.short_id));
                }
                (zip_path, true, false)
            }
            RebuildTarget::IntoInstanceSaves {
                saves_dir,
                world_name_prefix,
            } => {
                if let Err(e) = fs::create_dir_all(saves_dir) {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "Failed to create {}: {e}",
                        saves_dir.display()
                    )));
                    return;
                }
                let prefix = sanitize_filename(world_name_prefix);
                let save_name = if prefix.is_empty() {
                    label.clone()
                } else {
                    format!("{prefix}_{label}")
                };
                (unique_child_dir(saves_dir, &save_name), false, true)
            }
        };

        let repo_clone = local_repo.clone();
        let snap_id = snap.id.clone();
        let dst_clone = dst.clone();
        let ptx = progress_tx.clone();
        let label_clone = label.clone();

        let res = tokio::task::spawn_blocking(move || {
            let mut last_pct = -1.0f32;
            soho::restore_snapshot(
                &repo_clone,
                &snap_id,
                &dst_clone,
                zip_out,
                None,
                &mut |done, count| {
                    let pct = if count == 0 {
                        1.0
                    } else {
                        (done as f32 / count as f32).clamp(0.0, 1.0)
                    };
                    if (pct - last_pct).abs() >= 0.02 || done == count {
                        last_pct = pct;
                        let _ = ptx.send(ArchiveProgressEvent::ItemProgress {
                            label: label_clone.clone(),
                            phase: "RESTORE".to_string(),
                            percent: pct,
                            detail: format!("{done}/{count} files"),
                        });
                    }
                },
            )
        })
        .await;

        match res {
            Ok(Ok(())) => {
                // If restoring into instance saves/ and the snapshot wrapped the world in a single folder,
                // unwrap one level so Minecraft sees saves/<name>/level.dat directly.
                if is_instance_saves && !dst.join("level.dat").is_file() {
                    let inner = unwrap_single_dir(&dst);
                    if inner != dst && inner.join("level.dat").is_file() {
                        let tmp = dst.with_extension("soho_unwrap_tmp");
                        if move_or_copy_dir(&inner, &tmp).is_ok() {
                            let _ = fs::remove_dir_all(&dst);
                            let _ = move_or_copy_dir(&tmp, &dst);
                        }
                    }
                }
                let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                    "[soho] Restored {} -> {}",
                    snap.id,
                    dst.display()
                )));
                output_paths.push(dst);
            }
            Ok(Err(e)) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                    "Soho restore failed for {}: {e}",
                    snap.id
                )));
                return;
            }
            Err(e) => {
                let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                    "Soho restore task panicked: {e}"
                )));
                return;
            }
        }
    }

    let _ = progress_tx.send(ArchiveProgressEvent::RebuildFinished {
        rebuilt: output_paths.len(),
        output_paths,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let f = File::create(path).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn resolve_tool_binary_prefers_tools_dir() {
        let dir = std::env::temp_dir().join(format!("mub_tools_res_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let bin_name = if cfg!(windows) { "restic.exe" } else { "restic" };
        // Before file exists -> falls back to bare name
        assert_eq!(resolve_tool_binary("restic", &dir), PathBuf::from(bin_name));
        // After file exists -> resolves inside tools_dir
        let managed = dir.join(bin_name);
        fs::write(&managed, b"stub").unwrap();
        assert_eq!(resolve_tool_binary("restic", &dir), managed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mub_arch_store_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("archives.json");

        let mut store = ArchiveRepoStore::default();
        let mut cfg = ArchiveRepoConfig::new(
            "bestes_projekt_1_18",
            "bestes_projekt_1_18",
            Some(dir.join("repo")),
            "528491",
            Some("gdrive:Minecraft/Bestes_projekt/Timelapse/Worlds/restic_repo".into()),
        );
        cfg.source_world_folder = Some(dir.join("worlds"));
        cfg.unzip_workers = 2;
        let id = cfg.id.clone();
        store.upsert(cfg);
        store.save(&file).unwrap();

        let loaded = ArchiveRepoStore::load(&file).unwrap();
        assert_eq!(loaded.repos.len(), 1);
        let r = loaded.get(&id).unwrap();
        assert_eq!(r.name, "bestes_projekt_1_18");
        assert_eq!(r.password, "528491");
        assert_eq!(r.unzip_workers, 2);
        assert!(r.has_local());
        assert!(r.has_remote());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scanner_classifies_standard_multizip_and_empty_days() {
        let dir = std::env::temp_dir().join(format!("mub_arch_scan_{}", Uuid::new_v4()));
        let worlds = dir.join("worlds");
        fs::create_dir_all(&worlds).unwrap();

        create_test_zip(
            &worlds.join("Day_2").join("world (2).zip"),
            &[
                ("world (2)/world/level.dat", b"level2"),
                ("world (2)/world/region/r.0.0.mca", b"region2"),
            ],
        );
        fs::write(worlds.join("Day_2").join("frame_02.png"), b"png2").unwrap();

        create_test_zip(
            &worlds.join("Day_10").join("world (10).zip"),
            &[("world/level.dat", b"level10")],
        );
        create_test_zip(
            &worlds.join("Day_10").join("textures.zip"),
            &[("concrete.jpg", b"jpg")],
        );

        fs::create_dir_all(worlds.join("Day_41")).unwrap();
        fs::create_dir_all(worlds.join("Day_170")).unwrap();
        fs::write(worlds.join("Day_170").join("frame_170.png"), b"png170").unwrap();

        let mut existing = HashSet::new();
        existing.insert("Day_2".to_string());

        let items = scan_dropped_paths(&[worlds.clone()], &existing);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].label, "Day_2");
        assert_eq!(items[0].mode, ArchiveItemMode::Standard);
        assert!(items[0].already_in_repo);
        assert!(!items[0].selected);

        assert_eq!(items[1].label, "Day_10");
        assert_eq!(items[1].mode, ArchiveItemMode::MultiZip);
        assert!(items[1].primary_zip.is_some());
        assert_eq!(items[1].non_world_zips.len(), 1);
        assert!(items[1].selected);

        assert_eq!(items[2].label, "Day_41");
        assert_eq!(items[2].mode, ArchiveItemMode::EmptySkip);
        assert!(!items[2].selected);

        assert_eq!(items[3].label, "Day_170");
        assert_eq!(items[3].mode, ArchiveItemMode::RendersOrExtrasOnly);
        assert_eq!(items[3].renders.len(), 1);
        assert!(items[3].selected);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwrap_single_dir_preserves_multidimension_root() {
        let dir = std::env::temp_dir().join(format!("mub_unwrap_{}", Uuid::new_v4()));
        let c1 = dir.join("case1");
        fs::create_dir_all(c1.join("world (44)").join("world").join("region")).unwrap();
        fs::write(c1.join("world (44)").join("world").join("level.dat"), b"x").unwrap();
        let u1 = unwrap_single_dir(&c1);
        assert_eq!(u1, c1.join("world (44)").join("world"));

        let c2 = dir.join("case2");
        fs::create_dir_all(c2.join("archive").join("world").join("region")).unwrap();
        fs::create_dir_all(c2.join("archive").join("world_nether")).unwrap();
        let u2 = unwrap_single_dir(&c2);
        assert_eq!(u2, c2.join("archive"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn end_to_end_restic_backup_and_rebuild() {
        let tools_dir = std::env::temp_dir().join(format!("mub_tools_e2e_{}", Uuid::new_v4()));
        let health = check_tool_health(&tools_dir).await;
        if health.restic_version.is_none() {
            return;
        }

        let dir = std::env::temp_dir().join(format!("mub_e2e_restic_{}", Uuid::new_v4()));
        let worlds = dir.join("worlds");
        let repo = dir.join("restic_repo");
        let staging = dir.join("archive_stage");
        fs::create_dir_all(&worlds).unwrap();

        let shared_region = vec![b'R'; 128 * 1024];
        create_test_zip(
            &worlds.join("Day_01").join("world (1).zip"),
            &[
                ("world (1)/world/level.dat", b"day1"),
                ("world (1)/world/region/r.0.0.mca", &shared_region),
            ],
        );
        fs::write(worlds.join("Day_01").join("frame_01.png"), b"png1").unwrap();

        create_test_zip(
            &worlds.join("Day_02").join("world (2).zip"),
            &[
                ("world (2)/world/level.dat", b"day2"),
                ("world (2)/world/region/r.0.0.mca", &shared_region),
            ],
        );

        let mut cfg = ArchiveRepoConfig::new(
            "test_proj",
            "test_proj",
            Some(repo.clone()),
            "testpass123",
            None,
        );
        // Exercise parallel producer-consumer unzip pipeline
        cfg.unzip_workers = 2;

        let items = scan_dropped_paths(&[worlds.clone()], &HashSet::new());
        assert_eq!(items.len(), 2);

        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::unbounded_channel();
        run_archive_queue(
            cfg.clone(),
            tools_dir.clone(),
            staging.clone(),
            items,
            pause,
            cancel,
            tx,
        )
        .await;

        let mut completed_ok = false;
        while let Ok(ev) = rx.try_recv() {
            if let ArchiveProgressEvent::Completed { processed, .. } = ev {
                assert_eq!(processed, 2);
                completed_ok = true;
            }
        }
        assert!(completed_ok);

        let snaps = list_snapshots(&tools_dir, &cfg, RepoSource::Local)
            .await
            .unwrap();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].display_label(), "Day_01");
        assert_eq!(snaps[1].display_label(), "Day_02");

        // Rebuild 1: ExtractToFolder
        let out_folder = dir.join("out_folder");
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        rebuild_snapshots(
            tools_dir.clone(),
            cfg.clone(),
            RepoSource::Local,
            vec![snaps[0].clone()],
            RebuildScope::FullSnapshot,
            RebuildTarget::ExtractToFolder(out_folder.clone()),
            staging.clone(),
            tx1,
        )
        .await;
        let mut rebuilt_folder = None;
        while let Ok(ev) = rx1.try_recv() {
            if let ArchiveProgressEvent::RebuildFinished { output_paths, .. } = ev {
                rebuilt_folder = output_paths.into_iter().next();
            }
        }
        let rf = rebuilt_folder.unwrap();
        assert!(rf.join("world").join("level.dat").is_file());
        assert!(rf.join("renders").join("frame_01.png").is_file());

        // Rebuild 2: ExportAsZip
        let out_zips = dir.join("out_zips");
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        rebuild_snapshots(
            tools_dir.clone(),
            cfg.clone(),
            RepoSource::Local,
            vec![snaps[1].clone()],
            RebuildScope::WorldOnly,
            RebuildTarget::ExportAsZip(out_zips.clone()),
            staging.clone(),
            tx2,
        )
        .await;
        let mut rebuilt_zip = None;
        while let Ok(ev) = rx2.try_recv() {
            if let ArchiveProgressEvent::RebuildFinished { output_paths, .. } = ev {
                rebuilt_zip = output_paths.into_iter().next();
            }
        }
        let rz = rebuilt_zip.unwrap();
        assert!(rz.is_file());
        assert!(inspect_zip_is_world(&rz).unwrap());

        // Rebuild 3: IntoInstanceSaves
        let saves_dir = dir.join("instance_saves");
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        rebuild_snapshots(
            tools_dir,
            cfg.clone(),
            RepoSource::Local,
            vec![snaps[0].clone()],
            RebuildScope::WorldOnly,
            RebuildTarget::IntoInstanceSaves {
                saves_dir: saves_dir.clone(),
                world_name_prefix: "pilot".into(),
            },
            staging,
            tx3,
        )
        .await;
        let mut rebuilt_save = None;
        while let Ok(ev) = rx3.try_recv() {
            if let ArchiveProgressEvent::RebuildFinished { output_paths, .. } = ev {
                rebuilt_save = output_paths.into_iter().next();
            }
        }
        let rs = rebuilt_save.unwrap();
        assert!(rs.join("level.dat").is_file());

        let _ = fs::remove_dir_all(&dir);
    }
}
