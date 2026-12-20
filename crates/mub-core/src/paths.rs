use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::error::{MubError, Result};

/// Centralized directory layout for ModsUndBots.
///
/// Assets, libraries, and version jars are shared across all instances to
/// minimize disk usage when running dozens of player and bot profiles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppPaths {
    pub root: PathBuf,
}

impl AppPaths {
    /// The app data folder; `MUB_HOME` overrides it (separate test setups, portable installs).
    pub fn default_root() -> Result<Self> {
        if let Some(home) = std::env::var_os("MUB_HOME").filter(|h| !h.is_empty()) {
            return Ok(Self {
                root: PathBuf::from(home),
            });
        }
        let proj = ProjectDirs::from("dev", "modsundbots", "ModsUndBots")
            .ok_or_else(|| MubError::Paths("Unable to determine OS app data directory".into()))?;
        Ok(Self {
            root: proj.data_local_dir().to_path_buf(),
        })
    }

    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn accounts_file(&self) -> PathBuf {
        self.root.join("accounts.json")
    }

    pub fn profiles_file(&self) -> PathBuf {
        self.root.join("profiles.json")
    }

    /// Instances started by any mub process (GUI, CLI, MCP) that may still be running.
    pub fn running_file(&self) -> PathBuf {
        self.root.join("running.json")
    }

    pub fn collections_file(&self) -> PathBuf {
        self.root.join("collections.json")
    }

    pub fn settings_file(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    pub fn manhattan_file(&self) -> PathBuf {
        self.root.join("manhattan.json")
    }

    pub fn archives_file(&self) -> PathBuf {
        self.root.join("archives.json")
    }

    pub fn sftp_servers_file(&self) -> PathBuf {
        self.root.join("sftp_servers.json")
    }

    pub fn sftp_known_hosts_file(&self) -> PathBuf {
        self.root.join("sftp_known_hosts.json")
    }

    pub fn server_providers_file(&self) -> PathBuf {
        self.root.join("server_providers.json")
    }

    pub fn webview_data_dir(&self) -> PathBuf {
        self.root.join("webview")
    }

    pub fn archive_staging_dir(&self) -> PathBuf {
        self.root.join("archive_stage")
    }

    pub fn archive_maps_dir(&self) -> PathBuf {
        self.root.join("archive_maps")
    }

    /// Maps of single worlds that are only being looked at, one block store each.
    pub fn quick_maps_dir(&self) -> PathBuf {
        self.root.join("quick_maps")
    }

    pub fn archive_map_store_dir(&self, repo_id: &str) -> PathBuf {
        self.archive_maps_dir().join(repo_id)
    }

    pub fn shared_dir(&self) -> PathBuf {
        self.root.join("shared")
    }

    pub fn assets_dir(&self) -> PathBuf {
        self.shared_dir().join("assets")
    }

    pub fn libraries_dir(&self) -> PathBuf {
        self.shared_dir().join("libraries")
    }

    pub fn versions_dir(&self) -> PathBuf {
        self.shared_dir().join("versions")
    }

    /// Managed Java runtimes auto-provisioned by ModsUndBots (shared across all instances).
    pub fn runtimes_dir(&self) -> PathBuf {
        self.shared_dir().join("runtimes")
    }

    /// Managed CLI tools (restic, rclone) auto-provisioned by ModsUndBots.
    pub fn tools_dir(&self) -> PathBuf {
        self.shared_dir().join("tools")
    }

    pub fn instances_dir(&self) -> PathBuf {
        self.root.join("instances")
    }

    pub fn instance_dir(&self, profile_id: &str) -> PathBuf {
        self.instances_dir().join(profile_id)
    }

    pub fn natives_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join(".natives")
    }

    pub fn mods_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("mods")
    }

    pub fn resourcepacks_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("resourcepacks")
    }

    pub fn shaderpacks_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("shaderpacks")
    }

    pub fn datapacks_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("datapacks")
    }

    pub fn saves_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("saves")
    }

    pub fn screenshots_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("screenshots")
    }

    pub fn config_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("config")
    }

    pub fn logs_dir(&self, profile_id: &str) -> PathBuf {
        self.instance_dir(profile_id).join("logs")
    }

    pub fn icon_cache_dir(&self) -> PathBuf {
        self.shared_dir().join("cache").join("icons")
    }

    pub fn replays_dir(&self) -> PathBuf {
        self.root.join("replays")
    }

    pub fn replays_raw_dir(&self) -> PathBuf {
        self.replays_dir().join("raw")
    }

    pub fn replays_spliced_dir(&self) -> PathBuf {
        self.replays_dir().join("spliced")
    }

    pub fn replays_archive_dir(&self) -> PathBuf {
        self.replays_dir().join("archive")
    }

    pub fn replays_index_file(&self) -> PathBuf {
        self.replays_dir().join("index.json")
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.root,
            &self.shared_dir(),
            &self.assets_dir(),
            &self.libraries_dir(),
            &self.versions_dir(),
            &self.instances_dir(),
            &self.icon_cache_dir(),
            &self.replays_dir(),
            &self.replays_raw_dir(),
            &self.replays_spliced_dir(),
        ] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Create `path` if missing (when it has no extension or doesn't exist) and open it in the OS file manager.
pub fn open_in_file_manager(path: &Path) -> Result<()> {
    if !path.exists() {
        std::fs::create_dir_all(path)?;
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer").arg(path).spawn()?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(path).spawn()?;
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(path).spawn()?;
    }

    Ok(())
}

/// Open an HTTP/HTTPS URL in the user's default web browser.
pub fn open_url_in_browser(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err(MubError::Launch(format!(
            "Refusing to open non-HTTP URL: {trimmed}"
        )));
    }

    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("cmd");
        crate::fs_util::configure_background_std_command(&mut cmd);
        cmd.args(["/C", "start", "", trimmed]).spawn()?;
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(trimmed).spawn()?;
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(trimmed)
            .spawn()?;
    }

    Ok(())
}

/// Launch the companion `mub-webview` helper window for an HTTP/HTTPS panel URL.
/// Falls back to the system default browser if `mub-webview` is not installed next to this binary.
pub fn open_url_in_webview(url: &str, title: &str, data_dir: &Path) -> Result<()> {
    let trimmed = url.trim();
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err(MubError::Launch(format!(
            "Refusing to open non-HTTP URL: {trimmed}"
        )));
    }

    let bin_name = if cfg!(windows) {
        "mub-webview.exe"
    } else {
        "mub-webview"
    };
    let candidate = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(bin_name)));

    let helper_path = candidate
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(bin_name));

    let mut cmd = std::process::Command::new(&helper_path);
    cmd.args(["--url", trimmed, "--title", title, "--data-dir"])
        .arg(data_dir);
    crate::fs_util::configure_background_std_command(&mut cmd);

    match cmd.spawn() {
        Ok(_) => Ok(()),
        Err(_) => open_url_in_browser(trimmed),
    }
}
