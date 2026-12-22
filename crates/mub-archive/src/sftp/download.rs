use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::Local;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, mpsc};
use tokio::task::JoinSet;
use uuid::Uuid;

use mub_base::error::{MubError, Result};
use mub_base::fs_util::{sanitize_filename, sanitize_rel_path};

use super::super::scanner::{fmt_bytes_short, inspect_zip_is_world, scan_dropped_paths};
use super::super::soho::mark_archived_items;
use super::super::staging::{remove_dir_all_with_retry_async, unwrap_single_dir};
use super::super::{
    ArchiveItemMode, ArchiveProgressEvent, ArchiveQueueItem, ArchiveRepoConfig, run_archive_queue,
};
use super::client::{SftpClient, SftpEntry, join_remote_path};

const DOWNLOAD_CHUNK_BYTES: usize = 256 * 1024;
const DEFAULT_CONCURRENCY: usize = 4;
const MAX_FILE_RETRIES: usize = 6;
const LARGE_FILE_THRESHOLD_BYTES: u64 = 100 * 1024 * 1024;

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
    let digits = super::super::scanner::day_digits(tag.trim())?;
    Some((digits.parse().ok()?, digits.len()))
}

/// Extract a calendar date and optional time embedded in a ZIP name.
fn zip_timestamp(name: &str) -> Option<(chrono::NaiveDate, chrono::NaiveTime)> {
    let (stem, ext) = name.rsplit_once('.')?;
    if !ext.eq_ignore_ascii_case("zip") {
        return None;
    }
    for (start, _) in stem.char_indices() {
        let Some(date) = stem.get(start..start + 10) else {
            continue;
        };
        if !matches!(date.as_bytes().get(4), Some(b'-' | b'_'))
            || !matches!(date.as_bytes().get(7), Some(b'-' | b'_'))
        {
            continue;
        }
        let Ok(date) = chrono::NaiveDate::parse_from_str(&date.replace('_', "-"), "%Y-%m-%d")
        else {
            continue;
        };
        let time = stem[start + 10..].trim_start_matches(['T', 't', '_', ' ']);
        let time = [(6, "%H%M%S"), (8, "%H:%M:%S"), (5, "%H-%M")]
            .into_iter()
            .find_map(|(len, format)| {
                chrono::NaiveTime::parse_from_str(time.get(..len)?, format).ok()
            })
            .unwrap_or_default();
        return Some((date, time));
    }
    None
}

fn ordered_remote_paths(mut paths: Vec<String>) -> Vec<(usize, String)> {
    // Original GUI batches are path-sorted. Keep those stable item directories
    // while processing dated ZIPs in chronological order.
    paths.sort();
    let mut ordered: Vec<_> = paths.into_iter().enumerate().collect();
    ordered.sort_by_cached_key(|(_, path)| {
        let timestamp = remote_leaf_name(path)
            .ok()
            .and_then(|name| zip_timestamp(&name));
        (timestamp.is_none(), timestamp)
    });
    ordered
}

fn dated_snapshot_label(source: &str, existing: &HashSet<String>) -> Option<String> {
    let original = source.rsplit_once('.')?.0;
    let stem = super::super::scanner::sanitize_filename(original);
    if existing.contains(original)
        || existing.contains(&stem)
        || existing.iter().any(|tag| {
            parse_day_tag(tag).is_some()
                && tag
                    .split_once("__")
                    .is_some_and(|(_, original)| original == stem)
        })
    {
        return None;
    }
    let day = suggest_next_snapshot_label(existing);
    let prefix = if parse_day_tag(&day).is_some() {
        day
    } else {
        "Day_1".into()
    };
    Some(format!("{prefix}__{stem}"))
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
    if entries.len() == 1 && !entries[0].is_dir && zip_timestamp(&entries[0].name).is_some() {
        return SftpArchiveMode::PerItemScan;
    }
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
    size: u64,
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

fn is_retryable_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    [
        "sender dropped",
        "session closed",
        "timeout",
        "timed out",
        "unexpected eof",
        "connection reset",
        "broken pipe",
        "disconnect",
        "channel closed",
        "ssh connection",
        "ssh transport",
        "connection aborted",
        "not connected",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_retryable_io_error(err: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::BrokenPipe
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::UnexpectedEof
        | ErrorKind::TimedOut
        | ErrorKind::Interrupted
        | ErrorKind::NotConnected => true,
        ErrorKind::PermissionDenied | ErrorKind::NotFound | ErrorKind::InvalidInput => false,
        _ => is_retryable_message(&err.to_string()),
    }
}

fn is_retryable_mub_error(err: &MubError) -> bool {
    match err {
        MubError::Auth(_)
        | MubError::SftpHostKeyUnknown { .. }
        | MubError::SftpHostKeyMismatch { .. }
        | MubError::ArchiveCancelled => false,
        MubError::Io(io_err) => is_retryable_io_error(io_err),
        MubError::Sftp(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("no such file")
                || lower.contains("permission denied")
                || lower.contains("was disconnected")
            {
                return false;
            }
            is_retryable_message(msg)
        }
        _ => false,
    }
}

async fn sleep_with_cancel(total: Duration, pause: &AtomicBool, cancel: &AtomicBool) -> bool {
    let step = Duration::from_millis(200);
    let mut elapsed = Duration::ZERO;
    while elapsed < total {
        if check_pause_cancel(pause, cancel).await {
            return true;
        }
        let slice = (total - elapsed).min(step);
        tokio::time::sleep(slice).await;
        elapsed += slice;
    }
    check_pause_cancel(pause, cancel).await
}

async fn metadata_with_reconnect(
    client: &SftpClient,
    path: &str,
) -> Result<russh_sftp::client::fs::Metadata> {
    let session_gen = client.session_generation().await;
    match client.metadata(path).await {
        Ok(m) => Ok(m),
        Err(e) if is_retryable_mub_error(&e) => {
            client.reconnect_if_stale(session_gen).await?;
            client.metadata(path).await
        }
        Err(e) => Err(e),
    }
}

async fn list_dir_with_reconnect(client: &SftpClient, path: &str) -> Result<Vec<SftpEntry>> {
    let session_gen = client.session_generation().await;
    match client.list_dir(path).await {
        Ok(entries) => Ok(entries),
        Err(e) if is_retryable_mub_error(&e) => {
            client.reconnect_if_stale(session_gen).await?;
            client.list_dir(path).await
        }
        Err(e) => Err(e),
    }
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

        let meta = metadata_with_reconnect(client, remote).await?;
        if meta.is_dir() {
            manifest.dirs_to_create.push(rel.clone());
            dir_queue.push_back((remote.to_string(), rel));
        } else {
            let size = meta.size.unwrap_or(0);
            manifest.total_bytes = manifest.total_bytes.saturating_add(size);
            manifest.files.push(RemoteFileTask {
                remote_path: remote.to_string(),
                local_rel: rel,
                size,
            });
        }
    }

    while let Some((remote_dir, rel_dir)) = dir_queue.pop_front() {
        if check_pause_cancel(pause, cancel).await {
            return Ok(None);
        }
        let entries = list_dir_with_reconnect(client, &remote_dir).await?;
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
                    size: entry.size,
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

#[allow(clippy::too_many_arguments)]
/// Format remaining transfer time from byte counters and live throughput.
pub fn format_sftp_eta(bytes_done: u64, bytes_total: u64, bytes_per_sec: f64) -> Option<String> {
    if bytes_total == 0
        || bytes_done >= bytes_total
        || !bytes_per_sec.is_finite()
        || bytes_per_sec < 1024.0
    {
        return None;
    }
    let remaining = (bytes_total - bytes_done) as f64;
    let secs = (remaining / bytes_per_sec).ceil().max(0.0) as u64;
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        Some(format!("ETA {h}h {m:02}m"))
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        Some(format!("ETA {m}m {s:02}s"))
    } else {
        Some(format!("ETA {secs}s"))
    }
}

fn sftp_job_dir_name(
    host: &str,
    port: u16,
    repo_name: &str,
    mode: &SftpArchiveMode,
    remote_paths: &[String],
) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(host.trim().to_ascii_lowercase().as_bytes());
    hasher.update([0]);
    hasher.update(port.to_le_bytes());
    hasher.update([0]);
    hasher.update(repo_name.trim().as_bytes());
    hasher.update([0]);
    match mode {
        SftpArchiveMode::SingleSnapshot { label } => {
            hasher.update(b"single:");
            hasher.update(label.trim().as_bytes());
        }
        SftpArchiveMode::PerItemScan => {
            hasher.update(b"per_item");
        }
    }
    let mut sorted: Vec<&str> = remote_paths.iter().map(|s| s.trim()).collect();
    sorted.sort_unstable();
    for p in sorted {
        hasher.update([0]);
        hasher.update(p.as_bytes());
    }
    let hex_str = hex::encode(hasher.finalize());
    format!("sftp_job_{}", &hex_str[..12])
}

#[allow(clippy::too_many_arguments)]
async fn download_single_file(
    client: &SftpClient,
    remote_path: &str,
    local_path: &Path,
    expected_size: u64,
    pause: &AtomicBool,
    cancel: &AtomicBool,
    bytes_done: &AtomicU64,
    resumed_bytes: &AtomicU64,
    current_file: &AsyncMutex<String>,
    progress_tx: &mpsc::UnboundedSender<SftpProgressEvent>,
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

    // Skip already-completed files when resuming a staged job.
    if expected_size > 0
        && let Ok(meta) = tokio::fs::metadata(local_path).await
        && meta.is_file()
        && meta.len() == expected_size
    {
        bytes_done.fetch_add(expected_size, Ordering::Relaxed);
        resumed_bytes.fetch_add(expected_size, Ordering::Relaxed);
        let _ = progress_tx.send(SftpProgressEvent::Log(format!(
            "SFTP: skipping completed file '{remote_path}' ({})",
            fmt_bytes_short(expected_size)
        )));
        return Ok(true);
    }

    let part_name = format!(
        "{}.mub_part",
        local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
    );
    let part_path = local_path.with_file_name(part_name);

    let mut file_bytes_counted: u64 = 0;
    if let Ok(meta) = tokio::fs::metadata(&part_path).await
        && meta.is_file()
        && meta.len() > 0
    {
        let existing = meta.len();
        if expected_size > 0 && existing > expected_size {
            let _ = tokio::fs::remove_file(&part_path).await;
        } else {
            file_bytes_counted = existing;
            bytes_done.fetch_add(existing, Ordering::Relaxed);
            resumed_bytes.fetch_add(existing, Ordering::Relaxed);
            let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                "SFTP: resuming '{remote_path}' from {}",
                fmt_bytes_short(existing)
            )));
        }
    }

    let mut attempt: usize = 0;

    loop {
        if check_pause_cancel(pause, cancel).await {
            return Ok(false);
        }

        let mut disk_offset = tokio::fs::metadata(&part_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        if file_bytes_counted > disk_offset {
            bytes_done.fetch_sub(file_bytes_counted - disk_offset, Ordering::Relaxed);
            file_bytes_counted = disk_offset;
        } else if disk_offset > file_bytes_counted {
            bytes_done.fetch_add(disk_offset - file_bytes_counted, Ordering::Relaxed);
            file_bytes_counted = disk_offset;
        }

        let mut failed_gen = client.session_generation().await;
        let open_res = client.open_read_with_gen(remote_path).await;
        let (mut remote_file, session_gen) = match open_res {
            Ok(pair) => pair,
            Err(e) => {
                if !is_retryable_mub_error(&e) || attempt >= MAX_FILE_RETRIES {
                    return Err(e);
                }
                attempt += 1;
                let delay_secs = (2u64 << (attempt - 1).min(4)).min(30);
                let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                    "SFTP: open dropped on '{remote_path}' ({e}); reconnecting in {delay_secs}s (attempt {attempt}/{MAX_FILE_RETRIES}, resuming from {})...",
                    fmt_bytes_short(disk_offset)
                )));
                if sleep_with_cancel(Duration::from_secs(delay_secs), pause, cancel).await {
                    return Ok(false);
                }
                match client.reconnect_if_stale(failed_gen).await {
                    Ok(_) => {
                        let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                            "SFTP: reconnected to {}:{} — resuming '{remote_path}' from {}",
                            client.host(),
                            client.port(),
                            fmt_bytes_short(disk_offset)
                        )));
                    }
                    Err(re) => {
                        if !is_retryable_mub_error(&re) || attempt >= MAX_FILE_RETRIES {
                            return Err(re);
                        }
                        let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                            "SFTP: reconnect attempt {attempt}/{MAX_FILE_RETRIES} failed ({re}); will retry..."
                        )));
                    }
                }
                continue;
            }
        };
        failed_gen = session_gen;

        if disk_offset > 0 {
            let mut size_changed = false;
            if let Ok(meta) = remote_file.metadata().await
                && let Some(remote_sz) = meta.size
                && ((expected_size > 0 && remote_sz != expected_size) || disk_offset > remote_sz)
            {
                size_changed = true;
                let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                    "SFTP: remote file '{remote_path}' changed size ({} -> {}); restarting from 0...",
                    fmt_bytes_short(expected_size),
                    fmt_bytes_short(remote_sz)
                )));
            }

            if size_changed {
                let _ = tokio::fs::remove_file(&part_path).await;
                if file_bytes_counted > 0 {
                    bytes_done.fetch_sub(file_bytes_counted, Ordering::Relaxed);
                    file_bytes_counted = 0;
                }
                disk_offset = 0;
            } else if let Err(e) = remote_file.seek(SeekFrom::Start(disk_offset)).await {
                let reason = client.last_disconnect_reason().await;
                let err_detail = match reason {
                    Some(r) => format!("{e} ({r})"),
                    None => e.to_string(),
                };
                if !is_retryable_io_error(&e) || attempt >= MAX_FILE_RETRIES {
                    return Err(MubError::Sftp(format!(
                        "Seek failed for '{remote_path}' at {disk_offset}: {err_detail}"
                    )));
                }
                attempt += 1;
                let delay_secs = (2u64 << (attempt - 1).min(4)).min(30);
                let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                    "SFTP: seek dropped on '{remote_path}' ({err_detail}); reconnecting in {delay_secs}s (attempt {attempt}/{MAX_FILE_RETRIES}, resuming from {})...",
                    fmt_bytes_short(disk_offset)
                )));
                if sleep_with_cancel(Duration::from_secs(delay_secs), pause, cancel).await {
                    return Ok(false);
                }
                match client.reconnect_if_stale(failed_gen).await {
                    Ok(_) => {
                        let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                            "SFTP: reconnected to {}:{} — resuming '{remote_path}' from {}",
                            client.host(),
                            client.port(),
                            fmt_bytes_short(disk_offset)
                        )));
                    }
                    Err(re) => {
                        if !is_retryable_mub_error(&re) || attempt >= MAX_FILE_RETRIES {
                            return Err(re);
                        }
                        let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                            "SFTP: reconnect attempt {attempt}/{MAX_FILE_RETRIES} failed ({re}); will retry..."
                        )));
                    }
                }
                continue;
            }
        }

        let local_file = if disk_offset == 0 {
            tokio::fs::File::create(&part_path).await?
        } else {
            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false) // resuming: keep what is already on disk
                .open(&part_path)
                .await?;
            f.set_len(disk_offset).await?;
            f.seek(SeekFrom::Start(disk_offset)).await?;
            f
        };
        let mut writer = BufWriter::with_capacity(DOWNLOAD_CHUNK_BYTES, local_file);
        let mut buf = vec![0u8; DOWNLOAD_CHUNK_BYTES];
        let mut retry_err_detail: Option<String> = None;

        loop {
            if check_pause_cancel(pause, cancel).await {
                let _ = writer.flush().await;
                drop(writer);
                return Ok(false);
            }
            let n = match remote_file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    let _ = writer.flush().await;
                    let reason = client.last_disconnect_reason().await;
                    let err_detail = match reason {
                        Some(r) => format!("{e} ({r})"),
                        None => e.to_string(),
                    };
                    if !is_retryable_io_error(&e) || attempt >= MAX_FILE_RETRIES {
                        let _ = writer.flush().await;
                        drop(writer);
                        let suffix = if attempt > 0 {
                            format!(" after {attempt} reconnect attempt(s)")
                        } else {
                            String::new()
                        };
                        return Err(MubError::Sftp(format!(
                            "Read failed for '{remote_path}'{suffix}: {err_detail}"
                        )));
                    }
                    retry_err_detail = Some(err_detail);
                    break;
                }
            };
            if let Err(e) = writer.write_all(&buf[..n]).await {
                let _ = writer.flush().await;
                drop(writer);
                return Err(MubError::Io(e));
            }
            bytes_done.fetch_add(n as u64, Ordering::Relaxed);
            file_bytes_counted = file_bytes_counted.saturating_add(n as u64);
        }

        if let Some(err_detail) = retry_err_detail {
            drop(writer);
            drop(remote_file);
            attempt += 1;
            let delay_secs = (2u64 << (attempt - 1).min(4)).min(30);
            let resume_from = tokio::fs::metadata(&part_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                "SFTP: connection dropped on '{remote_path}' ({err_detail}); reconnecting in {delay_secs}s (attempt {attempt}/{MAX_FILE_RETRIES}, resuming from {})...",
                fmt_bytes_short(resume_from)
            )));
            if sleep_with_cancel(Duration::from_secs(delay_secs), pause, cancel).await {
                return Ok(false);
            }
            match client.reconnect_if_stale(failed_gen).await {
                Ok(_) => {
                    let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                        "SFTP: reconnected to {}:{} — resuming '{remote_path}' from {}",
                        client.host(),
                        client.port(),
                        fmt_bytes_short(resume_from)
                    )));
                }
                Err(re) => {
                    if !is_retryable_mub_error(&re) || attempt >= MAX_FILE_RETRIES {
                        return Err(re);
                    }
                    let _ = progress_tx.send(SftpProgressEvent::Log(format!(
                        "SFTP: reconnect attempt {attempt}/{MAX_FILE_RETRIES} failed ({re}); will retry..."
                    )));
                }
            }
            continue;
        }

        writer.flush().await?;
        drop(writer);
        break;
    }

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

    let Some(mut manifest) = walk_remote_entries(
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

    // Download smaller files first so large (>= 100 MiB) files don't occupy all worker slots behind large_file_sem.
    manifest
        .files
        .sort_by_key(|f| f.size >= LARGE_FILE_THRESHOLD_BYTES);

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
    let large_file_sem = Arc::new(Semaphore::new(1));
    let bytes_done = Arc::new(AtomicU64::new(0));
    let resumed_bytes = Arc::new(AtomicU64::new(0));
    let files_done = Arc::new(AtomicUsize::new(0));
    let current_file = Arc::new(AsyncMutex::new(String::new()));

    // Spawn throttled progress reporter.
    let reporter_stop = Arc::new(AtomicBool::new(false));
    let rep_stop_c = Arc::clone(&reporter_stop);
    let rep_bytes = Arc::clone(&bytes_done);
    let rep_resumed = Arc::clone(&resumed_bytes);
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
            let resumed_b = rep_resumed.load(Ordering::Relaxed);
            let done_f = rep_files.load(Ordering::Relaxed);
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let bps = done_b.saturating_sub(resumed_b) as f64 / elapsed;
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
        let large_permit = if task.size >= LARGE_FILE_THRESHOLD_BYTES {
            Some(
                large_file_sem
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|e| MubError::Sftp(format!("Large-file semaphore closed: {e}")))?,
            )
        } else {
            None
        };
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
        let r_bytes = Arc::clone(&resumed_bytes);
        let f_done = Arc::clone(&files_done);
        let cur_f = Arc::clone(&current_file);
        let p_tx = progress_tx.clone();
        join_set.spawn(async move {
            let _large_permit = large_permit;
            let _permit = permit;
            let ok = download_single_file(
                &cli,
                &task.remote_path,
                &dst,
                task.size,
                &p_flag,
                &c_flag,
                &b_done,
                &r_bytes,
                &cur_f,
                &p_tx,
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
    let final_resumed = resumed_bytes.load(Ordering::Relaxed);
    let _ = progress_tx.send(SftpProgressEvent::TransferProgress {
        files_done: final_files,
        files_total,
        bytes_done: final_bytes,
        bytes_total,
        current_file: String::new(),
        bytes_per_sec: final_bytes.saturating_sub(final_resumed) as f64 / elapsed,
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
            extra_world_dirs: Vec::new(),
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
        extra_world_dirs: Vec::new(),
        renders: pngs,
        other_files,
        total_source_bytes: total,
        already_in_repo: false,
        selected: true,
        notes: vec!["sftp_single_snapshot".into()],
    }
}

fn spawn_sftp_progress_bridge(
    stage_label: String,
    progress_tx: mpsc::UnboundedSender<ArchiveProgressEvent>,
) -> (
    mpsc::UnboundedSender<SftpProgressEvent>,
    tokio::task::JoinHandle<()>,
) {
    let (sftp_tx, mut sftp_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        while let Some(ev) = sftp_rx.recv().await {
            match ev {
                SftpProgressEvent::Scanning {
                    files_found,
                    bytes_found,
                } => {
                    let _ = progress_tx.send(ArchiveProgressEvent::ItemProgress {
                        label: stage_label.clone(),
                        phase: "SFTP SCAN".into(),
                        percent: 0.0,
                        detail: format!("{files_found} file(s), {}", fmt_bytes_short(bytes_found)),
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
                    let eta_part = format_sftp_eta(bytes_done, bytes_total, bytes_per_sec)
                        .map(|s| format!(" · {s}"))
                        .unwrap_or_default();
                    let cur_part = if current_file.is_empty() {
                        String::new()
                    } else {
                        format!(" · {current_file}")
                    };
                    let _ = progress_tx.send(ArchiveProgressEvent::ItemProgress {
                        label: stage_label.clone(),
                        phase: "SFTP DL".into(),
                        percent: pct,
                        detail: format!(
                            "{files_done}/{files_total} · {} / {} · {mb_s:.1} MB/s{eta_part}{cur_part}",
                            fmt_bytes_short(bytes_done),
                            fmt_bytes_short(bytes_total)
                        ),
                    });
                }
                SftpProgressEvent::Log(msg) => {
                    let _ = progress_tx.send(ArchiveProgressEvent::Log(msg));
                }
                SftpProgressEvent::Completed { .. } | SftpProgressEvent::Error(_) => {}
            }
        }
    });
    (sftp_tx, handle)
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
    let batch_dir = base_staging.join(sftp_job_dir_name(
        client.host(),
        client.port(),
        &cfg.name,
        &mode,
        &remote_paths,
    ));

    if matches!(mode, SftpArchiveMode::PerItemScan) {
        let source = if cfg.has_local() {
            super::super::RepoSource::Local
        } else {
            super::super::RepoSource::GoogleDrive
        };
        let mut existing_day_tags =
            match super::super::list_snapshots(&tools_dir, &cfg, source).await {
                Ok(snapshots) => snapshots
                    .into_iter()
                    .filter_map(|s| s.day_tag)
                    .collect::<HashSet<_>>(),
                Err(error) => {
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "SFTP archive could not read the destination timeline: {error}"
                    )));
                    return;
                }
            };
        let ordered = ordered_remote_paths(remote_paths);
        let total_remote = ordered.len();
        let mut total_processed = 0usize;
        let mut total_raw = 0u64;
        let mut total_packed_added = 0u64;
        let mut was_cancelled = false;

        for (idx, (staging_index, remote_path)) in ordered.into_iter().enumerate() {
            if check_pause_cancel(&pause, &cancel).await {
                was_cancelled = true;
                break;
            }

            let item_label = remote_leaf_name(&remote_path).unwrap_or_else(|_| remote_path.clone());
            let dated_label = if zip_timestamp(&item_label).is_some() {
                let Some(label) = dated_snapshot_label(&item_label, &existing_day_tags) else {
                    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                        "SFTP: {item_label} is already archived; skipping."
                    )));
                    continue;
                };
                Some(label)
            } else {
                None
            };
            let item_dir = batch_dir.join(format!("item_{:03}", staging_index + 1));

            let _ = progress_tx.send(ArchiveProgressEvent::Stage {
                index: idx + 1,
                total: total_remote,
                label: item_label.clone(),
                message: format!("Downloading from SFTP ({})...", client.host()),
            });

            let (sftp_tx, bridge_task) =
                spawn_sftp_progress_bridge(item_label.clone(), progress_tx.clone());
            let dl_res = download_remote_entries(
                Arc::clone(&client),
                vec![remote_path.clone()],
                item_dir.clone(),
                concurrency,
                Arc::clone(&pause),
                Arc::clone(&cancel),
                sftp_tx,
            )
            .await;
            let _ = bridge_task.await;

            match dl_res {
                Err(MubError::ArchiveCancelled) => {
                    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                        "SFTP: partial download kept in {} for resume.",
                        item_dir.display()
                    )));
                    was_cancelled = true;
                    break;
                }
                Err(e) => {
                    let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                        "SFTP: partial download kept in {} for resume.",
                        item_dir.display()
                    )));
                    if total_processed > 0 {
                        let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                            "SFTP: {total_processed} earlier item(s) were already archived before failure."
                        )));
                    }
                    let _ = progress_tx.send(ArchiveProgressEvent::Error(format!(
                        "SFTP download failed: {e}"
                    )));
                    return;
                }
                Ok(downloaded_top_paths) => {
                    let mut items = scan_dropped_paths(&downloaded_top_paths, &existing_day_tags);
                    mark_archived_items(&mut items, cfg.engine, &existing_day_tags);
                    for it in &mut items {
                        if let Some(label) = &dated_label {
                            it.label = label.clone();
                        }
                        if !it.already_in_repo && it.mode != ArchiveItemMode::EmptySkip {
                            it.selected = true;
                        }
                    }

                    if items.is_empty() {
                        let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                            "Warning: nothing archivable found in '{item_label}'; skipping."
                        )));
                        let _ = remove_dir_all_with_retry_async(&item_dir).await;
                        continue;
                    }

                    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
                    let outer_tx = progress_tx.clone();
                    let outer_idx = idx + 1;
                    let fwd_task = tokio::spawn(async move {
                        let mut sub_processed = 0usize;
                        let mut sub_raw = 0u64;
                        let mut sub_packed = 0u64;
                        let mut sub_cancelled = false;
                        let mut sub_err: Option<String> = None;
                        let mut sub_failed: Option<String> = None;
                        let mut finished_labels: Vec<String> = Vec::new();

                        while let Some(ev) = sub_rx.recv().await {
                            match ev {
                                ArchiveProgressEvent::Stage {
                                    index,
                                    total,
                                    label,
                                    message,
                                } => {
                                    let (mapped_idx, mapped_tot) = if total == 1 {
                                        (outer_idx, total_remote)
                                    } else {
                                        (index, total)
                                    };
                                    let _ = outer_tx.send(ArchiveProgressEvent::Stage {
                                        index: mapped_idx,
                                        total: mapped_tot,
                                        label,
                                        message,
                                    });
                                }
                                ArchiveProgressEvent::ItemFinished {
                                    index,
                                    total,
                                    label,
                                    mode,
                                    snapshot_id,
                                    raw_bytes,
                                    packed_added,
                                    elapsed_secs,
                                } => {
                                    finished_labels.push(label.clone());
                                    let (mapped_idx, mapped_tot) = if total == 1 {
                                        (outer_idx, total_remote)
                                    } else {
                                        (index, total)
                                    };
                                    let _ = outer_tx.send(ArchiveProgressEvent::ItemFinished {
                                        index: mapped_idx,
                                        total: mapped_tot,
                                        label,
                                        mode,
                                        snapshot_id,
                                        raw_bytes,
                                        packed_added,
                                        elapsed_secs,
                                    });
                                }
                                ArchiveProgressEvent::ItemSkipped {
                                    index,
                                    total,
                                    label,
                                    reason,
                                } => {
                                    let (mapped_idx, mapped_tot) = if total == 1 {
                                        (outer_idx, total_remote)
                                    } else {
                                        (index, total)
                                    };
                                    let _ = outer_tx.send(ArchiveProgressEvent::ItemSkipped {
                                        index: mapped_idx,
                                        total: mapped_tot,
                                        label,
                                        reason,
                                    });
                                }
                                ArchiveProgressEvent::ItemFailed {
                                    index,
                                    total,
                                    label,
                                    error,
                                } => {
                                    sub_failed = Some(format!("{label}: {error}"));
                                    let (mapped_idx, mapped_tot) = if total == 1 {
                                        (outer_idx, total_remote)
                                    } else {
                                        (index, total)
                                    };
                                    let _ = outer_tx.send(ArchiveProgressEvent::ItemFailed {
                                        index: mapped_idx,
                                        total: mapped_tot,
                                        label,
                                        error,
                                    });
                                }
                                ArchiveProgressEvent::Completed {
                                    processed,
                                    total_raw,
                                    total_packed_added,
                                    cancelled,
                                } => {
                                    sub_processed = sub_processed.saturating_add(processed);
                                    sub_raw = sub_raw.saturating_add(total_raw);
                                    sub_packed = sub_packed.saturating_add(total_packed_added);
                                    sub_cancelled = sub_cancelled || cancelled;
                                }
                                ArchiveProgressEvent::Error(err) => {
                                    sub_err = Some(err.clone());
                                    let _ = outer_tx.send(ArchiveProgressEvent::Error(err));
                                }
                                other => {
                                    let _ = outer_tx.send(other);
                                }
                            }
                        }

                        // Do not download the rest while backups fail. The queue is done
                        // now, so this can end the job.
                        if sub_err.is_none()
                            && !sub_cancelled
                            && let Some(failed) = sub_failed
                        {
                            let msg = format!("SFTP archive stopped after a failed item: {failed}");
                            sub_err = Some(msg.clone());
                            let _ = outer_tx.send(ArchiveProgressEvent::Error(msg));
                        }

                        (
                            sub_processed,
                            sub_raw,
                            sub_packed,
                            sub_cancelled,
                            sub_err,
                            finished_labels,
                        )
                    });

                    run_archive_queue(
                        cfg.clone(),
                        tools_dir.clone(),
                        default_staging.clone(),
                        items,
                        Arc::clone(&pause),
                        Arc::clone(&cancel),
                        sub_tx,
                    )
                    .await;

                    let (
                        sub_processed,
                        sub_raw,
                        sub_packed,
                        sub_cancelled,
                        sub_err,
                        finished_labels,
                    ) = match fwd_task.await {
                        Ok(res) => res,
                        Err(e) => (
                            0,
                            0,
                            0,
                            false,
                            Some(format!("Archive progress task panicked: {e}")),
                            Vec::new(),
                        ),
                    };

                    let _ = remove_dir_all_with_retry_async(&item_dir).await;

                    for lbl in finished_labels {
                        existing_day_tags.insert(lbl);
                    }
                    total_processed = total_processed.saturating_add(sub_processed);
                    total_raw = total_raw.saturating_add(sub_raw);
                    total_packed_added = total_packed_added.saturating_add(sub_packed);

                    if sub_err.is_some() {
                        let _ = remove_dir_all_with_retry_async(&batch_dir).await;
                        return;
                    }
                    if sub_cancelled {
                        was_cancelled = true;
                        break;
                    }
                }
            }
        }

        if !was_cancelled && let Err(e) = remove_dir_all_with_retry_async(&batch_dir).await {
            let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                "Warning: failed to clean SFTP staging {}: {e}",
                batch_dir.display()
            )));
        }

        let _ = progress_tx.send(ArchiveProgressEvent::Completed {
            processed: total_processed,
            total_raw,
            total_packed_added,
            cancelled: was_cancelled,
        });
        return;
    }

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

    let (sftp_tx, bridge_task) = spawn_sftp_progress_bridge(stage_label, progress_tx.clone());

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
            let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                "SFTP: partial download kept in {} for resume — re-run the same download & archive to continue.",
                batch_dir.display()
            )));
            let _ = progress_tx.send(ArchiveProgressEvent::Completed {
                processed: 0,
                total_raw: 0,
                total_packed_added: 0,
                cancelled: true,
            });
            return;
        }
        Err(e) => {
            let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                "SFTP: partial download kept in {} for resume — re-run the same download & archive to continue.",
                batch_dir.display()
            )));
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
                mark_archived_items(&mut scanned, cfg.engine, &existing_day_tags);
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

#[cfg(test)]
mod timeline_tests {
    use super::*;

    #[test]
    fn dated_sftp_archives_keep_staging_paths_and_continue_day_labels() {
        let early = "/z/archive-2026-12-12T102318Z.zip";
        let late = "/a/archive-2026-12-13T193814Z.zip";
        let unknown = "/other.zip";
        assert_eq!(
            ordered_remote_paths(vec![late.into(), early.into(), unknown.into()]),
            vec![(2, early.into()), (0, late.into()), (1, unknown.into())]
        );
        let mut existing = HashSet::from(["Day_713".into(), "archive-2026-12-11T102318Z".into()]);
        let first = dated_snapshot_label("archive-2026-12-12T102318Z.zip", &existing).unwrap();
        assert_eq!(first, "Day_714__archive-2026-12-12T102318Z");
        existing.insert(first);
        assert!(dated_snapshot_label("archive-2026-12-12T102318Z.zip", &existing).is_none());
        assert!(dated_snapshot_label("archive-2026-12-11T102318Z.zip", &existing).is_none());
        assert_eq!(
            dated_snapshot_label("archive-2026-12-13T193814Z.zip", &existing).as_deref(),
            Some("Day_715__archive-2026-12-13T193814Z")
        );
    }

    #[test]
    fn date_parser_orders_by_time_and_ignores_invalid_dates() {
        assert!(
            zip_timestamp("world-2026-12-13T091100Z.ZIP")
                < zip_timestamp("world-2026-12-13T111100Z.zip")
        );
        assert!(zip_timestamp("world-2026-02-31.zip").is_none());
        assert!(zip_timestamp("world-2026-12-13.txt").is_none());
    }
}
