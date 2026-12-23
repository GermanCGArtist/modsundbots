use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use mub_base::error::{MubError, Result};

use super::scanner::sanitize_tag;
use super::tools::{check_tool_health, install_rclone_tool, rclone_command};
use super::{ArchiveProgressEvent, ArchiveRepoConfig};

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

/// One-click Google Drive OAuth setup via `rclone config create <remote_name> drive`.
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
