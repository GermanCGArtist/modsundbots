use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use mub_base::error::{MubError, Result};
use mub_base::paths::AppPaths;

use super::codec::{parse_chunk_index, sort_chunk_entries};
use super::scanner::read_temp_metadata;
use super::targets::sanitize_name;
use super::{
    CLIP_SIDECAR_SUFFIX, ChunkMetaEntry, ClipSidecar, OrphanedTempRecording, ReplayClip,
    default_slot_id, is_pid_alive,
};
pub fn recover_orphaned_recording(
    paths: &AppPaths,
    orphan: &OrphanedTempRecording,
) -> Result<ReplayClip> {
    if let Some(pid) = orphan.flashback_pid
        && is_pid_alive(pid)
    {
        return Err(MubError::Replay(format!(
            "Cannot recover '{}': process {pid} is still running",
            orphan.temp_dir.display()
        )));
    }
    if !orphan.temp_dir.is_dir() {
        return Err(MubError::Replay(format!(
            "Orphaned recording folder does not exist: {}",
            orphan.temp_dir.display()
        )));
    }

    let mut meta = read_temp_metadata(&orphan.temp_dir).ok_or_else(|| {
        MubError::Replay(format!(
            "No valid metadata.json or metadata.json.old found in {}",
            orphan.temp_dir.display()
        ))
    })?;

    // Filter chunks to files that actually exist in temp_dir, sorted numerically
    meta.chunks
        .0
        .retain(|(name, _)| orphan.temp_dir.join(name).is_file());
    sort_chunk_entries(&mut meta.chunks.0);
    if meta.chunks.0.is_empty() {
        // Fallback: discover any c*.flashback on disk if metadata had empty chunks
        let mut disk_chunks = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&orphan.temp_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && let Some(name) = p.file_name().and_then(|s| s.to_str())
                    && parse_chunk_index(name).is_some()
                {
                    disk_chunks.push((name.to_string(), ChunkMetaEntry::default()));
                }
            }
        }
        sort_chunk_entries(&mut disk_chunks);
        meta.chunks.0 = disk_chunks;
    }

    let computed_ticks: u64 = meta.chunks.0.iter().map(|(_, c)| c.duration).sum();
    if computed_ticks > 0 {
        meta.total_ticks = computed_ticks;
    }
    meta.flashback_pid = None;

    let session_id = orphan
        .in_progress
        .as_ref()
        .map(|ip| ip.session_id.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("recovered_{}", orphan.profile_id));
    let slot_id = orphan
        .in_progress
        .as_ref()
        .map(|ip| ip.slot_id.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_slot_id);
    let segment_seq = orphan
        .in_progress
        .as_ref()
        .map(|ip| ip.segment_seq)
        .filter(|&s| s > 0)
        .unwrap_or(1);
    let bot_name = orphan
        .in_progress
        .as_ref()
        .map(|ip| ip.bot_name.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| orphan.profile_name.clone())
        .unwrap_or_else(|| orphan.profile_id.clone());

    let out_dir = paths.replays_raw_dir().join(sanitize_name(&session_id));
    std::fs::create_dir_all(&out_dir)?;

    let base_stem = format!(
        "seg_{:04}_{}_{}",
        segment_seq,
        sanitize_name(&slot_id),
        sanitize_name(&bot_name)
    );
    let mut stem = base_stem.clone();
    if out_dir.join(format!("{stem}.zip")).exists() {
        let short_id = &Uuid::new_v4().simple().to_string()[..6];
        stem = format!("{base_stem}_rec_{short_id}");
    }

    let clip_filename = format!("{stem}.zip");
    let zip_path = out_dir.join(&clip_filename);
    let tmp_zip_path = out_dir.join(format!("{stem}.zip.tmp"));
    let sidecar_path = out_dir.join(format!("{stem}{CLIP_SIDECAR_SUFFIX}"));
    let tmp_sidecar_path = out_dir.join(format!("{stem}{CLIP_SIDECAR_SUFFIX}.tmp"));

    let deflate_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1));

    {
        let out_file = BufWriter::new(File::create(&tmp_zip_path)?);
        let mut zip = ZipWriter::new(out_file);

        // 1. metadata.json
        zip.start_file("metadata.json", deflate_opts)?;
        let meta_json = serde_json::to_string_pretty(&meta)?;
        zip.write_all(meta_json.as_bytes())?;

        // 2. icon.png
        let icon_path = orphan.temp_dir.join("icon.png");
        if icon_path.is_file() {
            zip.start_file("icon.png", deflate_opts)?;
            let mut f = File::open(&icon_path)?;
            std::io::copy(&mut f, &mut zip)?;
        }

        // 3. level_chunk_caches/* and legacy level_chunk_cache
        let legacy_cache = orphan.temp_dir.join("level_chunk_cache");
        if legacy_cache.is_file() {
            zip.start_file("level_chunk_cache", deflate_opts)?;
            let mut f = File::open(&legacy_cache)?;
            std::io::copy(&mut f, &mut zip)?;
        }
        let caches_dir = orphan.temp_dir.join("level_chunk_caches");
        if caches_dir.is_dir() {
            let mut cache_files: Vec<(u64, String, PathBuf)> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&caches_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && let Some(name) = p.file_name().and_then(|s| s.to_str())
                    {
                        let idx = name.parse::<u64>().unwrap_or(u64::MAX);
                        cache_files.push((idx, name.to_string(), p));
                    }
                }
            }
            cache_files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (_, name, p) in cache_files {
                zip.start_file(format!("level_chunk_caches/{name}"), deflate_opts)?;
                let mut f = File::open(&p)?;
                std::io::copy(&mut f, &mut zip)?;
            }
        }

        // 4. Existing c*.flashback files
        for (chunk_name, _) in &meta.chunks.0 {
            let chunk_path = orphan.temp_dir.join(chunk_name);
            if chunk_path.is_file() {
                zip.start_file(chunk_name, deflate_opts)?;
                let mut f = File::open(&chunk_path)?;
                std::io::copy(&mut f, &mut zip)?;
            }
        }

        zip.finish()?;
    }

    if let Err(e) = std::fs::rename(&tmp_zip_path, &zip_path) {
        let _ = std::fs::remove_file(&tmp_zip_path);
        return Err(e.into());
    }

    let zip_len = std::fs::metadata(&zip_path)?.len();
    let now_ms = Utc::now().timestamp_millis();

    let sidecar = if let Some(ip) = &orphan.in_progress {
        ClipSidecar {
            schema_version: ip.schema_version,
            job_id: ip.job_id.clone(),
            project_name: ip.project_name.clone(),
            session_id: session_id.clone(),
            slot_id: ip.slot_id.clone(),
            segment_seq: ip.segment_seq,
            bot_name: ip.bot_name.clone(),
            bot_uuid: ip.bot_uuid.clone(),
            profile_id: ip.profile_id.clone(),
            world: ip.world.clone(),
            dimension: ip.dimension.clone(),
            mc_version: ip.mc_version.clone(),
            flashback_version: None,
            clip_file: Some(clip_filename),
            start_utc_ms: ip.start_utc_ms,
            end_utc_ms: now_ms.max(ip.start_utc_ms),
            duration_ticks: meta.total_ticks,
            start_reason: ip.start_reason.clone(),
            end_reason: "recovered".to_string(),
            file_size_bytes: Some(zip_len),
            chunks_worked: Vec::new(),
            path_samples: Vec::new(),
            error: None,
        }
    } else {
        ClipSidecar {
            schema_version: 1,
            job_id: String::new(),
            project_name: meta.name.clone(),
            session_id,
            slot_id,
            segment_seq,
            bot_name,
            bot_uuid: String::new(),
            profile_id: Some(orphan.profile_id.clone()),
            world: None,
            dimension: String::new(),
            mc_version: orphan.mc_version.clone().unwrap_or_default(),
            flashback_version: None,
            clip_file: Some(clip_filename),
            start_utc_ms: now_ms,
            end_utc_ms: now_ms,
            duration_ticks: meta.total_ticks,
            start_reason: "unknown".to_string(),
            end_reason: "recovered".to_string(),
            file_size_bytes: Some(zip_len),
            chunks_worked: Vec::new(),
            path_samples: Vec::new(),
            error: None,
        }
    };

    let sidecar_json = serde_json::to_string_pretty(&sidecar)?;
    std::fs::write(&tmp_sidecar_path, sidecar_json)?;
    if let Err(e) = std::fs::rename(&tmp_sidecar_path, &sidecar_path) {
        let _ = std::fs::remove_file(&tmp_sidecar_path);
        return Err(e.into());
    }

    // Clean up dead temp directory and stale .inprogress marker
    let _ = std::fs::remove_dir_all(&orphan.temp_dir);
    if let Some(ip_path) = &orphan.in_progress_path {
        let _ = std::fs::remove_file(ip_path);
    }

    Ok(ReplayClip {
        clip_id: stem,
        zip_path,
        sidecar_path,
        sidecar,
        file_size_bytes: zip_len,
        zip_exists: true,
        is_recovered: true,
    })
}

// ---------------------------------------------------------------------------
// Pure-Rust Streaming Flashback Splicer
// ---------------------------------------------------------------------------

pub fn clip_preview_path(zip_path: &Path) -> PathBuf {
    zip_path.with_extension("preview.png")
}

pub fn extract_clip_icon(zip_path: &Path) -> Option<Vec<u8>> {
    let preview = clip_preview_path(zip_path);
    if preview.is_file()
        && let Ok(bytes) = std::fs::read(&preview)
        && !bytes.is_empty()
    {
        return Some(bytes);
    }
    let file = File::open(zip_path).ok()?;
    let mut archive = ZipArchive::new(BufReader::new(file)).ok()?;
    let mut entry = archive.by_name("icon.png").ok()?;
    let mut buf = Vec::new();
    entry.read_to_end(&mut buf).ok()?;
    if buf.is_empty() { None } else { Some(buf) }
}
