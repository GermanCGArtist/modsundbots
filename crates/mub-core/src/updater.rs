use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use reqwest::header::{ACCEPT, AUTHORIZATION, USER_AGENT};
use serde::Deserialize;
use tar::Archive;
use zip::ZipArchive;

use crate::error::{MubError, Result};
use crate::{app_version, http};

pub const GITHUB_OWNER: &str = "GermanCGArtist";
pub const GITHUB_REPO: &str = "modsundbots";

#[derive(Debug, Clone)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub release_name: String,
    pub release_notes: String,
    pub html_url: String,
    pub published_at: Option<String>,
    pub update_available: bool,
    pub asset_name: Option<String>,
    pub asset_api_url: Option<String>,
    pub asset_download_url: Option<String>,
    pub asset_size: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct InstalledUpdateResult {
    pub new_version: String,
    pub updated_binaries: Vec<PathBuf>,
    pub relaunch_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinaryRole {
    Gui,
    Cli,
}

fn classify_binary_role(name: &str) -> BinaryRole {
    let mut stem = name.trim().to_ascii_lowercase();
    while let Some(stripped) = stem
        .strip_suffix(".old")
        .or_else(|| stem.strip_suffix(".new"))
    {
        stem = stripped.to_string();
    }
    if let Some(stripped) = stem.strip_suffix(".exe") {
        stem = stripped.to_string();
    }
    if stem == "mub"
        || stem.starts_with("mub ")
        || stem.starts_with("mub-")
        || stem.starts_with("mub_")
    {
        BinaryRole::Cli
    } else {
        BinaryRole::Gui
    }
}

fn paths_same_filename(a: &Path, b: &Path) -> bool {
    let (Some(na), Some(nb)) = (
        a.file_name().and_then(|s| s.to_str()),
        b.file_name().and_then(|s| s.to_str()),
    ) else {
        return false;
    };
    if cfg!(windows) {
        na.eq_ignore_ascii_case(nb)
    } else {
        na == nb
    }
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    html_url: String,
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    url: String,
    browser_download_url: String,
    size: u64,
}

/// Parses a version string like `"v0.3.0"` or `"0.3.0-beta.1"` into `(major, minor, patch, pre)`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let (core, is_pre) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch, is_pre))
}

/// Returns `true` when `latest` is strictly newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some((c_maj, c_min, c_pat, c_pre)) = parse_semver(current) else {
        return false;
    };
    let Some((l_maj, l_min, l_pat, l_pre)) = parse_semver(latest) else {
        return false;
    };
    if (l_maj, l_min, l_pat) != (c_maj, c_min, c_pat) {
        return (l_maj, l_min, l_pat) > (c_maj, c_min, c_pat);
    }
    // Same core version: stable (pre=false) is newer than pre-release (pre=true)
    c_pre && !l_pre
}

fn preferred_asset_names(running_bin_name: &str) -> Vec<&'static str> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    match (os, arch) {
        ("windows", "x86_64") => {
            if classify_binary_role(running_bin_name) == BinaryRole::Cli {
                vec![
                    "modsundbots-windows-x86_64.zip",
                    "mub.exe",
                    "modsundbots.exe",
                ]
            } else {
                vec!["modsundbots-windows-x86_64.zip", "modsundbots.exe"]
            }
        }
        ("windows", "aarch64") => vec![
            "modsundbots-windows-arm64.zip",
            "modsundbots-windows-x86_64.zip",
        ],
        ("macos", "aarch64") => vec!["modsundbots-macos-arm64.tar.gz"],
        ("macos", "x86_64") => vec!["modsundbots-macos-x86_64.tar.gz"],
        ("linux", "x86_64") => vec!["modsundbots-linux-x86_64.tar.gz"],
        ("linux", "aarch64") => vec![
            "modsundbots-linux-arm64.tar.gz",
            "modsundbots-linux-aarch64.tar.gz",
        ],
        _ => vec![],
    }
}

fn select_asset<'a>(assets: &'a [GhAsset], running_bin_name: &str) -> Option<&'a GhAsset> {
    let candidates = preferred_asset_names(running_bin_name);
    for candidate in candidates {
        if let Some(found) = assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(candidate))
        {
            return Some(found);
        }
    }
    None
}

/// Checks GitHub Releases for the latest version of ModsUndBots.
pub async fn check_for_updates(github_token: Option<&str>) -> Result<UpdateCheckResult> {
    let release = fetch_release("latest", github_token).await?;
    let latest_version = release.tag_name.trim_start_matches(['v', 'V']).to_string();
    let update_available = is_newer_version(app_version(), &release.tag_name);

    let running_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    let asset = select_asset(&release.assets, &running_name);

    Ok(UpdateCheckResult {
        current_version: app_version().to_string(),
        latest_version,
        tag_name: release.tag_name,
        release_name: release.name.unwrap_or_default(),
        release_notes: release.body.unwrap_or_default(),
        html_url: release.html_url,
        published_at: release.published_at,
        update_available,
        asset_name: asset.map(|a| a.name.clone()),
        asset_api_url: asset.map(|a| a.url.clone()),
        asset_download_url: asset.map(|a| a.browser_download_url.clone()),
        asset_size: asset.map(|a| a.size),
    })
}

async fn fetch_release(release: &str, github_token: Option<&str>) -> Result<GhRelease> {
    let client = http::api_client()?;
    let url =
        format!("https://api.github.com/repos/{GITHUB_OWNER}/{GITHUB_REPO}/releases/{release}");
    let mut req = client
        .get(url)
        .header(USER_AGENT, http::user_agent())
        .header(ACCEPT, "application/vnd.github+json");
    let token = github_token.map(str::trim).filter(|t| !t.is_empty());
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        let detail = if matches!(status.as_u16(), 401 | 403 | 404) && token.is_none() {
            format!(
                "GitHub returned {status}. For private releases, configure a GitHub token with Contents read access in Config → App Updates or set MUB_GITHUB_TOKEN."
            )
        } else {
            let body = resp.text().await.unwrap_or_default();
            format!("GitHub release request failed ({status}): {body}")
        };
        return Err(MubError::Update(detail));
    }
    Ok(resp.json().await?)
}

/// Downloads the release asset for the current OS/arch and replaces the running binary
/// (plus sibling `mub` / `modsundbots` binary if present in the same directory).
pub async fn download_and_install_update(
    check: &UpdateCheckResult,
    github_token: Option<&str>,
) -> Result<InstalledUpdateResult> {
    let asset_name = check
        .asset_name
        .as_deref()
        .ok_or_else(|| {
            MubError::Update(format!(
                "No compatible release asset found for {}/{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
        })?
        .to_string();

    let bytes = download_release_asset(
        &asset_name,
        check.asset_api_url.as_deref(),
        check.asset_download_url.as_deref(),
        github_token,
    )
    .await?;

    let new_version = check.latest_version.clone();
    tokio::task::spawn_blocking(move || -> Result<InstalledUpdateResult> {
        let current_exe = std::env::current_exe()
            .map_err(|e| MubError::Update(format!("Cannot locate current executable: {e}")))?;

        let extracted = extract_binaries_from_asset(&asset_name, &bytes)?;
        if extracted.is_empty() {
            return Err(MubError::Update(format!(
                "Update archive '{asset_name}' did not contain any expected binaries"
            )));
        }

        install_extracted_binaries(&current_exe, &new_version, &asset_name, extracted)
    })
    .await
    .map_err(|e| MubError::Update(format!("Update install task failed: {e}")))?
}

async fn download_release_asset(
    asset_name: &str,
    api_url: Option<&str>,
    download_url: Option<&str>,
    github_token: Option<&str>,
) -> Result<Vec<u8>> {
    let token = github_token.map(str::trim).filter(|t| !t.is_empty());
    let client = http::download_client()?;

    let bytes = if let (Some(tok), Some(api_url)) = (token, api_url) {
        let resp = client
            .get(api_url)
            .header(USER_AGENT, http::user_agent())
            .header(ACCEPT, "application/octet-stream")
            .header(AUTHORIZATION, format!("Bearer {tok}"))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(MubError::Update(format!(
                "Failed to download update asset ({asset_name}): HTTP {}",
                resp.status()
            )));
        }
        resp.bytes().await?.to_vec()
    } else if let Some(dl_url) = download_url {
        let resp = client
            .get(dl_url)
            .header(USER_AGENT, http::user_agent())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(MubError::Update(format!(
                "Failed to download update asset ({asset_name}): HTTP {}",
                resp.status()
            )));
        }
        resp.bytes().await?.to_vec()
    } else {
        return Err(MubError::Update("Release asset has no download URL".into()));
    };

    Ok(bytes)
}

/// Installs only the viewer from the release matching this launcher.
pub async fn install_manhattan_viewer(github_token: Option<&str>) -> Result<()> {
    let path = crate::viewer::executable_path()?;
    if path.is_file() {
        return Ok(());
    }

    let tag = format!("v{}", app_version());
    let release = fetch_release(&format!("tags/{tag}"), github_token).await?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let asset = release
        .assets
        .iter()
        .find(|asset| cfg!(windows) && asset.name == name)
        .or_else(|| {
            select_asset(&release.assets, "modsundbots")
                .filter(|asset| asset.name.ends_with(".zip") || asset.name.ends_with(".tar.gz"))
        })
        .ok_or_else(|| MubError::Update(format!("No compatible viewer package in {tag}")))?;
    let bytes = download_release_asset(
        &asset.name,
        Some(&asset.url),
        Some(&asset.browser_download_url),
        github_token,
    )
    .await?;
    let asset_name = asset.name.clone();
    let name = name.into_owned();
    tokio::task::spawn_blocking(move || {
        let binaries = extract_binaries_from_asset(&asset_name, &bytes)?;
        let (_, viewer) = binaries
            .into_iter()
            .find(|(binary, bytes)| binary == &name && !bytes.is_empty())
            .ok_or_else(|| MubError::Update(format!("{asset_name} did not contain {name}")))?;
        if !path.is_file() {
            replace_binary_atomically(&path, &viewer)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| MubError::Update(format!("Viewer install task failed: {e}")))?
}

fn install_extracted_binaries(
    current_exe: &Path,
    new_version: &str,
    asset_name: &str,
    extracted: Vec<(String, Vec<u8>)>,
) -> Result<InstalledUpdateResult> {
    let exe_dir = current_exe
        .parent()
        .ok_or_else(|| MubError::Launch("Current executable has no parent directory".into()))?;
    let current_name = current_exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MubError::Launch("Invalid executable filename".into()))?;
    let running_role = classify_binary_role(current_name);

    let mut replaced_current = false;
    let mut updated_binaries = Vec::new();

    for (bin_name, bin_bytes) in extracted {
        let entry_role = classify_binary_role(&bin_name);
        let canonical_path = exe_dir.join(&bin_name);
        if matches!(
            bin_name.as_str(),
            "manhattan-viewer" | "manhattan-viewer.exe" | "mub-webview" | "mub-webview.exe"
        ) {
            if running_role == BinaryRole::Gui || canonical_path.exists() {
                replace_binary_atomically(&canonical_path, &bin_bytes)?;
                updated_binaries.push(canonical_path);
            }
            continue;
        }
        if entry_role == running_role {
            replace_binary_atomically(current_exe, &bin_bytes)?;
            updated_binaries.push(current_exe.to_path_buf());
            replaced_current = true;
            if !paths_same_filename(current_exe, &canonical_path) && canonical_path.exists() {
                replace_binary_atomically(&canonical_path, &bin_bytes)?;
                updated_binaries.push(canonical_path);
            }
        } else if canonical_path.exists() && !paths_same_filename(current_exe, &canonical_path) {
            replace_binary_atomically(&canonical_path, &bin_bytes)?;
            updated_binaries.push(canonical_path);
        }
    }

    if !replaced_current {
        return Err(MubError::Launch(format!(
            "Archive '{asset_name}' did not contain a matching binary for '{current_name}'"
        )));
    }

    Ok(InstalledUpdateResult {
        new_version: new_version.to_string(),
        updated_binaries,
        relaunch_path: current_exe.to_path_buf(),
    })
}

fn is_expected_binary(name: &str) -> bool {
    matches!(
        name,
        "modsundbots"
            | "modsundbots.exe"
            | "mub"
            | "mub.exe"
            | "manhattan-viewer"
            | "manhattan-viewer.exe"
            | "mub-webview"
            | "mub-webview.exe"
    )
}

fn extract_binaries_from_asset(asset_name: &str, bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let lower = asset_name.to_ascii_lowercase();
    let mut out = Vec::new();

    if lower.ends_with(".zip") {
        let reader = Cursor::new(bytes);
        let mut archive = ZipArchive::new(reader)
            .map_err(|e| MubError::Launch(format!("Invalid zip update archive: {e}")))?;
        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| MubError::Launch(format!("Failed reading zip entry: {e}")))?;
            if entry.is_dir() {
                continue;
            }
            let file_name = Path::new(entry.name().unwrap_or_default().as_ref())
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if is_expected_binary(&file_name) {
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                out.push((file_name, buf));
            }
        }
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let gz = GzDecoder::new(Cursor::new(bytes));
        let mut archive = Archive::new(gz);
        let entries = archive
            .entries()
            .map_err(|e| MubError::Launch(format!("Invalid tar.gz update archive: {e}")))?;
        for entry_res in entries {
            let mut entry = entry_res
                .map_err(|e| MubError::Launch(format!("Failed reading tar entry: {e}")))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry
                .path()
                .map_err(|e| MubError::Launch(format!("Invalid tar entry path: {e}")))?;
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            if is_expected_binary(&file_name) {
                let mut buf = Vec::new();
                entry.read_to_end(&mut buf)?;
                out.push((file_name, buf));
            }
        }
    } else if is_expected_binary(asset_name) {
        out.push((asset_name.to_string(), bytes.to_vec()));
    }

    Ok(out)
}

fn replace_binary_atomically(target: &Path, new_bytes: &[u8]) -> Result<()> {
    let pid = std::process::id();
    let new_path = PathBuf::from(format!("{}.{}.new", target.display(), pid));
    let default_old = PathBuf::from(format!("{}.old", target.display()));
    if default_old.exists() {
        let _ = fs::remove_file(&default_old);
    }
    let old_path = if default_old.exists() {
        PathBuf::from(format!("{}.{}.old", target.display(), pid))
    } else {
        default_old
    };

    {
        let mut file = File::create(&new_path)?;
        file.write_all(new_bytes)?;
        file.sync_all()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&new_path, perms)?;
    }

    if target.exists() {
        fs::rename(target, &old_path).map_err(|e| {
            let _ = fs::remove_file(&new_path);
            MubError::Launch(format!(
                "Failed to stage old binary '{}': {e}",
                target.display()
            ))
        })?;
    }

    if let Err(e) = fs::rename(&new_path, target) {
        // Attempt rollback if moving the new binary into place failed.
        if old_path.exists() {
            let _ = fs::rename(&old_path, target);
        }
        return Err(MubError::Launch(format!(
            "Failed to install new binary '{}': {e}",
            target.display()
        )));
    }

    // Best-effort cleanup of .old (on Windows the running .exe cannot be deleted until next launch).
    let _ = fs::remove_file(&old_path);
    Ok(())
}

/// Removes leftover `.old` / `.new` update staging files next to the running executable.
pub fn cleanup_old_update_files() {
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    cleanup_old_update_files_for(&current);
}

fn is_update_leftover_for_prefix(file_name_lower: &str, prefix_lower: &str) -> bool {
    let Some(rest) = file_name_lower.strip_prefix(prefix_lower) else {
        return false;
    };
    if rest == ".old" || rest == ".new" {
        return true;
    }
    // Also match PID-suffixed staging files like `<name>.<pid>.old` or `<name>.<pid>.new`
    if let Some(mid) = rest
        .strip_suffix(".old")
        .or_else(|| rest.strip_suffix(".new"))
        && let Some(digits) = mid.strip_prefix('.')
    {
        return !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn cleanup_old_update_files_for(current: &Path) {
    let Some(dir) = current.parent() else {
        return;
    };
    let mut prefixes = vec![
        "modsundbots".to_string(),
        "modsundbots.exe".to_string(),
        "mub".to_string(),
        "mub.exe".to_string(),
        "manhattan-viewer".to_string(),
        "manhattan-viewer.exe".to_string(),
        "mub-webview".to_string(),
        "mub-webview.exe".to_string(),
    ];
    if let Some(cur_name) = current.file_name().and_then(|n| n.to_str()) {
        let lower = cur_name.to_ascii_lowercase();
        let trimmed = lower
            .trim_end_matches(".old")
            .trim_end_matches(".new")
            .to_string();
        if !trimmed.is_empty() && !prefixes.contains(&trimmed) {
            prefixes.push(trimmed);
        }
    }

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = fname.to_ascii_lowercase();
        if prefixes
            .iter()
            .any(|p| is_update_leftover_for_prefix(&lower, p))
        {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Spawns a fresh instance of `exe` (used after installing an update).
pub fn spawn_updated_relaunch_at(exe: &Path) -> Result<()> {
    std::process::Command::new(exe)
        .spawn()
        .map_err(|e| MubError::Launch(format!("Failed to relaunch updated app: {e}")))?;
    Ok(())
}

/// Spawns a fresh instance of the current executable (used after installing an update).
pub fn spawn_updated_relaunch() -> Result<()> {
    let exe = std::env::current_exe()
        .map_err(|e| MubError::Launch(format!("Cannot locate executable to relaunch: {e}")))?;
    let resolved = strip_old_staging_suffix(&exe);
    spawn_updated_relaunch_at(&resolved)
}

fn strip_old_staging_suffix(exe: &Path) -> PathBuf {
    let Some(fname) = exe.file_name().and_then(|n| n.to_str()) else {
        return exe.to_path_buf();
    };
    if let Some(base) = fname.strip_suffix(".old") {
        let candidate = exe.with_file_name(base);
        if candidate.is_file() {
            return candidate;
        }
        if let Some((orig, pid_part)) = base.rsplit_once('.')
            && !pid_part.is_empty()
            && pid_part.bytes().all(|b| b.is_ascii_digit())
        {
            let candidate2 = exe.with_file_name(orig);
            if candidate2.is_file() {
                return candidate2;
            }
        }
    }
    exe.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v0.3.0"), Some((0, 3, 0, false)));
        assert_eq!(parse_semver("0.2.1-beta"), Some((0, 2, 1, true)));
        assert!(is_newer_version("0.2.0", "v0.3.0"));
        assert!(is_newer_version("0.3.0", "0.3.1"));
        assert!(is_newer_version("0.3.0-rc.1", "0.3.0"));
        assert!(!is_newer_version("0.3.0", "v0.3.0"));
        assert!(!is_newer_version("0.3.1", "v0.3.0"));
        assert!(!is_newer_version("0.3.0", "v0.3.0-rc.1"));
    }

    #[test]
    fn classify_binary_role_handles_browser_renamed_exes() {
        assert_eq!(classify_binary_role("modsundbots.exe"), BinaryRole::Gui);
        assert_eq!(classify_binary_role("modsundbots (3).exe"), BinaryRole::Gui);
        assert_eq!(
            classify_binary_role("ModsUndBots (1).exe.old"),
            BinaryRole::Gui
        );
        assert_eq!(classify_binary_role("mub.exe"), BinaryRole::Cli);
        assert_eq!(classify_binary_role("mub (2).exe"), BinaryRole::Cli);
        assert_eq!(classify_binary_role("mub"), BinaryRole::Cli);
    }

    #[test]
    fn install_replaces_renamed_running_exe_and_siblings() {
        let dir = std::env::temp_dir().join(format!("mub-upd-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        // Case A: running `modsundbots (3).exe` alongside existing canonical `modsundbots.exe` and `mub.exe`
        let running = dir.join("modsundbots (3).exe");
        let canonical_gui = dir.join("modsundbots.exe");
        let canonical_cli = dir.join("mub.exe");
        fs::write(&running, b"OLD_GUI_3").unwrap();
        fs::write(&canonical_gui, b"OLD_GUI_CANON").unwrap();
        fs::write(&canonical_cli, b"OLD_CLI").unwrap();

        let extracted = vec![
            ("modsundbots.exe".to_string(), b"NEW_GUI_052".to_vec()),
            ("mub.exe".to_string(), b"NEW_CLI_052".to_vec()),
        ];

        let res = install_extracted_binaries(
            &running,
            "0.5.2",
            "modsundbots-windows-x86_64.zip",
            extracted.clone(),
        )
        .unwrap();

        assert_eq!(res.relaunch_path, running);
        assert_eq!(fs::read(&running).unwrap(), b"NEW_GUI_052");
        assert_eq!(fs::read(&canonical_gui).unwrap(), b"NEW_GUI_052");
        assert_eq!(fs::read(&canonical_cli).unwrap(), b"NEW_CLI_052");

        // Leftover `.old` cleanup even for renamed binary
        let leftover = dir.join("modsundbots (3).exe.12345.old");
        fs::write(&leftover, b"STALE").unwrap();
        cleanup_old_update_files_for(&running);
        assert!(!leftover.exists());

        // Case B: renamed exe alone in directory (no canonical `modsundbots.exe`)
        let dir2 = std::env::temp_dir().join(format!("mub-upd2-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir2).unwrap();
        let running2 = dir2.join("modsundbots (1).exe");
        fs::write(&running2, b"OLD_ALONE").unwrap();
        let res2 = install_extracted_binaries(
            &running2,
            "0.5.2",
            "modsundbots-windows-x86_64.zip",
            extracted,
        )
        .unwrap();
        assert_eq!(res2.relaunch_path, running2);
        assert_eq!(fs::read(&running2).unwrap(), b"NEW_GUI_052");
        assert!(!dir2.join("modsundbots.exe").exists());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn companion_binaries_are_recognized_updated_and_cleaned_up() {
        for name in [
            "manhattan-viewer",
            "manhattan-viewer.exe",
            "mub-webview",
            "mub-webview.exe",
        ] {
            assert!(is_expected_binary(name), "{name} should be expected");
        }

        // Companion binaries must be updated as companions even though `mub-webview` starts with `mub-`.
        let dir = std::env::temp_dir().join(format!("mub-upd-comp-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let running_cli = dir.join("mub.exe");
        let existing_webview = dir.join("mub-webview.exe");
        fs::write(&running_cli, b"OLD_CLI").unwrap();
        fs::write(&existing_webview, b"OLD_WEBVIEW").unwrap();

        let extracted = vec![
            ("modsundbots.exe".to_string(), b"NEW_GUI".to_vec()),
            ("mub.exe".to_string(), b"NEW_CLI".to_vec()),
            ("manhattan-viewer.exe".to_string(), b"NEW_VIEWER".to_vec()),
            ("mub-webview.exe".to_string(), b"NEW_WEBVIEW".to_vec()),
        ];

        install_extracted_binaries(
            &running_cli,
            "0.10.22",
            "modsundbots-windows-x86_64.zip",
            extracted,
        )
        .unwrap();

        assert_eq!(fs::read(&running_cli).unwrap(), b"NEW_CLI");
        assert_eq!(fs::read(&existing_webview).unwrap(), b"NEW_WEBVIEW");
        assert!(!dir.join("manhattan-viewer.exe").exists());
        assert!(!dir.join("modsundbots.exe").exists());

        let stale_webview = dir.join("mub-webview.exe.9999.old");
        let stale_viewer = dir.join("manhattan-viewer.exe.new");
        fs::write(&stale_webview, b"STALE").unwrap();
        fs::write(&stale_viewer, b"STALE").unwrap();
        cleanup_old_update_files_for(&running_cli);
        assert!(!stale_webview.exists());
        assert!(!stale_viewer.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
