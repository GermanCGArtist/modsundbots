use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use mub_base::error::{MubError, Result};
use mub_base::fs_util;

use super::{RepoSource, SohoBackupMode, normalize_rclone_repo_target};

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
fn map_auto_ingest_default() -> bool {
    true
}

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
    /// Optional linked existing source folder (e.g. `C:\mc_archives\my_world\worlds`) for 1-click re-scan.
    #[serde(default)]
    pub source_world_folder: Option<PathBuf>,
    /// Unzip concurrency: `0` = Auto (2 if staging has >50 GB free, else 1), or `1..=4` manual.
    #[serde(default)]
    pub unzip_workers: u8,
    /// Optional custom Claudius map block-store directory (defaults to `<MUB_HOME>/archive_maps/<repo_id>`).
    #[serde(default)]
    pub map_store_path: Option<PathBuf>,
    /// Optional Minecraft client `.jar` path used by Claudius to color blocks for this archive's map.
    #[serde(default)]
    pub map_jar_path: Option<PathBuf>,
    /// Optional resource pack `.zip` or folder overlays for Claudius map rendering.
    #[serde(default)]
    pub map_resource_packs: Vec<PathBuf>,
    /// The region selected on the map for export: two corners `[x0, z0, x1, z1]` in blocks.
    #[serde(default)]
    pub map_selection: Option<[i32; 4]>,
    /// Add each world to the Claudius map store right after it is backed up.
    #[serde(default = "map_auto_ingest_default")]
    pub map_auto_ingest: bool,
    /// Optional linked SFTP server profile id for downloading world backups from a remote server.
    #[serde(default)]
    pub default_sftp_server_id: Option<String>,
    /// Optional default remote path on the linked SFTP server for this archive.
    #[serde(default)]
    pub default_sftp_remote_path: Option<String>,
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
            map_store_path: None,
            map_jar_path: None,
            map_resource_packs: Vec::new(),
            map_selection: None,
            map_auto_ingest: true,
            default_sftp_server_id: None,
            default_sftp_remote_path: None,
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
            map_store_path: None,
            map_jar_path: None,
            map_resource_packs: Vec::new(),
            map_selection: None,
            map_auto_ingest: true,
            default_sftp_server_id: None,
            default_sftp_remote_path: None,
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

    pub fn effective_map_store_dir(&self, paths: &mub_base::paths::AppPaths) -> PathBuf {
        self.map_store_path
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .unwrap_or_else(|| paths.archive_map_store_dir(&self.id))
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
    #[serde(default)]
    pub favorite_repo_id: Option<String>,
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
        fs_util::atomic_write_json(path, self)
    }

    pub fn startup_repo(&self) -> Option<&ArchiveRepoConfig> {
        self.favorite_repo_id
            .as_deref()
            .and_then(|id| self.get(id))
            .or_else(|| self.repos.first())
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
        if self.favorite_repo_id.as_deref() == Some(id) {
            self.favorite_repo_id = None;
        }
        self.repos.len() != before
    }
}
