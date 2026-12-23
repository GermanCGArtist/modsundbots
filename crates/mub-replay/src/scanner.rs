use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use mub_base::error::Result;
use mub_base::fs_util::dir_size_bytes;
use mub_base::paths::AppPaths;
use mub_base::profile::Profile;

use super::{
    CLIP_SIDECAR_SUFFIX, ClipSidecar, FlashbackMeta, GAP_THRESHOLD_MS, INPROGRESS_SIDECAR_SUFFIX,
    InProgressSidecar, OrphanedTempRecording, ReplayClip, ReplaySession, ReplaySessionStatus,
    ReplayWorkspaceScan, SplicedReplayRecord, TimelineGap, is_pid_alive, load_replay_index,
};
#[derive(Debug, Clone)]
struct ScannedInProgress {
    path: PathBuf,
    sidecar: InProgressSidecar,
    alive: bool,
}

pub fn scan_replay_workspace(
    paths: &AppPaths,
    profiles: &[Profile],
) -> Result<ReplayWorkspaceScan> {
    let index = load_replay_index(paths).unwrap_or_default();
    let mut seen_files: HashSet<PathBuf> = HashSet::new();
    let mut raw_clips: Vec<ReplayClip> = Vec::new();
    let mut in_progress_list: Vec<ScannedInProgress> = Vec::new();

    // 1. Scan root/replays/raw (depth <= 2)
    let raw_root = paths.replays_raw_dir();
    if raw_root.is_dir() {
        collect_sidecars_recursive(
            &raw_root,
            0,
            2,
            &mut seen_files,
            &mut raw_clips,
            &mut in_progress_list,
        );
    }

    // 2. Scan each profile's instances/<id>/flashback/replays (including manhattan/<session>/)
    let mut profile_ids: HashSet<String> = profiles.iter().map(|p| p.id.clone()).collect();
    if let Ok(entries) = std::fs::read_dir(paths.instances_dir()) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && let Some(name) = entry.file_name().to_str()
            {
                profile_ids.insert(name.to_string());
            }
        }
    }

    for pid in &profile_ids {
        let fb_replays = paths.instance_dir(pid).join("flashback").join("replays");
        if fb_replays.is_dir() {
            collect_sidecars_recursive(
                &fb_replays,
                0,
                3,
                &mut seen_files,
                &mut raw_clips,
                &mut in_progress_list,
            );
        }
    }

    // 3. Scan instances/<id>/flashback/temp/recording/*/ for orphaned temp folders
    let profile_names: HashMap<&str, &str> = profiles
        .iter()
        .map(|p| (p.id.as_str(), p.name.as_str()))
        .collect();
    let mut orphaned_temps = Vec::new();

    for pid in &profile_ids {
        let temp_rec_dir = paths
            .instance_dir(pid)
            .join("flashback")
            .join("temp")
            .join("recording");
        if !temp_rec_dir.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&temp_rec_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let folder = entry.path();
            if !folder.is_dir() {
                continue;
            }
            let Some(meta) = read_temp_metadata(&folder) else {
                continue;
            };

            let matched_ip = find_matching_inprogress(&folder, pid, &in_progress_list);
            let effective_pid = meta.flashback_pid.filter(|&p| p > 0).or_else(|| {
                matched_ip
                    .as_ref()
                    .map(|ip| ip.sidecar.pid)
                    .filter(|&p| p > 0)
            });

            if let Some(p) = effective_pid
                && is_pid_alive(p)
            {
                continue;
            }

            let chunk_count = meta.chunks.0.len();
            let existing_chunk_count = meta
                .chunks
                .0
                .iter()
                .filter(|(name, _)| folder.join(name).is_file())
                .count();
            let size_bytes = dir_size_bytes(&folder);
            let mc_version = matched_ip
                .as_ref()
                .map(|ip| ip.sidecar.mc_version.clone())
                .filter(|s| !s.is_empty());

            orphaned_temps.push(OrphanedTempRecording {
                temp_dir: folder,
                profile_id: pid.clone(),
                profile_name: profile_names.get(pid.as_str()).map(|s| (*s).to_string()),
                flashback_pid: effective_pid,
                total_ticks: meta.total_ticks,
                chunk_count,
                existing_chunk_count,
                size_bytes,
                mc_version,
                in_progress_path: matched_ip.as_ref().map(|ip| ip.path.clone()),
                in_progress: matched_ip.map(|ip| ip.sidecar),
            });
        }
    }

    // 4. Group clips & in-progress sidecars into ReplaySessions by session_id
    let mut session_clips: HashMap<String, Vec<ReplayClip>> = HashMap::new();
    for clip in raw_clips {
        let sid = if clip.sidecar.session_id.trim().is_empty() {
            clip.zip_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string()
        } else {
            clip.sidecar.session_id.clone()
        };
        session_clips.entry(sid).or_default().push(clip);
    }

    let mut session_inprog: HashMap<String, Vec<ScannedInProgress>> = HashMap::new();
    for ip in in_progress_list {
        let sid = if ip.sidecar.session_id.trim().is_empty() {
            ip.path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string()
        } else {
            ip.sidecar.session_id.clone()
        };
        session_inprog.entry(sid).or_default().push(ip);
    }

    let mut all_session_ids: HashSet<String> = HashSet::new();
    all_session_ids.extend(session_clips.keys().cloned());
    all_session_ids.extend(session_inprog.keys().cloned());

    let mut sessions = Vec::with_capacity(all_session_ids.len());
    for sid in all_session_ids {
        let mut clips = session_clips.remove(&sid).unwrap_or_default();
        clips.sort_by(|a, b| {
            a.sidecar
                .segment_seq
                .cmp(&b.sidecar.segment_seq)
                .then_with(|| a.sidecar.start_utc_ms.cmp(&b.sidecar.start_utc_ms))
                .then_with(|| a.clip_id.cmp(&b.clip_id))
        });

        let inprog_entries = session_inprog.remove(&sid).unwrap_or_default();
        let has_live = inprog_entries.iter().any(|ip| ip.alive);
        let has_dead_ip = inprog_entries.iter().any(|ip| !ip.alive);
        let has_orphan = orphaned_temps.iter().any(|o| {
            o.in_progress
                .as_ref()
                .is_some_and(|ip| ip.session_id == sid)
        });

        // Compute gaps (> 3,000 ms between consecutive clips)
        let mut gaps = Vec::new();
        for pair in clips.windows(2) {
            let prev = &pair[0];
            let next = &pair[1];
            if prev.sidecar.end_utc_ms > 0 && next.sidecar.start_utc_ms > 0 {
                let delta = next.sidecar.start_utc_ms - prev.sidecar.end_utc_ms;
                if delta > GAP_THRESHOLD_MS {
                    gaps.push(TimelineGap {
                        after_clip_id: prev.clip_id.clone(),
                        before_clip_id: next.clip_id.clone(),
                        after_segment_seq: prev.sidecar.segment_seq,
                        before_segment_seq: next.sidecar.segment_seq,
                        start_utc_ms: prev.sidecar.end_utc_ms,
                        end_utc_ms: next.sidecar.start_utc_ms,
                        duration_ms: delta,
                    });
                }
            }
        }

        let mut total_duration_ms: i64 = 0;
        let mut total_ticks: u64 = 0;
        let mut total_raw_bytes: u64 = 0;
        let mut start_utc_ms: i64 = i64::MAX;
        let mut end_utc_ms: i64 = 0;
        let mut bots: Vec<String> = Vec::new();
        let mut bot_seen: HashSet<String> = HashSet::new();
        let mut raw_dirs: Vec<PathBuf> = Vec::new();
        let mut dir_seen: HashSet<PathBuf> = HashSet::new();
        let mut any_missing_zip = false;

        for c in &clips {
            if !c.zip_exists {
                any_missing_zip = true;
            }
            if c.sidecar.end_utc_ms > c.sidecar.start_utc_ms && c.sidecar.start_utc_ms > 0 {
                total_duration_ms += c.sidecar.end_utc_ms - c.sidecar.start_utc_ms;
            }
            total_ticks += c.sidecar.duration_ticks;
            total_raw_bytes += c.file_size_bytes;
            if c.sidecar.start_utc_ms > 0 {
                start_utc_ms = start_utc_ms.min(c.sidecar.start_utc_ms);
            }
            if c.sidecar.end_utc_ms > 0 {
                end_utc_ms = end_utc_ms.max(c.sidecar.end_utc_ms);
            }
            if !c.sidecar.bot_name.trim().is_empty() && bot_seen.insert(c.sidecar.bot_name.clone())
            {
                bots.push(c.sidecar.bot_name.clone());
            }
            if let Some(parent) = c.zip_path.parent() {
                let p = parent.to_path_buf();
                if dir_seen.insert(p.clone()) {
                    raw_dirs.push(p);
                }
            }
        }

        for ip in &inprog_entries {
            if ip.sidecar.start_utc_ms > 0 {
                start_utc_ms = start_utc_ms.min(ip.sidecar.start_utc_ms);
            }
            if !ip.sidecar.bot_name.trim().is_empty()
                && bot_seen.insert(ip.sidecar.bot_name.clone())
            {
                bots.push(ip.sidecar.bot_name.clone());
            }
            if let Some(parent) = ip.path.parent() {
                let p = parent.to_path_buf();
                if dir_seen.insert(p.clone()) {
                    raw_dirs.push(p);
                }
            }
        }

        if start_utc_ms == i64::MAX {
            start_utc_ms = 0;
        }

        let job_id = clips
            .first()
            .map(|c| c.sidecar.job_id.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                inprog_entries
                    .first()
                    .map(|ip| ip.sidecar.job_id.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        let project_name = clips
            .first()
            .map(|c| c.sidecar.project_name.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                inprog_entries
                    .first()
                    .map(|ip| ip.sidecar.project_name.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| sid.clone());
        let dimension = clips
            .first()
            .map(|c| c.sidecar.dimension.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                inprog_entries
                    .first()
                    .map(|ip| ip.sidecar.dimension.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        let mc_version = clips
            .first()
            .map(|c| c.sidecar.mc_version.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                inprog_entries
                    .first()
                    .map(|ip| ip.sidecar.mc_version.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();

        let spliced_records: Vec<SplicedReplayRecord> = index
            .spliced
            .iter()
            .filter(|r| r.session_id == sid && r.output_path.exists())
            .cloned()
            .collect();

        let status = if has_live {
            ReplaySessionStatus::Live
        } else if has_dead_ip || has_orphan || any_missing_zip {
            ReplaySessionStatus::Partial
        } else if !spliced_records.is_empty() {
            ReplaySessionStatus::Spliced
        } else if !gaps.is_empty() || clips.is_empty() {
            ReplaySessionStatus::Partial
        } else {
            ReplaySessionStatus::Ready
        };

        sessions.push(ReplaySession {
            session_id: sid,
            job_id,
            project_name,
            dimension,
            mc_version,
            status,
            clips,
            in_progress: inprog_entries.into_iter().map(|e| e.sidecar).collect(),
            gaps,
            total_duration_ms,
            total_ticks,
            total_raw_bytes,
            bots,
            start_utc_ms,
            end_utc_ms,
            spliced_records,
            raw_dirs,
        });
    }

    sessions.sort_by(|a, b| {
        b.start_utc_ms
            .cmp(&a.start_utc_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    Ok(ReplayWorkspaceScan {
        sessions,
        orphaned_temps,
        spliced_records: index.spliced,
    })
}

fn collect_sidecars_recursive(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    seen: &mut HashSet<PathBuf>,
    clips: &mut Vec<ReplayClip>,
    in_progress: &mut Vec<ScannedInProgress>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if depth < max_depth {
                collect_sidecars_recursive(&path, depth + 1, max_depth, seen, clips, in_progress);
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let canon = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if fname.ends_with(INPROGRESS_SIDECAR_SUFFIX) {
            if !seen.insert(canon) {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(sidecar) = serde_json::from_str::<InProgressSidecar>(&raw)
            {
                let alive = is_pid_alive(sidecar.pid);
                in_progress.push(ScannedInProgress {
                    path,
                    sidecar,
                    alive,
                });
            }
        } else if fname.ends_with(CLIP_SIDECAR_SUFFIX) {
            if !seen.insert(canon) {
                continue;
            }
            if let Ok(raw) = std::fs::read_to_string(&path)
                && let Ok(sidecar) = serde_json::from_str::<ClipSidecar>(&raw)
            {
                let stem = fname.strip_suffix(CLIP_SIDECAR_SUFFIX).unwrap_or(fname);
                let zip_path = sidecar
                    .clip_file
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|cf| path.parent().unwrap_or(dir).join(cf))
                    .unwrap_or_else(|| path.with_file_name(format!("{stem}.zip")));
                let meta = std::fs::metadata(&zip_path).ok();
                let zip_exists = meta.as_ref().is_some_and(|m| m.is_file());
                let file_size_bytes = meta
                    .map(|m| m.len())
                    .or(sidecar.file_size_bytes)
                    .unwrap_or(0);
                let is_recovered = sidecar.end_reason.eq_ignore_ascii_case("recovered");
                clips.push(ReplayClip {
                    clip_id: stem.to_string(),
                    zip_path,
                    sidecar_path: path,
                    sidecar,
                    file_size_bytes,
                    zip_exists,
                    is_recovered,
                });
            }
        }
    }
}

fn find_matching_inprogress(
    temp_folder: &Path,
    profile_id: &str,
    in_progress: &[ScannedInProgress],
) -> Option<ScannedInProgress> {
    let temp_canon =
        std::fs::canonicalize(temp_folder).unwrap_or_else(|_| temp_folder.to_path_buf());
    for ip in in_progress {
        if let Some(ref fb_dir) = ip.sidecar.flashback_temp_dir {
            let p = PathBuf::from(fb_dir);
            let p_canon = std::fs::canonicalize(&p).unwrap_or(p);
            if p_canon == temp_canon {
                return Some(ip.clone());
            }
        }
    }
    // Fallback: match by dead PID & profile_id if unambiguous
    let mut matches = in_progress
        .iter()
        .filter(|ip| !ip.alive && ip.sidecar.profile_id.as_deref() == Some(profile_id));
    let first = matches.next()?.clone();
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

pub(crate) fn read_temp_metadata(folder: &Path) -> Option<FlashbackMeta> {
    let primary = folder.join("metadata.json");
    if primary.is_file()
        && let Ok(raw) = std::fs::read_to_string(&primary)
        && let Ok(meta) = serde_json::from_str::<FlashbackMeta>(&raw)
    {
        return Some(meta);
    }
    let old = folder.join("metadata.json.old");
    if old.is_file()
        && let Ok(raw) = std::fs::read_to_string(&old)
        && let Ok(meta) = serde_json::from_str::<FlashbackMeta>(&raw)
    {
        return Some(meta);
    }
    None
}
