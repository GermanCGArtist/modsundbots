use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{Local, TimeZone, Utc};
use serde::Serialize;
use tokio::sync::mpsc;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use mub_base::error::{MubError, Result};
use mub_base::fs_util::{atomic_write_json, copy_dir_recursive};

use super::scanner::fmt_bytes_short;
use super::{ArchiveProgressEvent, ArchiveQueueItem};

fn is_safe_staging_dir(dir: &Path) -> bool {
    let is_root_name =
        |n: &str| n == "archive_stage" || n == "_staging" || n.starts_with("mub_archive_stage");
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if is_root_name(name) {
        return true;
    }
    if (name.starts_with("slot_") || name.starts_with("run_"))
        && let Some(p1) = dir.parent()
    {
        let p1_name = p1.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if is_root_name(p1_name) {
            return true;
        }
        if p1_name.starts_with("run_")
            && let Some(p2_name) = p1
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
            && is_root_name(p2_name)
        {
            return true;
        }
    }
    false
}

/// Retry `fs::remove_dir_all` to survive transient Windows Defender / Explorer / indexer locks (`os error 32`).
pub(crate) fn remove_dir_all_with_retry(dir: &Path) -> io::Result<()> {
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

/// Async variant of `remove_dir_all_with_retry` that yields to tokio between retries.
pub(crate) async fn remove_dir_all_with_retry_async(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let mut last_err = None;
    for attempt in 0..6 {
        let dir_c = dir.to_path_buf();
        match tokio::task::spawn_blocking(move || fs::remove_dir_all(&dir_c)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => {
                last_err = Some(e);
                if attempt < 5 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
            Err(e) => {
                last_err = Some(io::Error::other(e.to_string()));
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("remove_dir_all failed")))
}

/// Safely clear ONLY a dedicated staging directory (or `run_*` / `slot_*` child inside one).
pub fn clean_staging_dir(staging_dir: &Path) -> Result<()> {
    if !is_safe_staging_dir(staging_dir) {
        return Err(MubError::Archive(format!(
            "Refusing to clean unexpected staging path: {}",
            staging_dir.display()
        )));
    }
    remove_dir_all_with_retry(staging_dir).map_err(|e| {
        MubError::Archive(format!(
            "Failed to clean staging dir {}: {e}",
            staging_dir.display()
        ))
    })?;
    fs::create_dir_all(staging_dir)?;
    Ok(())
}

/// Create a fresh, uncontested `run_<id>` directory inside `base_staging` and best-effort prune old temp runs.
pub(crate) fn prepare_run_staging_root(base_staging: &Path) -> Result<PathBuf> {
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

pub(crate) fn remove_staging_slot(slot_dir: &Path) -> Result<()> {
    if !is_safe_staging_dir(slot_dir) {
        return Err(MubError::Archive(format!(
            "Refusing to remove unexpected staging slot: {}",
            slot_dir.display()
        )));
    }
    remove_dir_all_with_retry(slot_dir).map_err(|e| {
        MubError::Archive(format!(
            "Failed to remove staging slot {}: {e}",
            slot_dir.display()
        ))
    })
}

pub(crate) fn safe_extract_zip_with_progress(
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

pub(crate) fn move_or_copy_dir(src: &Path, dst: &Path) -> Result<()> {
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

pub(crate) fn stage_queue_item(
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
        safe_extract_zip_with_progress(pz, &raw_extract, &item.label, pause, cancel, progress_tx)?;
        let unwrapped = unwrap_single_dir(&raw_extract);
        if unwrapped == raw_extract {
            move_or_copy_dir(&raw_extract, &world_dest)?;
        } else {
            move_or_copy_dir(&unwrapped, &world_dest)?;
            let _ = remove_dir_all_with_retry(&raw_extract);
        }
    } else if let Some(ref fb) = item.fallback_world_dir {
        if item.extra_world_dirs.is_empty() {
            copy_dir_recursive(fb, &world_dest)?;
        } else {
            for dir in std::iter::once(fb).chain(&item.extra_world_dirs) {
                copy_dir_recursive(dir, &world_dest.join(dir.file_name().unwrap_or_default()))?;
            }
        }
    }

    for (idx, sz) in item.secondary_world_zips.iter().enumerate() {
        let sec_raw = slot_dir.join(format!("_sec_raw_{idx}"));
        safe_extract_zip_with_progress(sz, &sec_raw, &item.label, pause, cancel, None)?;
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
                    MubError::Launch(format!(
                        "Failed to copy {} -> {}: {e}",
                        r.display(),
                        dst.display()
                    ))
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
                    MubError::Launch(format!(
                        "Failed to copy {} -> {}: {e}",
                        f.display(),
                        dst.display()
                    ))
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
        secondary_world_zips: item
            .secondary_world_zips
            .iter()
            .map(|p| zip_meta(p))
            .collect(),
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
    atomic_write_json(&slot_dir.join("metadata.json"), &meta)?;

    Ok(ts_str)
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

pub(crate) fn zip_directory(src_dir: &Path, zip_path: &Path) -> Result<()> {
    if let Some(parent) = zip_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::create(zip_path)?;
    let mut zip = ZipWriter::new(file);
    let dir_opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

    let mut stack = vec![src_dir.to_path_buf()];
    let mut buf = vec![0u8; 256 * 1024];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)?.flatten().map(|e| e.path()).collect();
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

pub(crate) fn unique_child_dir(parent: &Path, base_name: &str) -> PathBuf {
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
