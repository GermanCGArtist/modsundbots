use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;
use tokio::process::Command;
use uuid::Uuid;
use zip::ZipArchive;

use mub_base::error::{MubError, Result};
use mub_base::fs_util;
use mub_base::http;

use super::ToolHealth;

pub fn resolve_tool_binary(name: &str, tools_dir: &Path) -> PathBuf {
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let managed = tools_dir.join(&bin_name);
    if managed.is_file() {
        return managed;
    }
    // Check sibling bundled binary next to the running executable (e.g. from release archive).
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let bundled = exe_dir.join(&bin_name);
        if bundled.is_file() {
            return bundled;
        }
    }
    PathBuf::from(bin_name)
}

pub(crate) fn restic_command(tools_dir: &Path, repo_target: &str, password: &str) -> Command {
    let bin = resolve_tool_binary("restic", tools_dir);
    let mut cmd = Command::new(bin);
    fs_util::configure_background_tokio_command(&mut cmd);
    cmd.arg("-r").arg(repo_target);
    cmd.env("RESTIC_PASSWORD", password);
    cmd
}

pub(crate) fn rclone_command(tools_dir: &Path) -> Command {
    let bin = resolve_tool_binary("rclone", tools_dir);
    let mut cmd = Command::new(bin);
    fs_util::configure_background_tokio_command(&mut cmd);
    cmd
}

/// Check if `restic` and `rclone` are available (managed in `tools_dir` or on PATH)
/// and list configured rclone remotes.
pub async fn check_tool_health(tools_dir: &Path) -> ToolHealth {
    let mut health = ToolHealth::default();

    let restic_bin = resolve_tool_binary("restic", tools_dir);
    let mut rc = Command::new(restic_bin);
    fs_util::configure_background_tokio_command(&mut rc);
    rc.arg("version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
        let fname = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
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
    tokio::fs::create_dir_all(tools_dir).await?;
    let api = http::api_client()?;
    let dl = http::download_client()?;
    let rel: GhLatestRelease = api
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
            return Err(MubError::Archive(format!(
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

    let bytes = dl
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    let bin_name = if cfg!(windows) {
        "restic.exe"
    } else {
        "restic"
    };
    let dest = tools_dir.join(bin_name);

    if asset.name.ends_with(".zip") {
        let dest_c = dest.clone();
        tokio::task::spawn_blocking(move || {
            extract_binary_from_zip_bytes(&bytes, bin_name, &dest_c)
        })
        .await
        .map_err(|e| MubError::Archive(e.to_string()))??;
    } else if asset.name.ends_with(".bz2") {
        let bz_path = tools_dir.join(format!("restic_{}.bz2", Uuid::new_v4()));
        tokio::fs::write(&bz_path, &bytes).await?;
        let out = Command::new("bunzip2")
            .arg("-f")
            .arg(&bz_path)
            .output()
            .await
            .map_err(|e| MubError::Archive(format!("Failed to run bunzip2: {e}")))?;
        if !out.status.success() {
            let _ = tokio::fs::remove_file(&bz_path).await;
            return Err(MubError::Archive(format!(
                "bunzip2 failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        let decompressed = bz_path.with_extension("");
        if dest.exists() {
            let _ = tokio::fs::remove_file(&dest).await;
        }
        tokio::fs::rename(&decompressed, &dest).await?;
        set_executable_permission(&dest)?;
    }

    let check = Command::new(&dest)
        .arg("version")
        .output()
        .await
        .map_err(|e| MubError::Archive(format!("Installed restic failed to run: {e}")))?;
    if !check.status.success() {
        return Err(MubError::Archive(
            "Installed restic returned non-zero on version".into(),
        ));
    }
    Ok(dest)
}

/// Download and install the official `rclone` binary into `tools_dir`.
pub async fn install_rclone_tool(tools_dir: &Path) -> Result<PathBuf> {
    tokio::fs::create_dir_all(tools_dir).await?;
    let api = http::api_client()?;
    let dl = http::download_client()?;
    let rel: GhLatestRelease = api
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
            return Err(MubError::Archive(format!(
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

    let bytes = dl
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    let bin_name = if cfg!(windows) {
        "rclone.exe"
    } else {
        "rclone"
    };
    let dest = tools_dir.join(bin_name);
    let dest_c = dest.clone();
    tokio::task::spawn_blocking(move || extract_binary_from_zip_bytes(&bytes, bin_name, &dest_c))
        .await
        .map_err(|e| MubError::Archive(e.to_string()))??;

    let check = Command::new(&dest)
        .arg("version")
        .output()
        .await
        .map_err(|e| MubError::Archive(format!("Installed rclone failed to run: {e}")))?;
    if !check.status.success() {
        return Err(MubError::Archive(
            "Installed rclone returned non-zero on version".into(),
        ));
    }
    Ok(dest)
}

/// The `ffmpeg` to use (installed by MUB, beside the program or on PATH) if it runs and has
/// `encoder`.
pub fn find_ffmpeg(tools_dir: &Path, encoder: &str) -> Option<PathBuf> {
    let bin = resolve_tool_binary("ffmpeg", tools_dir);
    let mut cmd = std::process::Command::new(&bin);
    fs_util::configure_background_std_command(&mut cmd);
    let out = cmd.args(["-hide_banner", "-encoders"]).output().ok()?;
    let has = out.status.success()
        && String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(encoder));
    has.then_some(bin)
}

/// Download an `ffmpeg` build (with x264, x265 and ProRes) into `tools_dir`. There is none for
/// macOS: it has to be installed by the system.
pub async fn install_ffmpeg_tool(tools_dir: &Path) -> Result<PathBuf> {
    let build = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "win64-gpl.zip",
        ("windows", "aarch64") => "winarm64-gpl.zip",
        ("linux", "x86_64") => "linux64-gpl.tar.xz",
        ("linux", "aarch64") => "linuxarm64-gpl.tar.xz",
        (os, arch) => {
            return Err(MubError::Archive(format!(
                "No ffmpeg download for {os}/{arch}: install ffmpeg so that it is on PATH"
            )));
        }
    };
    tokio::fs::create_dir_all(tools_dir).await?;
    let url = format!(
        "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-{build}"
    );
    let bytes = http::download_client()?
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let bin_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let dest = tools_dir.join(bin_name);
    if build.ends_with(".zip") {
        let dest_c = dest.clone();
        tokio::task::spawn_blocking(move || {
            extract_binary_from_zip_bytes(&bytes, bin_name, &dest_c)
        })
        .await
        .map_err(|e| MubError::Archive(e.to_string()))??;
    } else {
        let work = tools_dir.join(format!("ffmpeg-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&work).await?;
        let archive = work.join("ffmpeg.tar.xz");
        tokio::fs::write(&archive, &bytes).await?;
        let out = Command::new("tar")
            .arg("-xJf")
            .arg(&archive)
            .arg("-C")
            .arg(&work)
            .args(["--strip-components", "1"])
            .output()
            .await;
        let moved = match out {
            Ok(out) if out.status.success() => {
                tokio::fs::rename(work.join("bin").join(bin_name), &dest)
                    .await
                    .map_err(MubError::from)
            }
            Ok(out) => Err(MubError::Archive(format!(
                "Unpacking ffmpeg failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ))),
            Err(e) => Err(MubError::Archive(format!("Failed to run tar: {e}"))),
        };
        let _ = tokio::fs::remove_dir_all(&work).await;
        moved?;
        set_executable_permission(&dest)?;
    }
    if find_ffmpeg(tools_dir, "libx264").is_none() {
        return Err(MubError::Archive("Installed ffmpeg does not run".into()));
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_tool_binary_prefers_managed_tools_dir() {
        let dir = std::env::temp_dir().join(format!("mub-tools-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();

        let bin_name = if cfg!(windows) {
            "mub-fake-tool.exe"
        } else {
            "mub-fake-tool"
        };
        let fallback = resolve_tool_binary("mub-fake-tool", &dir);
        assert_eq!(fallback, PathBuf::from(bin_name));

        let managed = dir.join(bin_name);
        fs::write(&managed, b"stub").unwrap();
        let resolved = resolve_tool_binary("mub-fake-tool", &dir);
        assert_eq!(resolved, managed);

        let _ = fs::remove_dir_all(&dir);
    }
}
