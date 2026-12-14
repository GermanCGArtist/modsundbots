use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::Local;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::error::{MubError, Result};
use crate::fs_util::{sanitize_filename, sanitize_rel_path};

use super::super::scanner::{fmt_bytes_short, inspect_zip_is_world, scan_dropped_paths};
use super::super::staging::{remove_dir_all_with_retry_async, unwrap_single_dir};
use super::super::{
    ArchiveItemMode, ArchiveProgressEvent, ArchiveQueueItem, ArchiveRepoConfig, run_archive_queue,
};
use super::client::{SftpClient, SftpEntry, join_remote_path};

const DOWNLOAD_CHUNK_BYTES: usize = 256 * 1024;
const DEFAULT_CONCURRENCY: usize = 4;

#[derive(Debug, Clone)]
pub enum SftpProgressEvent {
    Scanning {
        files_found: usize,
        bytes_found: u64,
    },
    TransferProgress {
        files_done: usize,
        files_total: usize,
        bytes_done: u64,
        bytes_total: u64,
        current_file: String,
        bytes_per_sec: f64,
    },
    Log(String),
    Completed {
        local_paths: Vec<PathBuf>,
        files_done: usize,
        bytes_done: u64,
        cancelled: bool,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SftpArchiveMode {
    /// Group all selected remote entries into a single snapshot with `label`.
    SingleSnapshot { label: String },
    /// Scan downloaded entries with `scan_dropped_paths` to create one snapshot per item.
    PerItemScan,
}

fn parse_day_tag(tag: &str) -> Option<(u64, usize)> {
    let lower = tag.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("day_")?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let num = rest.parse::<u64>().ok()?;
    Some((num, rest.len()))
}

/// Suggest the next snapshot label from existing repo tags (`Day_N+1` or timestamp).
pub fn suggest_next_snapshot_label(existing_tags: &HashSet<String>) -> String {
    let mut best: Option<(u64, usize)> = None;
    for tag in existing_tags {
        if let Some((num, width)) = parse_day_tag(tag) {
            match best {
                None => best = Some((num, width)),
                Some((cur, cur_w)) if num > cur => best = Some((num, width.max(cur_w))),
                _ => {}
            }
        }
    }
    if let Some((max_num, width)) = best {
        let next = max_num.saturating_add(1);
        if width >= 2 {
            format!("Day_{next:0width$}")
        } else {
            format!("Day_{next}")
        }
    } else {
        Local::now().format("%Y-%m-%d_%H-%M").to_string()
    }
}

/// Heuristic: multiple `.zip` files or `Day_*` folders -> `PerItemScan`; otherwise `SingleSnapshot`.
pub fn detect_archive_mode(
    entries: &[SftpEntry],
    existing_tags: &HashSet<String>,
) -> SftpArchiveMode {
    if entries.len() > 1 {
        let all_zips = entries
            .iter()
            .all(|e| !e.is_dir && e.name.to_ascii_lowercase().ends_with(".zip"));
        let all_day_dirs = entries
            .iter()
            .all(|e| e.is_dir && parse_day_tag(&e.name).is_some());
        if all_zips || all_day_dirs {
            return SftpArchiveMode::PerItemScan;
        }
    }
    SftpArchiveMode::SingleSnapshot {
        label: suggest_next_snapshot_label(existing_tags),
    }
}

#[derive(Debug, Clone)]
struct RemoteFileTask {
    remote_path: String,
    local_rel: PathBuf,
}

#[derive(Default)]
struct WalkManifest {
    top_local_paths: Vec<PathBuf>,
    dirs_to_create: Vec<PathBuf>,
    files: Vec<RemoteFileTask>,
    total_bytes: u64,
}

async fn check_pause_cancel(pause: &AtomicBool, cancel: &AtomicBool) -> bool {
    if cancel.load(Ordering::Relaxed) {
        return true;
    }
    while pause.load(Ordering::Relaxed) {
        if cancel.load(Ordering::Relaxed) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    cancel.load(Ordering::Relaxed)
}

fn remote_leaf_name(remote_path: &str) -> Result<String> {
    let trimmed = remote_path.trim().trim_end_matches('/');
    let leaf = trimmed.rsplit('/').next().unwrap_or(trimmed);
    sanitize_filename(leaf)
}

async fn walk_remote_entries(
    client: &SftpClient,
    remote_paths: &[String],
    dest_dir: &Path,
    pause: &AtomicBool,
    cancel: &AtomicBool,
    progress_tx: &mpsc::UnboundedSender<SftpProgressEvent>,
) -> Result<Option<WalkManifest>> {
    let mut manifest = WalkManifest::default();
    let mut dir_queue: VecDeque<(String, PathBuf)> = VecDeque::new();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    for raw_path in remote_paths {
        if check_pause_cancel(pause, cancel).await {
            return Ok(None);
        }
        let remote = raw_path.trim();
        if remote.is_empty() {
            continue;
        }
        let leaf = remote_leaf_name(remote)?;
        let rel = sanitize_rel_path(&leaf)?;
        manifest.top_local_paths.push(dest_dir.join(&rel));

        let meta = client.metadata(remote).await?;
        if meta.is_dir() {
            manifest.dirs_to_create.push(rel.clone());
            dir_queue.push_back((remote.to_string(), rel));
        } else {
            let size = meta.size.unwrap_or(0);
            manifest.total_bytes = manifest.total_bytes.saturating_add(size);
            manifest.files.push(RemoteFileTask {
                remote_path: remote.to_string(),
                local_rel: rel,
            });
        }
    }

    while let Some((remote_dir, rel_dir)) = dir_queue.pop_front() {
        if check_pause_cancel(pause, cancel).await {
            return Ok(None);
        }
        let entries = client.list_dir(&remote_dir).await?;
        for entry in entries {
            if check_pause_cancel(pause, cancel).await {
                return Ok(None);
            }
            let safe_name = sanitize_filename(&entry.name)?;
            let child_rel = rel_dir.join(safe_name);
            if entry.is_dir {
                manifest.dirs_to_create.push(child_rel.clone());
                dir_queue.push_back((join_remote_path(&remote_dir, &entry.name), child_rel));
            } else {
                manifest.total_bytes = manifest.total_bytes.saturating_add(entry.size);
                manifest.files.push(RemoteFileTask {
                    remote_path: entry.path,
                    local_rel: child_rel,
                });
            }
        }
        if last_emit.elapsed() >= Duration::from_millis(150) {
            last_emit = Instant::now();
            let _ = progress_tx.send(SftpProgressEvent::Scanning {
                files_found: manifest.files.len(),
                bytes_found: manifest.total_bytes,
            });
        }
    }

    let _ = progress_tx.send(SftpProgressEvent::Scanning {
        files_found: manifest.files.len(),
        bytes_found: manifest.total_bytes,
    });
    Ok(Some(manifest))
}

async fn download_single_file(
    client: &SftpClient,
    remote_path: &str,
    local_path: &Path,
    pause: &AtomicBool,
    cancel: &AtomicBool,
    bytes_done: &AtomicU64,
    current_file: &AsyncMutex<String>,
) -> Result<bool> {
    if let Some(parent) = local_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let file_name = local_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    {
        let mut cur = current_file.lock().await;
        *cur = file_name;
    }

    let part_name = format!(
        "{}.mub_part",
        local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
    );
    let part_path = local_path.with_file_name(part_name);

    let mut remote_file = client.open_read(remote_path).await?;
    let local_file = tokio::fs::File::create(&part_path).await?;
    let mut writer = BufWriter::with_capacity(DOWNLOAD_CHUNK_BYTES, local_file);
    let mut buf = vec![0u8; DOWNLOAD_CHUNK_BYTES];

    loop {
        if check_pause_cancel(pause, cancel).await {
            drop(writer);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Ok(false);
        }
        let n = match remote_file.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(writer);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(MubError::Sftp(format!(
                    "Read failed for '{remote_path}': {e}"
                )));
            }
        };
        if let Err(e) = writer.write_all(&buf[..n]).await {
            drop(writer);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(MubError::Io(e));
        }
        bytes_done.fetch_add(n as u64, Ordering::Relaxed);
    }

    writer.flush().await?;
    drop(writer);

    if tokio::fs::try_exists(local_path).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(local_path).await;
    }
    tokio::fs::rename(&part_path, local_path).await?;
    Ok(true)
}

/// Recursively download selected remote paths into `dest_dir` using bounded concurrent SFTP reads.
pub async fn download_remote_entries(
    client: Arc<SftpClient>,
    remote_paths: Vec<String>,
    dest_dir: PathBuf,
    concurrency: usize,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    progress_tx: mpsc::UnboundedSender<SftpProgressEvent>,
) -> Result<Vec<PathBuf>> {
    if remote_paths.is_empty() {
        let _ = progress_tx.send(SftpProgressEvent::Completed {
            local_paths: Vec::new(),
            files_done: 0,
            bytes_done: 0,
            cancelled: false,
        });
        return Ok(Vec::new());
    }

    tokio::fs::create_dir_all(&dest_dir).await?;
    let _ = progress_tx.send(SftpProgressEvent::Log(format!(
        "SFTP: scanning {} remote path(s)...",
        remote_paths.len()
    )));

    let Some(manifest) = walk_remote_entries(
        &client,
        &remote_paths,
        &dest_dir,
        &pause,
        &cancel,
        &progress_tx,
    )
    .await?
    else {
        let _ = progress_tx.send(SftpProgressEvent::Completed {
            local_paths: Vec::new(),
            files_done: 0,
            bytes_done: 0,
            cancelled: true,
        });
        return Err(MubError::ArchiveCancelled);
    };

    for rel_dir in &manifest.dirs_to_create {
        tokio::fs::create_dir_all(dest_dir.join(rel_dir)).await?;
    }

    let files_total = manifest.files.len();
    let bytes_total = manifest.total_bytes;
    let _ = progress_tx.send(SftpProgressEvent::Log(format!(
        "SFTP: downloading {files_total} file(s) ({}) to {}",
        fmt_bytes_short(bytes_total),
        dest_dir.display()
    )));

    let workers = if concurrency == 0 {
        DEFAULT_CONCURRENCY
    } else {
        concurrency.clamp(1, 8)
    };
    let semaphore = Arc::new(Semaphore::new(workers));
    let bytes_done = Arc::new(AtomicU64::new(0));
    let files_done = Arc::new(AtomicUsize::new(0));
    let current_file = Arc::new(AsyncMutex::new(String::new()));

    // Spawn throttled progress reporter.
    let reporter_stop = Arc::new(AtomicBool::new(false));
    let rep_stop_c = Arc::clone(&reporter_stop);
    let rep_bytes = Arc::clone(&bytes_done);
    let rep_files = Arc::clone(&files_done);
    let rep_cur = Arc::clone(&current_file);
    let rep_tx = progress_tx.clone();
    let started = Instant::now();
    let reporter_handle = tokio::spawn(async move {
        while !rep_stop_c.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if rep_stop_c.load(Ordering::Relaxed) {
                break;
            }
            let done_b = rep_bytes.load(Ordering::Relaxed);
            let done_f = rep_files.load(Ordering::Relaxed);
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let bps = done_b as f64 / elapsed;
            let cur = rep_cur.lock().await.clone();
            let _ = rep_tx.send(SftpProgressEvent::TransferProgress {
                files_done: done_f,
                files_total,
                bytes_done: done_b,
                bytes_total,
                current_file: cur,
                bytes_per_sec: bps,
            });
        }
    });

    let mut join_set = JoinSet::new();
    for task in manifest.files {
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| MubError::Sftp(format!("Semaphore closed: {e}")))?;
        let cli = Arc::clone(&client);
        let dst = dest_dir.join(&task.local_rel);
        let p_flag = Arc::clone(&pause);
        let c_flag = Arc::clone(&cancel);
        let b_done = Arc::clone(&bytes_done);
        let f_done = Arc::clone(&files_done);
        let cur_f = Arc::clone(&current_file);
        join_set.spawn(async move {
            let _permit = permit;
            let ok = download_single_file(
                &cli,
                &task.remote_path,
                &dst,
                &p_flag,
                &c_flag,
                &b_done,
                &cur_f,
            )
            .await?;
            if ok {
                f_done.fetch_add(1, Ordering::Relaxed);
            }
            Ok::<bool, MubError>(ok)
        });
    }

    let mut first_err: Option<MubError> = None;
    let mut was_cancelled = false;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                was_cancelled = true;
            }
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                    cancel.store(true, Ordering::Relaxed);
                }
            }
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(MubError::Sftp(format!("Download task panicked: {e}")));
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    reporter_stop.store(true, Ordering::Relaxed);
    let _ = reporter_handle.await;

    let final_bytes = bytes_done.load(Ordering::Relaxed);
    let final_files = files_done.load(Ordering::Relaxed);

    if let Some(err) = first_err {
        let _ = progress_tx.send(SftpProgressEvent::Error(err.to_string()));
        return Err(err);
    }

    if was_cancelled || cancel.load(Ordering::Relaxed) {
        let _ = progress_tx.send(SftpProgressEvent::Completed {
            local_paths: Vec::new(),
            files_done: final_files,
            bytes_done: final_bytes,
            cancelled: true,
        });
        return Err(MubError::ArchiveCancelled);
    }

    let elapsed = started.elapsed().as_secs_f64().max(0.05);
    let _ = progress_tx.send(SftpProgressEvent::TransferProgress {
        files_done: final_files,
        files_total,
        bytes_done: final_bytes,
        bytes_total,
        current_file: String::new(),
        bytes_per_sec: final_bytes as f64 / elapsed,
    });
    let _ = progress_tx.send(SftpProgressEvent::Completed {
        local_paths: manifest.top_local_paths.clone(),
        files_done: final_files,
        bytes_done: final_bytes,
        cancelled: false,
    });

    Ok(manifest.top_local_paths)
}

fn dir_total_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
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

fn build_single_snapshot_item(label: &str, snapshot_dir: &Path) -> ArchiveQueueItem {
    let mut top_zips = Vec::new();
    let mut has_dirs = false;
    let mut pngs = Vec::new();
    let mut other_files = Vec::new();

    if let Ok(rd) = fs::read_dir(snapshot_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                has_dirs = true;
            } else if p.is_file() {
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                match ext.as_str() {
                    "zip" => top_zips.push(p),
                    "png" => pngs.push(p),
                    _ => other_files.push(p),
                }
            }
        }
    }

    if !has_dirs && top_zips.len() == 1 && inspect_zip_is_world(&top_zips[0]).unwrap_or(false) {
        let zp = top_zips.remove(0);
        let total = dir_total_bytes(snapshot_dir);
        return ArchiveQueueItem {
            id: Uuid::new_v4().to_string(),
            label: label.to_string(),
            source_dir: snapshot_dir.to_path_buf(),
            mode: ArchiveItemMode::Standard,
            primary_zip: Some(zp),
            secondary_world_zips: Vec::new(),
            non_world_zips: Vec::new(),
            fallback_world_dir: None,
            renders: pngs,
            other_files,
            total_source_bytes: total,
            already_in_repo: false,
            selected: true,
            notes: vec!["sftp_single_snapshot".into()],
        };
    }

    let world_root = unwrap_single_dir(snapshot_dir);
    let total = dir_total_bytes(snapshot_dir);
    ArchiveQueueItem {
        id: Uuid::new_v4().to_string(),
        label: label.to_string(),
        source_dir: snapshot_dir.to_path_buf(),
        mode: ArchiveItemMode::Standard,
        primary_zip: None,
        secondary_world_zips: Vec::new(),
        non_world_zips: Vec::new(),
        fallback_world_dir: Some(world_root),
        renders: pngs,
        other_files,
        total_source_bytes: total,
        already_in_repo: false,
        selected: true,
        notes: vec!["sftp_single_snapshot".into()],
    }
}

/// Download selected remote entries into staging, archive them into `cfg` (Soho or Restic),
/// and clean up temporary staging files afterward.
#[allow(clippy::too_many_arguments)]
pub async fn download_and_archive_from_sftp(
    client: Arc<SftpClient>,
    remote_paths: Vec<String>,
    mode: SftpArchiveMode,
    existing_day_tags: HashSet<String>,
    cfg: ArchiveRepoConfig,
    tools_dir: PathBuf,
    default_staging: PathBuf,
    concurrency: usize,
    pause: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    let base_staging = cfg.effective_staging_dir(&default_staging);
    let batch_id = &Uuid::new_v4().to_string()[..8];
    let batch_dir = base_staging.join(format!("sftp_{batch_id}"));

    let (download_dest, single_label) = match &mode {
        SftpArchiveMode::SingleSnapshot { label } => {
            let safe_label = match sanitize_filename(label) {
                Ok(s) => s,
                Err(e) => {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(e.to_string()));
                    return;
                }
            };
            (batch_dir.join(&safe_label), Some(safe_label))
        }
        SftpArchiveMode::PerItemScan => (batch_dir.clone(), None),
    };

    let stage_label = single_label
        .clone()
        .unwrap_or_else(|| format!("{} item(s)", remote_paths.len()));

    let _ = progress_tx.send(ArchiveProgressEvent::Stage {
        index: 1,
        total: 1,
        label: stage_label.clone(),
        message: format!("Downloading from SFTP ({})...", client.host()),
    });

    // Bridge SFTP progress events into ArchiveProgressEvent.
    let (sftp_tx, mut sftp_rx) = mpsc::unbounded_channel();
    let bridge_tx = progress_tx.clone();
    let bridge_label = stage_label.clone();
    let bridge_task = tokio::spawn(async move {
        while let Some(ev) = sftp_rx.recv().await {
            match ev {
                SftpProgressEvent::Scanning {
                    files_found,
                    bytes_found,
                } => {
                    let _ = bridge_tx.send(ArchiveProgressEvent::ItemProgress {
                        label: bridge_label.clone(),
                        phase: "SFTP SCAN".into(),
                        percent: 0.0,
                        detail: format!(
                            "{files_found} file(s), {}",
                            fmt_bytes_short(bytes_found)
                        ),
                    });
                }
                SftpProgressEvent::TransferProgress {
                    files_done,
                    files_total,
                    bytes_done,
                    bytes_total,
                    current_file,
                    bytes_per_sec,
                } => {
                    let pct = if bytes_total > 0 {
                        (bytes_done as f32 / bytes_total as f32).clamp(0.0, 1.0)
                    } else if files_total > 0 {
                        (files_done as f32 / files_total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let mb_s = bytes_per_sec / (1024.0 * 1024.0);
                    let cur_part = if current_file.is_empty() {
                        String::new()
                    } else {
                        format!(" · {current_file}")
                    };
                    let _ = bridge_tx.send(ArchiveProgressEvent::ItemProgress {
                        label: bridge_label.clone(),
                        phase: "SFTP DL".into(),
                        percent: pct,
                        detail: format!(
                            "{files_done}/{files_total} · {} / {} · {mb_s:.1} MB/s{cur_part}",
                            fmt_bytes_short(bytes_done),
                            fmt_bytes_short(bytes_total)
                        ),
                    });
                }
                SftpProgressEvent::Log(msg) => {
                    let _ = bridge_tx.send(ArchiveProgressEvent::Log(msg));
                }
                SftpProgressEvent::Completed { .. } | SftpProgressEvent::Error(_) => {}
            }
        }
    });

    let dl_res = download_remote_entries(
        client,
        remote_paths,
        download_dest.clone(),
        concurrency,
        Arc::clone(&pause),
        Arc::clone(&cancel),
        sftp_tx,
    )
    .await;

    let _ = bridge_task.await;

    match dl_res {
        Err(MubError::ArchiveCancelled) => {
            let _ = remove_dir_all_with_retry_async(&batch_dir).await;
            let _ = progress_tx.send(ArchiveProgressEvent::Completed {
                processed: 0,
                total_raw: 0,
                total_packed_added: 0,
                cancelled: true,
            });
            return;
        }
        Err(e) => {
            let _ = remove_dir_all_with_retry_async(&batch_dir).await;
            let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                "SFTP download failed: {e}"
            )));
            return;
        }
        Ok(downloaded_top_paths) => {
            let items = if let Some(label) = single_label {
                vec![build_single_snapshot_item(&label, &download_dest)]
            } else {
                let mut scanned = scan_dropped_paths(&downloaded_top_paths, &existing_day_tags);
                for it in &mut scanned {
                    if !it.already_in_repo && it.mode != ArchiveItemMode::EmptySkip {
                        it.selected = true;
                    }
                }
                scanned
            };

            if items.is_empty() {
                let _ = remove_dir_all_with_retry_async(&batch_dir).await;
                let _ = progress_tx.send(ArchiveProgressEvent::Error(
                    "Nothing archivable found in downloaded SFTP files.".into(),
                ));
                return;
            }

            run_archive_queue(
                cfg,
                tools_dir,
                default_staging,
                items,
                pause,
                cancel,
                progress_tx.clone(),
            )
            .await;
        }
    }

    if let Err(e) = remove_dir_all_with_retry_async(&batch_dir).await {
        let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
            "Warning: failed to clean SFTP staging {}: {e}",
            batch_dir.display()
        )));
    }
}
