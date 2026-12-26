use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::{Semaphore, mpsc};

use mub_base::error::{MubError, Result};
use mub_base::fs_util::available_disk_bytes;

use super::gdrive::{normalize_rclone_repo_target, strip_rclone_prefix};
use super::scanner::{compare_day_labels, fmt_bytes_short, sanitize_filename, sanitize_tag};
use super::soho::{rebuild_soho_snapshots, run_soho_archive_queue, soho_stats_to_snapshots};
use super::staging::{
    clean_staging_dir, move_or_copy_dir, prepare_run_staging_root, remove_dir_all_with_retry_async,
    remove_staging_slot, stage_queue_item, unique_child_dir, unwrap_single_dir, zip_directory,
};
use super::tools::restic_command;
use super::{
    ArchiveEngine, ArchiveItemMode, ArchiveProgressEvent, ArchiveQueueItem, ArchiveRepoConfig,
    ArchiveSnapshot, ImportedRepoInfo, RebuildRequest, RebuildScope, RebuildTarget, RepoSource,
};

pub async fn init_local_repo(tools_dir: &Path, path: &Path, password: &str) -> Result<()> {
    if password.is_empty() {
        return Err(MubError::Archive(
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
        .map_err(|e| MubError::Archive(format!("Failed to execute restic: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(MubError::Archive(format!(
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
) -> Result<ImportedRepoInfo> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return Err(MubError::Archive(
            "Repository path or remote is empty.".into(),
        ));
    }
    if password.is_empty() {
        return Err(MubError::Archive("Repository password is required.".into()));
    }

    let repo_target = if is_remote {
        normalize_rclone_repo_target(trimmed)
    } else {
        let p = Path::new(trimmed);
        if !p.join("config").is_file() {
            return Err(MubError::Archive(format!(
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

    let suggested_name = detected_project
        .clone()
        .unwrap_or_else(|| fallback_name.clone());
    let suggested_project_tag = detected_project.unwrap_or_else(|| sanitize_tag(&fallback_name));
    let latest_snapshot_time = snapshots.last().map(|s| s.time.clone());

    Ok(ImportedRepoInfo {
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
    list_snapshots_with_cancel(tools_dir, cfg, source, None).await
}

/// Like [`list_snapshots`], but stops waiting for a local Soho lock when `cancel` is set.
pub(crate) async fn list_snapshots_with_cancel(
    tools_dir: &Path,
    cfg: &ArchiveRepoConfig,
    source: RepoSource,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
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
        let stats = tokio::task::spawn_blocking(move || {
            soho::list_with_cancel(
                &local_repo,
                std::time::Duration::from_secs(60),
                cancel.as_deref(),
            )
        })
        .await
        .map_err(|e| MubError::Launch(format!("Soho list task failed: {e}")))?
        .map_err(|e| {
            let msg = e.to_string();
            if msg == "cancelled" {
                MubError::ArchiveCancelled
            } else {
                MubError::Launch(format!("Soho list failed: {msg}"))
            }
        })?;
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

struct ResticBackupRequest<'a> {
    tools_dir: &'a Path,
    local_repo: &'a Path,
    password: &'a str,
    slot_dir: &'a Path,
    project_tag: &'a str,
    label: &'a str,
    ts_str: &'a str,
    progress_tx: &'a mpsc::UnboundedSender<ArchiveProgressEvent>,
}

struct ResticRestoreRequest<'a> {
    tools_dir: &'a Path,
    repo_target: &'a str,
    password: &'a str,
    source: RepoSource,
    snap_id: &'a str,
    target_dir: &'a Path,
    world_only: bool,
    label: &'a str,
    progress_scale: f32,
    progress_tx: &'a mpsc::UnboundedSender<ArchiveProgressEvent>,
}

async fn stream_restic_json_process(
    mut child: Child,
    progress_tx: &mpsc::UnboundedSender<ArchiveProgressEvent>,
    on_status: impl Fn(&ResticJsonMsg) -> Option<ArchiveProgressEvent> + Send + 'static,
) -> Result<(
    std::process::ExitStatus,
    Option<ResticJsonMsg>,
    String,
    String,
)> {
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
                            if let Some(ev) = on_status(&msg) {
                                let _ = tx_out.send(ev);
                            }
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
        .map_err(|e| MubError::Archive(format!("restic wait failed: {e}")))?;
    let err_txt = err_task.await.unwrap_or_default();
    let (summary_opt, out_tail) = out_task.await.unwrap_or((None, String::new()));
    Ok((status, summary_opt, err_txt, out_tail))
}

async fn run_restic_backup_streaming(req: ResticBackupRequest<'_>) -> Result<(String, u64, u64)> {
    let mut cmd = restic_command(
        req.tools_dir,
        &req.local_repo.to_string_lossy(),
        req.password,
    );
    cmd.current_dir(req.slot_dir)
        .args([
            "backup",
            ".",
            "--compression",
            "auto",
            "--tag",
            &format!("project:{}", sanitize_tag(req.project_tag)),
            "--tag",
            &format!("day:{}", req.label),
            "--time",
            req.ts_str,
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|e| MubError::Archive(format!("Failed to spawn restic: {e}")))?;

    let label_owned = req.label.to_string();
    let (status, summary_opt, err_txt, out_tail) =
        stream_restic_json_process(child, req.progress_tx, move |msg| {
            Some(ArchiveProgressEvent::ItemProgress {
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
            })
        })
        .await?;

    if !status.success() {
        return Err(MubError::Archive(format!(
            "restic backup failed on {} ({status}): {err_txt} {out_tail}",
            req.label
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
    let map_store = super::map::live_map_store_dir(&cfg, &default_staging);
    if cfg.engine == ArchiveEngine::Soho {
        run_soho_archive_queue(cfg, map_store, items, pause, cancel, progress_tx).await;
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
                let _ = remove_dir_all_with_retry_async(&staging_dir).await;
                let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                return;
            }
            Err(e) => {
                let _ = remove_dir_all_with_retry_async(&staging_dir).await;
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
        let res = run_restic_backup_streaming(ResticBackupRequest {
            tools_dir: &tools_dir,
            local_repo: &local_repo,
            password: &cfg.password,
            slot_dir: &prepared.slot_dir,
            project_tag: &cfg.project_tag,
            label: &prepared.item.label,
            ts_str: &prepared.ts_str,
            progress_tx: &progress_tx,
        })
        .await;

        let (snap_id, raw_bytes, packed_added) = match res {
            Ok(vals) => vals,
            Err(e) => {
                let _ = remove_dir_all_with_retry_async(&staging_dir).await;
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
            label: prepared.item.label.clone(),
            mode: prepared.item.mode,
            snapshot_id: snap_id,
            raw_bytes: raw_final,
            packed_added,
            elapsed_secs: prepared.elapsed_extract + restic_start.elapsed().as_secs_f64(),
        });

        // The unpacked world is still in staging: add it to the map before it is removed.
        let world = prepared.slot_dir.join("world");
        if let Some(store_dir) = &map_store
            && prepared.item.mode != ArchiveItemMode::RendersOrExtrasOnly
            && world.is_dir()
        {
            super::map::map_after_backup(
                store_dir.clone(),
                super::map::LiveMapSource::WorldDir {
                    dir: world,
                    name: sanitize_filename(&prepared.item.label),
                },
                Arc::clone(&cancel),
                &progress_tx,
            )
            .await;
        }

        let _ = remove_staging_slot(&prepared.slot_dir);
    }

    let _ = producer.await;
    let _ = remove_dir_all_with_retry_async(&staging_dir).await;

    let _ = progress_tx.send(ArchiveProgressEvent::Completed {
        processed,
        total_raw,
        total_packed_added,
        cancelled: was_cancelled || cancel.load(Ordering::Relaxed),
    });
}

async fn run_restic_restore_streaming(req: ResticRestoreRequest<'_>) -> Result<()> {
    let mut cmd = restic_command(req.tools_dir, req.repo_target, req.password);
    cmd.args([
        "restore",
        req.snap_id,
        "--target",
        &req.target_dir.to_string_lossy(),
        "--json",
    ]);
    if req.world_only {
        cmd.args(["--include", "/world"]);
    }
    if req.source == RepoSource::Local {
        cmd.args(["-o", "local.connections=8"]);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|e| MubError::Archive(format!("Failed to run restic restore: {e}")))?;

    let label_owned = req.label.to_string();
    let progress_scale = req.progress_scale;
    let (status, summary_opt, err_txt, out_tail) =
        stream_restic_json_process(child, req.progress_tx, move |msg| {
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
            Some(ArchiveProgressEvent::ItemProgress {
                label: label_owned.clone(),
                phase: "RESTORE".to_string(),
                percent: p,
                detail,
            })
        })
        .await?;

    if !status.success() {
        return Err(MubError::Archive(format!(
            "restic restore failed on {}: {err_txt} {out_tail}",
            req.label
        )));
    }

    if let Some(s) = summary_opt {
        let _ = req.progress_tx.send(ArchiveProgressEvent::Log(format!(
            "restic restore {}: {} across {}/{} files",
            req.label,
            fmt_bytes_short(s.bytes_restored),
            s.files_restored,
            s.total_files
        )));
    }
    Ok(())
}

/// Rebuild one or more snapshots from Local or Google Drive into a folder, a `.zip`, or an instance's `saves/`.
pub async fn rebuild_snapshots(
    req: RebuildRequest,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    let RebuildRequest {
        tools_dir,
        cfg,
        source,
        snapshots,
        scope,
        target,
        default_staging,
        cancel,
    } = req;
    if cfg.engine == ArchiveEngine::Soho {
        rebuild_soho_snapshots(cfg, source, snapshots, target, cancel, progress_tx).await;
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
        if cancel.load(Ordering::Relaxed) {
            let _ = progress_tx.send(ArchiveProgressEvent::Log("Restore stopped.".into()));
            break;
        }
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
                if let Err(e) = run_restic_restore_streaming(ResticRestoreRequest {
                    tools_dir: &tools_dir,
                    repo_target: &repo_target,
                    password: &cfg.password,
                    source,
                    snap_id: &snap.id,
                    target_dir: &out_dir,
                    world_only,
                    label: &label,
                    progress_scale: 1.0,
                    progress_tx: &progress_tx,
                })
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

                if let Err(e) = run_restic_restore_streaming(ResticRestoreRequest {
                    tools_dir: &tools_dir,
                    repo_target: &repo_target,
                    password: &cfg.password,
                    source,
                    snap_id: &snap.id,
                    target_dir: &restore_dir,
                    world_only,
                    label: &label,
                    progress_scale: 0.7,
                    progress_tx: &progress_tx,
                })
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
                    tokio::task::spawn_blocking(move || zip_directory(&zip_source, &zp_clone))
                        .await;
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
                        let _ = progress_tx
                            .send(ArchiveProgressEvent::Error(format!("Zip task failed: {e}")));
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
                if let Err(e) = run_restic_restore_streaming(ResticRestoreRequest {
                    tools_dir: &tools_dir,
                    repo_target: &repo_target,
                    password: &cfg.password,
                    source,
                    snap_id: &snap.id,
                    target_dir: &restore_dir,
                    world_only: true,
                    label: &label,
                    progress_scale: 0.9,
                    progress_tx: &progress_tx,
                })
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

    let _ = remove_dir_all_with_retry_async(&staging_dir).await;
    let _ = progress_tx.send(ArchiveProgressEvent::RebuildFinished {
        rebuilt: output_paths.len(),
        output_paths,
    });
}
