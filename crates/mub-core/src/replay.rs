use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};

use chrono::{DateTime, Utc};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha1::{Digest, Sha1};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{MubError, Result};
use crate::paths::AppPaths;
use crate::profile::{ExternalReplayTarget, LauncherSettings, Profile, ProfileStore};

const FLASHBACK_MAGIC: i32 = -679417724; // 0xD7814F84u32 as i32
const CACHE_BUCKET_SIZE: usize = 10_000;
const GAP_THRESHOLD_MS: i64 = 3_000;
const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
const MAX_ACTION_NAME_BYTES: usize = 1024 * 1024;

pub const MARKER_COLOR_HANDOFF: i64 = 0xC084FC;
pub const MARKER_COLOR_ROTATION: i64 = 0x38BDF8;
pub const MARKER_COLOR_KICK_RECOVERED: i64 = 0xF45B69;

const CLIP_SIDECAR_SUFFIX: &str = ".manhattan-clip.json";
const INPROGRESS_SIDECAR_SUFFIX: &str = ".inprogress.manhattan-clip.json";
const ACTION_LEVEL_CHUNK_CACHED: &str = "flashback:action/level_chunk_cached";

fn default_schema_version() -> u32 {
    1
}

fn default_slot_id() -> String {
    "main".to_string()
}

fn default_true() -> bool {
    true
}

fn de_null_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn de_null_vec<'de, D, T>(deserializer: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PathSample {
    #[serde(alias = "t_ms")]
    pub t_ms: i64,
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClipSidecar {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default, deserialize_with = "de_null_string")]
    pub job_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub project_name: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub session_id: String,
    #[serde(default = "default_slot_id", deserialize_with = "de_null_string")]
    pub slot_id: String,
    #[serde(default)]
    pub segment_seq: u32,
    #[serde(default, deserialize_with = "de_null_string")]
    pub bot_name: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub bot_uuid: String,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub world: Option<String>,
    #[serde(default, deserialize_with = "de_null_string")]
    pub dimension: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub mc_version: String,
    #[serde(default)]
    pub flashback_version: Option<String>,
    #[serde(default)]
    pub clip_file: Option<String>,
    #[serde(default)]
    pub start_utc_ms: i64,
    #[serde(default)]
    pub end_utc_ms: i64,
    #[serde(default)]
    pub duration_ticks: u64,
    #[serde(default, deserialize_with = "de_null_string")]
    pub start_reason: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub end_reason: String,
    #[serde(default)]
    pub file_size_bytes: Option<u64>,
    #[serde(default, deserialize_with = "de_null_vec")]
    pub chunks_worked: Vec<[i32; 2]>,
    #[serde(default, deserialize_with = "de_null_vec")]
    pub path_samples: Vec<PathSample>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InProgressSidecar {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default, deserialize_with = "de_null_string")]
    pub job_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub project_name: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub session_id: String,
    #[serde(default = "default_slot_id", deserialize_with = "de_null_string")]
    pub slot_id: String,
    #[serde(default)]
    pub segment_seq: u32,
    #[serde(default, deserialize_with = "de_null_string")]
    pub bot_name: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub bot_uuid: String,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub world: Option<String>,
    #[serde(default, deserialize_with = "de_null_string")]
    pub dimension: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub mc_version: String,
    #[serde(default)]
    pub start_utc_ms: i64,
    #[serde(default, deserialize_with = "de_null_string")]
    pub start_reason: String,
    #[serde(default)]
    pub pid: u64,
    #[serde(default)]
    pub flashback_temp_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayClip {
    pub clip_id: String,
    pub zip_path: PathBuf,
    pub sidecar_path: PathBuf,
    pub sidecar: ClipSidecar,
    pub file_size_bytes: u64,
    pub zip_exists: bool,
    pub is_recovered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimelineGap {
    pub after_clip_id: String,
    pub before_clip_id: String,
    pub after_segment_seq: u32,
    pub before_segment_seq: u32,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplaySessionStatus {
    Live,
    Ready,
    Partial,
    Spliced,
}

impl std::fmt::Display for ReplaySessionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplaySessionStatus::Live => write!(f, "live"),
            ReplaySessionStatus::Ready => write!(f, "ready"),
            ReplaySessionStatus::Partial => write!(f, "partial"),
            ReplaySessionStatus::Spliced => write!(f, "spliced"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplaySession {
    pub session_id: String,
    pub job_id: String,
    pub project_name: String,
    pub dimension: String,
    pub mc_version: String,
    pub status: ReplaySessionStatus,
    pub clips: Vec<ReplayClip>,
    pub in_progress: Vec<InProgressSidecar>,
    pub gaps: Vec<TimelineGap>,
    pub total_duration_ms: i64,
    pub total_ticks: u64,
    pub total_raw_bytes: u64,
    pub bots: Vec<String>,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub spliced_records: Vec<SplicedReplayRecord>,
    pub raw_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanedTempRecording {
    pub temp_dir: PathBuf,
    pub profile_id: String,
    pub profile_name: Option<String>,
    pub flashback_pid: Option<u64>,
    pub total_ticks: u64,
    pub chunk_count: usize,
    pub existing_chunk_count: usize,
    pub size_bytes: u64,
    pub mc_version: Option<String>,
    pub in_progress_path: Option<PathBuf>,
    pub in_progress: Option<InProgressSidecar>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplicedReplayRecord {
    pub id: String,
    pub session_id: String,
    pub name: String,
    pub output_path: PathBuf,
    pub created_at: DateTime<Utc>,
    pub clip_count: usize,
    pub total_ticks: u64,
    pub output_bytes: u64,
    pub unique_chunk_packets: u64,
    pub total_chunk_packets: u64,
    pub bots: Vec<String>,
    #[serde(default)]
    pub exported_targets: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplayIndex {
    #[serde(default)]
    pub spliced: Vec<SplicedReplayRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpliceOptions {
    pub output_name: String,
    #[serde(default = "default_true")]
    pub deduplicate_chunks: bool,
    #[serde(default = "default_true")]
    pub insert_handoff_markers: bool,
    #[serde(default)]
    pub drop_clip_ids: Vec<String>,
    /// Worker threads for the splice; 0 = one per logical CPU core (capped at 32).
    #[serde(default)]
    pub threads: usize,
}

impl Default for SpliceOptions {
    fn default() -> Self {
        Self {
            output_name: "Spliced Replay".to_string(),
            deduplicate_chunks: true,
            insert_handoff_markers: true,
            drop_clip_ids: Vec::new(),
            threads: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpliceProgress {
    pub phase: String,
    pub current_clip: usize,
    pub total_clips: usize,
    pub message: String,
    /// Overall completion, 0.0..=1.0, across both passes.
    #[serde(default)]
    pub fraction: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpliceResult {
    pub output_path: PathBuf,
    pub output_name: String,
    pub clip_count: usize,
    pub chunk_count: usize,
    pub total_ticks: u64,
    pub output_bytes: u64,
    pub total_chunk_packets: u64,
    pub unique_chunk_packets: u64,
    pub raw_chunk_bytes: u64,
    pub deduped_chunk_bytes: u64,
    pub markers_written: usize,
    pub data_version: i64,
    #[serde(default)]
    pub threads_used: usize,
    #[serde(default)]
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReplayWorkspaceScan {
    pub sessions: Vec<ReplaySession>,
    pub orphaned_temps: Vec<OrphanedTempRecording>,
    pub spliced_records: Vec<SplicedReplayRecord>,
}

// ---------------------------------------------------------------------------
// Internal Flashback metadata.json representation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChunkMetaEntry {
    #[serde(default)]
    duration: u64,
    #[serde(default, rename = "forcePlaySnapshot")]
    force_play_snapshot: bool,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
struct OrderedChunkMap(Vec<(String, ChunkMetaEntry)>);

impl Serialize for OrderedChunkMap {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OrderedChunkMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct OrderedVisitor;
        impl<'de> Visitor<'de> for OrderedVisitor {
            type Value = OrderedChunkMap;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of chunk filenames to metadata")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<OrderedChunkMap, A::Error> {
                let mut entries = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, ChunkMetaEntry>()? {
                    entries.push((k, v));
                }
                Ok(OrderedChunkMap(entries))
            }
        }
        deserializer.deserialize_map(OrderedVisitor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReplayMarkerEntry {
    #[serde(default)]
    colour: i64,
    #[serde(default)]
    description: String,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

fn is_json_null_or_empty_obj(v: &serde_json::Value) -> bool {
    v.is_null() || v.as_object().is_some_and(|m| m.is_empty())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FlashbackMeta {
    #[serde(default)]
    uuid: String,
    #[serde(default)]
    name: String,
    #[serde(default, alias = "totalTicks")]
    total_ticks: u64,
    #[serde(default, alias = "dataVersion")]
    data_version: i64,
    #[serde(default, alias = "flashbackPid", skip_serializing_if = "Option::is_none")]
    flashback_pid: Option<u64>,
    #[serde(default)]
    chunks: OrderedChunkMap,
    #[serde(
        default,
        rename = "markers",
        alias = "replayMarkers",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    replay_markers: BTreeMap<String, ReplayMarkerEntry>,
    #[serde(
        default,
        rename = "modVersions",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    mod_versions: BTreeMap<String, String>,
    #[serde(
        default,
        rename = "customNamespacesForRegistries",
        skip_serializing_if = "is_json_null_or_empty_obj"
    )]
    custom_namespaces_for_registries: serde_json::Value,
    #[serde(
        default,
        rename = "distantHorizonPaths",
        skip_serializing_if = "is_json_null_or_empty_obj"
    )]
    distant_horizon_paths: serde_json::Value,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

// ---------------------------------------------------------------------------
// OS process check
// ---------------------------------------------------------------------------

pub fn is_pid_alive(pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(pid32) = u32::try_from(pid) else {
        return false;
    };
    #[cfg(windows)]
    {
        crate::window::process_alive(pid32)
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid32}")).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(pid_i32) = i32::try_from(pid32) else {
            return false;
        };
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        // SAFETY: signal 0 performs existence/permission check without sending a signal.
        let rc = unsafe { kill(pid_i32, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(1) // EPERM
    }
}

// ---------------------------------------------------------------------------
// Index load / save
// ---------------------------------------------------------------------------

pub fn load_replay_index(paths: &AppPaths) -> Result<ReplayIndex> {
    let file = paths.replays_index_file();
    if !file.exists() {
        return Ok(ReplayIndex::default());
    }
    let raw = std::fs::read_to_string(&file)?;
    Ok(serde_json::from_str(&raw)?)
}

pub fn save_replay_index(paths: &AppPaths, index: &ReplayIndex) -> Result<()> {
    let file = paths.replays_index_file();
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    let json = serde_json::to_string_pretty(index)?;
    std::fs::write(&tmp, json)?;
    if let Err(e) = std::fs::rename(&tmp, &file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

pub fn record_spliced_replay(
    paths: &AppPaths,
    session_id: &str,
    bots: Vec<String>,
    result: &SpliceResult,
) -> Result<SplicedReplayRecord> {
    let mut index = load_replay_index(paths)?;
    let record = SplicedReplayRecord {
        id: Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        name: result.output_name.clone(),
        output_path: result.output_path.clone(),
        created_at: Utc::now(),
        clip_count: result.clip_count,
        total_ticks: result.total_ticks,
        output_bytes: result.output_bytes,
        unique_chunk_packets: result.unique_chunk_packets,
        total_chunk_packets: result.total_chunk_packets,
        bots,
        exported_targets: Vec::new(),
    };
    index.spliced.retain(|r| r.output_path != record.output_path);
    index.spliced.push(record.clone());
    save_replay_index(paths, &index)?;
    Ok(record)
}

// ---------------------------------------------------------------------------
// Workspace scanner
// ---------------------------------------------------------------------------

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
            let effective_pid = meta
                .flashback_pid
                .filter(|&p| p > 0)
                .or_else(|| matched_ip.as_ref().map(|ip| ip.sidecar.pid).filter(|&p| p > 0));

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
    let temp_canon = std::fs::canonicalize(temp_folder).unwrap_or_else(|_| temp_folder.to_path_buf());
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
    let mut matches = in_progress.iter().filter(|ip| {
        !ip.alive && ip.sidecar.profile_id.as_deref() == Some(profile_id)
    });
    let first = matches.next()?.clone();
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}

fn read_temp_metadata(folder: &Path) -> Option<FlashbackMeta> {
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

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() {
                total += dir_size_bytes(&path);
            } else if ft.is_file()
                && let Ok(m) = entry.metadata()
            {
                total += m.len();
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// Crash recovery
// ---------------------------------------------------------------------------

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

pub fn splice_session<F>(
    paths: &AppPaths,
    session: &ReplaySession,
    output_zip: Option<&Path>,
    options: &SpliceOptions,
    progress_cb: F,
    cancel_flag: Option<&AtomicBool>,
) -> Result<(SpliceResult, SplicedReplayRecord)>
where
    F: FnMut(SpliceProgress),
{
    if session.status == ReplaySessionStatus::Live {
        return Err(MubError::Replay(format!(
            "Session '{}' is currently live; stop recording before splicing",
            session.session_id
        )));
    }

    let drop_set: HashSet<&str> = options.drop_clip_ids.iter().map(|s| s.as_str()).collect();
    let inputs: Vec<(PathBuf, Option<ClipSidecar>)> = session
        .clips
        .iter()
        .filter(|c| !drop_set.contains(c.clip_id.as_str()))
        .map(|c| (c.zip_path.clone(), Some(c.sidecar.clone())))
        .collect();

    if inputs.is_empty() {
        return Err(MubError::Replay(format!(
            "No clips remaining to splice in session '{}'",
            session.session_id
        )));
    }

    let out_path = match output_zip {
        Some(p) => p.to_path_buf(),
        None => {
            let safe_name = sanitize_name(&options.output_name);
            let safe_sid = sanitize_name(&session.session_id);
            let fname = if safe_name.is_empty() {
                format!("{safe_sid}.zip")
            } else {
                format!("{safe_name}_{safe_sid}.zip")
            };
            paths.replays_spliced_dir().join(fname)
        }
    };

    let res = splice_replays(&inputs, &out_path, options, progress_cb, cancel_flag)?;
    let record = record_spliced_replay(paths, &session.session_id, session.bots.clone(), &res)?;
    Ok((res, record))
}

pub fn splice_replays<F>(
    clip_paths_and_meta: &[(PathBuf, Option<ClipSidecar>)],
    output_zip: &Path,
    options: &SpliceOptions,
    mut progress_cb: F,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SpliceResult>
where
    F: FnMut(SpliceProgress),
{
    if clip_paths_and_meta.is_empty() {
        return Err(MubError::Replay(
            "Cannot splice zero replay clips".to_string(),
        ));
    }

    let total_clips = clip_paths_and_meta.len();
    if let Some(parent) = output_zip.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_path = output_zip.with_extension(format!("zip.{}.tmp", std::process::id()));
    let result = splice_replays_inner(
        clip_paths_and_meta,
        output_zip,
        &tmp_path,
        options,
        total_clips,
        &mut progress_cb,
        cancel_flag,
    );

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

fn check_cancelled(cancel_flag: Option<&AtomicBool>) -> Result<()> {
    if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return Err(MubError::Replay("Splice cancelled".to_string()));
    }
    Ok(())
}

/// Number of worker threads a splice uses when `SpliceOptions::threads` is 0:
/// every logical core the OS reports, capped at 32.
pub fn default_splice_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 32)
}

fn resolve_splice_threads(requested: usize) -> usize {
    if requested == 0 {
        default_splice_threads()
    } else {
        requested.clamp(1, 64)
    }
}

// ---------------------------------------------------------------------------
// Parallel splice engine
//
// The splice runs as a pipeline inside one `std::thread::scope`:
//   * a pool of N workers pulls jobs from a shared work queue: reading and
//     inflating input entries, SHA-1 hashing chunk-cache packets, rewriting
//     .flashback streams and deflating output entries;
//   * the calling thread coordinates: it hands out jobs through a bounded
//     window (so a project with thousands of clips never holds more than a few
//     units in memory), assigns deduplicated cache indices in deterministic
//     clip order and reports progress;
//   * one writer thread owns the output ZipWriter and raw-copies every
//     pre-compressed entry into it, so compression never serialises on I/O.
// ---------------------------------------------------------------------------

type SpliceJob<'a> = Box<dyn FnOnce() + Send + 'a>;

fn spawn_splice_pool<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    threads: usize,
) -> mpsc::Sender<SpliceJob<'scope>> {
    let (tx, rx) = mpsc::channel::<SpliceJob<'scope>>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..threads {
        let rx = Arc::clone(&rx);
        scope.spawn(move || {
            loop {
                let job = match rx.lock() {
                    Ok(guard) => guard.recv(),
                    Err(_) => break,
                };
                match job {
                    Ok(job) => job(),
                    Err(_) => break,
                }
            }
            // Release cached clip archives (and their file handles) right away.
            SPLICE_ARCHIVES.with(|c| c.borrow_mut().clear());
        });
    }
    tx
}

fn run_guarded<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        Err(MubError::Replay("A splice worker thread panicked".to_string()))
    })
}

/// State shared by the coordinator, the pool workers and the writer thread.
struct SpliceShared {
    /// Set on the first failure so queued jobs skip their work.
    stop: AtomicBool,
    /// First error raised off the coordinator thread (writer or bucket compression).
    first_err: Mutex<Option<MubError>>,
    /// Bounds how many raw 10,000-packet buckets may wait for compression.
    compress_slots: SpliceSemaphore,
    /// Bucket compression jobs not finished yet.
    pending_compress: std::sync::atomic::AtomicUsize,
}

impl SpliceShared {
    fn fail(&self, e: MubError) {
        if let Ok(mut slot) = self.first_err.lock()
            && slot.is_none()
        {
            *slot = Some(e);
        }
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Counting semaphore that bounds how many raw output buckets wait for compression.
struct SpliceSemaphore {
    permits: Mutex<usize>,
    cv: Condvar,
}

impl SpliceSemaphore {
    fn new(permits: usize) -> Self {
        Self {
            permits: Mutex::new(permits.max(1)),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self) {
        let mut p = self.permits.lock().unwrap_or_else(|e| e.into_inner());
        while *p == 0 {
            p = self.cv.wait(p).unwrap_or_else(|e| e.into_inner());
        }
        *p -= 1;
    }

    fn release(&self) {
        let mut p = self.permits.lock().unwrap_or_else(|e| e.into_inner());
        *p += 1;
        self.cv.notify_one();
    }
}

/// Runs `n` jobs on the pool with at most `window` in flight. With `ordered`, results
/// are handed to `consume` strictly in index order; otherwise as soon as they finish.
#[allow(clippy::too_many_arguments)]
fn run_windowed<'scope, T, M, C>(
    pool: &mpsc::Sender<SpliceJob<'scope>>,
    n: usize,
    window: usize,
    ordered: bool,
    stop: &'scope AtomicBool,
    cancel_flag: Option<&AtomicBool>,
    mut make_job: M,
    mut consume: C,
) -> Result<()>
where
    T: Send + 'scope,
    M: FnMut(usize) -> Box<dyn FnOnce() -> Result<T> + Send + 'scope>,
    C: FnMut(usize, T) -> Result<()>,
{
    if n == 0 {
        return Ok(());
    }
    let window = window.max(1);
    let (rtx, rrx) = mpsc::channel::<(usize, Result<T>)>();
    let mut submit = |idx: usize| -> Result<()> {
        let job = make_job(idx);
        let rtx = rtx.clone();
        pool.send(Box::new(move || {
            let res = if stop.load(Ordering::Relaxed) {
                Err(MubError::Replay("Splice aborted".to_string()))
            } else {
                run_guarded(job)
            };
            let _ = rtx.send((idx, res));
        }))
        .map_err(|_| MubError::Replay("Splice worker pool stopped unexpectedly".to_string()))
    };

    let mut next_submit = 0usize;
    while next_submit < n && next_submit < window {
        submit(next_submit)?;
        next_submit += 1;
    }

    let mut finished = 0usize;
    let mut next_ordered = 0usize;
    let mut pending: BTreeMap<usize, Result<T>> = BTreeMap::new();
    while finished < n {
        check_cancelled(cancel_flag)?;
        let (idx, res) = match rrx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(MubError::Replay("Splice workers disconnected".to_string()));
            }
        };
        if ordered {
            pending.insert(idx, res);
            while let Some(res) = pending.remove(&next_ordered) {
                consume(next_ordered, res?)?;
                next_ordered += 1;
                finished += 1;
                if next_submit < n {
                    submit(next_submit)?;
                    next_submit += 1;
                }
            }
        } else {
            consume(idx, res?)?;
            finished += 1;
            if next_submit < n {
                submit(next_submit)?;
                next_submit += 1;
            }
        }
    }
    Ok(())
}

thread_local! {
    static SPLICE_ARCHIVES: std::cell::RefCell<HashMap<PathBuf, ZipArchive<BufReader<File>>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Gives a worker thread its own reader for a clip zip, reused across that clip's jobs.
fn with_clip_archive<T>(
    path: &Path,
    f: impl FnOnce(&mut ZipArchive<BufReader<File>>) -> Result<T>,
) -> Result<T> {
    SPLICE_ARCHIVES.with(|cell| {
        let mut map = cell.borrow_mut();
        if !map.contains_key(path) {
            if map.len() >= 4 {
                map.clear();
            }
            let file = File::open(path).map_err(|e| {
                MubError::Replay(format!("Failed to open clip '{}': {e}", path.display()))
            })?;
            map.insert(path.to_path_buf(), ZipArchive::new(BufReader::new(file))?);
        }
        let archive = map
            .get_mut(path)
            .ok_or_else(|| MubError::Replay("Clip archive cache miss".to_string()))?;
        f(archive)
    })
}

/// Deflates one entry into a single-entry in-memory zip that the writer raw-copies.
fn compress_zip_entry(name: &str, data: &[u8], opts: SimpleFileOptions) -> Result<Vec<u8>> {
    let opts = if data.len() as u64 >= u32::MAX as u64 {
        opts.large_file(true)
    } else {
        opts
    };
    let mut w = ZipWriter::new(Cursor::new(Vec::with_capacity(data.len() / 3 + 256)));
    w.start_file(name, opts)?;
    w.write_all(data)?;
    Ok(w.finish()?.into_inner())
}

struct ClipScan {
    meta: FlashbackMeta,
    /// (is_legacy, cache_file_idx, entry_name), sorted in read order.
    cache_entries: Vec<(bool, u32, String)>,
    icon: Option<Vec<u8>>,
}

fn scan_clip_for_splice(zip_path: &Path, want_icon: bool) -> Result<ClipScan> {
    let file = File::open(zip_path).map_err(|e| {
        MubError::Replay(format!("Failed to open clip '{}': {e}", zip_path.display()))
    })?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;
    let mut meta: FlashbackMeta = {
        let meta_entry = archive.by_name("metadata.json").map_err(|e| {
            MubError::Replay(format!(
                "Clip '{}' missing metadata.json: {e}",
                zip_path.display()
            ))
        })?;
        serde_json::from_reader(BufReader::new(meta_entry))?
    };
    sort_chunk_entries(&mut meta.chunks.0);

    let mut cache_entries: Vec<(bool, u32, String)> = Vec::new();
    for i in 0..archive.len() {
        let name = archive.name_for_index(i).unwrap_or("").to_string();
        if name == "level_chunk_cache" {
            cache_entries.push((true, 0, name));
        } else if let Some(rest) = name.strip_prefix("level_chunk_caches/")
            && !rest.is_empty()
            && let Ok(idx) = rest.parse::<u32>()
        {
            cache_entries.push((false, idx, name));
        }
    }
    cache_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut icon = None;
    if want_icon && let Ok(mut icon_entry) = archive.by_name("icon.png") {
        let mut buf = Vec::new();
        if icon_entry.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
            icon = Some(buf);
        }
    }

    Ok(ClipScan {
        meta,
        cache_entries,
        icon,
    })
}

/// One decoded `level_chunk_caches/N` entry: its raw bytes plus the packet table.
struct DecodedCacheUnit {
    data: Vec<u8>,
    /// (old cache index, start of the length prefix, prefix + payload length, SHA-1)
    packets: Vec<(u32, usize, usize, [u8; 20])>,
}

fn decode_cache_unit(
    zip_path: &Path,
    is_legacy: bool,
    cache_file_idx: u32,
    entry_name: &str,
    hash: bool,
) -> Result<DecodedCacheUnit> {
    let data = with_clip_archive(zip_path, |archive| {
        let mut entry = archive.by_name(entry_name)?;
        let mut data = Vec::with_capacity(entry.size().min(MAX_PACKET_BYTES as u64 * 4) as usize);
        entry.read_to_end(&mut data)?;
        Ok(data)
    })?;

    let mut packets = Vec::new();
    let mut pos = 0usize;
    let mut local_idx: u32 = 0;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return Err(MubError::Replay(format!(
                "Corrupt chunk cache entry '{entry_name}' in '{}': unexpected EOF inside length prefix",
                zip_path.display()
            )));
        }
        let pkt_len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        if pkt_len > MAX_PACKET_BYTES {
            return Err(MubError::Replay(format!(
                "Corrupt chunk cache entry '{entry_name}' in '{}': packet length {pkt_len} exceeds limit",
                zip_path.display()
            )));
        }
        let end = pos + 4 + pkt_len;
        if end > data.len() {
            return Err(MubError::Replay(format!(
                "Corrupt chunk cache entry '{entry_name}' in '{}': truncated packet",
                zip_path.display()
            )));
        }
        let old_idx = if is_legacy {
            local_idx
        } else {
            cache_file_idx
                .checked_mul(CACHE_BUCKET_SIZE as u32)
                .and_then(|base| base.checked_add(local_idx))
                .ok_or_else(|| MubError::Replay("Chunk cache index overflow".into()))?
        };
        local_idx = local_idx
            .checked_add(1)
            .ok_or_else(|| MubError::Replay("Local chunk cache index overflow".into()))?;
        let digest: [u8; 20] = if hash {
            Sha1::digest(&data[pos + 4..end]).into()
        } else {
            [0u8; 20]
        };
        packets.push((old_idx, pos, end - pos, digest));
        pos = end;
    }
    Ok(DecodedCacheUnit { data, packets })
}

fn splice_replays_inner<F>(
    clip_paths_and_meta: &[(PathBuf, Option<ClipSidecar>)],
    output_zip: &Path,
    tmp_path: &Path,
    options: &SpliceOptions,
    total_clips: usize,
    progress_cb: &mut F,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SpliceResult>
where
    F: FnMut(SpliceProgress),
{
    let threads = resolve_splice_threads(options.threads);
    let shared = SpliceShared {
        stop: AtomicBool::new(false),
        first_err: Mutex::new(None),
        compress_slots: SpliceSemaphore::new(threads),
        pending_compress: std::sync::atomic::AtomicUsize::new(0),
    };
    let res = std::thread::scope(|scope| {
        let r = splice_parallel(
            scope,
            &shared,
            threads,
            clip_paths_and_meta,
            output_zip,
            tmp_path,
            options,
            total_clips,
            progress_cb,
            cancel_flag,
        );
        if r.is_err() {
            shared.stop.store(true, Ordering::Relaxed);
        }
        r
    });
    match res {
        Ok(v) => Ok(v),
        Err(e) => {
            // A cancel always reports as a cancel; otherwise prefer the root cause
            // raised on a worker/writer over the coordinator's follow-on error.
            if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                return Err(MubError::Replay("Splice cancelled".to_string()));
            }
            let root = shared.first_err.lock().ok().and_then(|mut s| s.take());
            Err(root.unwrap_or(e))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn splice_parallel<'scope, F>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    shared: &'scope SpliceShared,
    threads: usize,
    clip_paths_and_meta: &'scope [(PathBuf, Option<ClipSidecar>)],
    output_zip: &Path,
    tmp_path: &Path,
    options: &SpliceOptions,
    total_clips: usize,
    progress_cb: &mut F,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SpliceResult>
where
    F: FnMut(SpliceProgress),
{
    let started = std::time::Instant::now();
    let stop = &shared.stop;
    let pool = spawn_splice_pool(scope, threads);
    let window = threads * 2;
    let thread_note = if threads == 1 {
        "1 thread".to_string()
    } else {
        format!("{threads} threads")
    };

    // Step 1: read metadata.json + the cache entry list of every clip in parallel,
    // and verify that all clips share one data_version.
    progress_cb(SpliceProgress {
        phase: "scan".to_string(),
        current_clip: 0,
        total_clips,
        message: format!("Reading clip metadata ({thread_note})"),
        fraction: 0.0,
    });
    let mut scans: Vec<ClipScan> = Vec::with_capacity(total_clips);
    let mut expected_data_version: Option<i64> = None;
    run_windowed(
        &pool,
        total_clips,
        window,
        true,
        stop,
        cancel_flag,
        |idx| {
            let path = &clip_paths_and_meta[idx].0;
            Box::new(move || scan_clip_for_splice(path, true))
        },
        |idx, mut scan: ClipScan| {
            let meta = &scan.meta;
            match expected_data_version {
                None => expected_data_version = Some(meta.data_version),
                Some(v) if v != meta.data_version => {
                    return Err(MubError::Replay(format!(
                        "Incompatible data_version in clip #{} ('{}'): expected {}, got {}",
                        idx + 1,
                        clip_paths_and_meta[idx].0.display(),
                        v,
                        meta.data_version
                    )));
                }
                _ => {}
            }
            if scans.iter().any(|s| s.icon.is_some()) {
                scan.icon = None;
            }
            scans.push(scan);
            Ok(())
        },
    )?;

    let data_version = expected_data_version.unwrap_or(0);
    let deflate_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1));

    // Writer thread: owns the output zip and raw-copies pre-compressed entries into it.
    let out_file = BufWriter::with_capacity(4 * 1024 * 1024, File::create(tmp_path)?);
    let (wtx, wrx) = mpsc::sync_channel::<Vec<u8>>(threads.max(2));
    let writer = scope.spawn(move || -> Result<ZipWriter<BufWriter<File>>> {
        let mut out_zip = ZipWriter::new(out_file);
        let mut err: Option<MubError> = None;
        for packed in wrx {
            if err.is_some() {
                continue; // keep draining so producers never block
            }
            let r = (|| -> Result<()> {
                let mut ar = ZipArchive::new(Cursor::new(packed))?;
                let f = ar.by_index_raw(0)?;
                out_zip.raw_copy_file(f)?;
                Ok(())
            })();
            if let Err(e) = r {
                shared.stop.store(true, Ordering::Relaxed);
                err = Some(e);
            }
        }
        match err {
            Some(e) => {
                let msg = e.to_string();
                shared.fail(e);
                Err(MubError::Replay(msg))
            }
            None => Ok(out_zip),
        }
    });

    // Step 2 (Pass 1): decode + hash every chunk cache entry on the pool; assign
    // deduplicated indices in clip order on this thread; compress buckets of
    // 10,000 unique packets on the pool.
    let cache_units: Vec<(usize, bool, u32, String)> = scans
        .iter_mut()
        .enumerate()
        .flat_map(|(clip_idx, s)| {
            std::mem::take(&mut s.cache_entries)
                .into_iter()
                .map(move |(legacy, idx, name)| (clip_idx, legacy, idx, name))
        })
        .collect();
    let total_cache_units = cache_units.len();
    let total_chunks: usize = scans.iter().map(|s| s.meta.chunks.0.len()).sum();
    // Progress weights: pass 1 = 0..0.5, pass 2 = 0.5..0.97, finalize = rest.
    let pass1_share = if total_chunks == 0 { 0.95 } else { 0.5 };

    let mut seen_hashes: HashMap<[u8; 20], u32> = HashMap::new();
    let mut clip_remaps: Vec<HashMap<u32, u32>> = (0..total_clips).map(|_| HashMap::new()).collect();
    let mut next_new_idx: u32 = 0;
    let mut total_chunk_packets: u64 = 0;
    let mut unique_chunk_packets: u64 = 0;
    let mut raw_chunk_bytes: u64 = 0;
    let mut deduped_chunk_bytes: u64 = 0;
    let mut current_cache_buf: Vec<u8> = Vec::with_capacity(1024 * 1024);
    let mut current_cache_packets: usize = 0;
    let mut out_cache_file_idx: usize = 0;
    let dedup = options.deduplicate_chunks;

    let submit_bucket = |bucket_idx: usize, buf: Vec<u8>| -> Result<()> {
        shared.compress_slots.acquire();
        let wtx = wtx.clone();
        shared.pending_compress.fetch_add(1, Ordering::SeqCst);
        let job: SpliceJob<'scope> = Box::new(move || {
            let r = if stop.load(Ordering::Relaxed) {
                Ok(())
            } else {
                run_guarded(|| {
                    let packed = compress_zip_entry(
                        &format!("level_chunk_caches/{bucket_idx}"),
                        &buf,
                        deflate_opts,
                    )?;
                    drop(buf);
                    wtx.send(packed)
                        .map_err(|_| MubError::Replay("Splice writer stopped".to_string()))
                })
            };
            if let Err(e) = r {
                shared.fail(e);
            }
            shared.pending_compress.fetch_sub(1, Ordering::SeqCst);
            shared.compress_slots.release();
        });
        pool.send(job)
            .map_err(|_| MubError::Replay("Splice worker pool stopped unexpectedly".to_string()))
    };

    let mut last_progress_clip = usize::MAX;
    run_windowed(
        &pool,
        total_cache_units,
        window,
        true,
        stop,
        cancel_flag,
        |unit_idx| {
            let (clip_idx, legacy, cache_idx, ref name) = cache_units[unit_idx];
            let path = clip_paths_and_meta[clip_idx].0.as_path();
            let name = name.clone();
            Box::new(move || decode_cache_unit(path, legacy, cache_idx, &name, dedup))
        },
        |unit_idx, unit: DecodedCacheUnit| {
            let clip_idx = cache_units[unit_idx].0;
            if clip_idx != last_progress_clip || unit_idx + 1 == total_cache_units {
                last_progress_clip = clip_idx;
                progress_cb(SpliceProgress {
                    phase: "dedup_chunks".to_string(),
                    current_clip: clip_idx + 1,
                    total_clips,
                    message: format!(
                        "Pass 1/2: Deduplicating chunk caches for clip {}/{} ({thread_note})",
                        clip_idx + 1,
                        total_clips
                    ),
                    fraction: pass1_share * (unit_idx as f32 / total_cache_units.max(1) as f32),
                });
            }
            let remap = &mut clip_remaps[clip_idx];
            for &(old_idx, start, len, digest) in &unit.packets {
                total_chunk_packets += 1;
                raw_chunk_bytes += len as u64;
                let existing = if dedup { seen_hashes.get(&digest).copied() } else { None };
                let assigned = match existing {
                    Some(idx) => idx,
                    None => {
                        let new_idx = next_new_idx;
                        next_new_idx = next_new_idx.checked_add(1).ok_or_else(|| {
                            MubError::Replay("Output chunk cache index overflow".into())
                        })?;
                        if dedup {
                            seen_hashes.insert(digest, new_idx);
                        }
                        unique_chunk_packets += 1;
                        deduped_chunk_bytes += len as u64;
                        current_cache_buf.extend_from_slice(&unit.data[start..start + len]);
                        current_cache_packets += 1;
                        if current_cache_packets >= CACHE_BUCKET_SIZE {
                            let full = std::mem::replace(
                                &mut current_cache_buf,
                                Vec::with_capacity(1024 * 1024),
                            );
                            submit_bucket(out_cache_file_idx, full)?;
                            out_cache_file_idx += 1;
                            current_cache_packets = 0;
                        }
                        new_idx
                    }
                };
                remap.insert(old_idx, assigned);
            }
            Ok(())
        },
    )?;
    if !current_cache_buf.is_empty() {
        let rest = std::mem::take(&mut current_cache_buf);
        submit_bucket(out_cache_file_idx, rest)?;
    }
    drop(seen_hashes);

    // Step 3 (Pass 2): rewrite + compress every .flashback chunk on the pool. Output
    // names are fixed up front (c0, c1, ... in clip order), so jobs finish in any order.
    let mut chunk_units: Vec<(usize, String, String)> = Vec::with_capacity(total_chunks);
    let mut out_chunks: Vec<(String, ChunkMetaEntry)> = Vec::with_capacity(total_chunks);
    for (clip_idx, scan) in scans.iter().enumerate() {
        for (in_chunk_idx, (in_chunk_name, chunk_meta)) in scan.meta.chunks.0.iter().enumerate() {
            let out_chunk_name = format!("c{}.flashback", out_chunks.len());
            let mut out_meta = chunk_meta.clone();
            if clip_idx > 0 && in_chunk_idx == 0 {
                out_meta.force_play_snapshot = true;
            }
            chunk_units.push((clip_idx, in_chunk_name.clone(), out_chunk_name.clone()));
            out_chunks.push((out_chunk_name, out_meta));
        }
    }
    let clip_remaps: Arc<Vec<HashMap<u32, u32>>> = Arc::new(clip_remaps);
    let mut chunks_done = 0usize;
    let mut max_clip_done = 0usize;
    run_windowed(
        &pool,
        total_chunks,
        window,
        false,
        stop,
        cancel_flag,
        |i| {
            let (clip_idx, ref in_name, ref out_name) = chunk_units[i];
            let zip_path = clip_paths_and_meta[clip_idx].0.as_path();
            let remaps = Arc::clone(&clip_remaps);
            let wtx = wtx.clone();
            let in_name = in_name.clone();
            let out_name = out_name.clone();
            Box::new(move || -> Result<()> {
                let in_name = in_name.as_str();
                let remap = &remaps[clip_idx];
                let raw_stream = with_clip_archive(zip_path, |archive| {
                    let mut entry = archive.by_name(in_name).map_err(|e| {
                        MubError::Replay(format!(
                            "Clip '{}' missing chunk '{in_name}': {e}",
                            zip_path.display()
                        ))
                    })?;
                    let mut raw = Vec::with_capacity(entry.size() as usize);
                    entry.read_to_end(&mut raw)?;
                    Ok(raw)
                })?;
                let rewritten = rewrite_flashback_stream(&raw_stream, remap).map_err(|e| {
                    MubError::Replay(format!(
                        "Failed rewriting '{in_name}' in '{}': {e}",
                        zip_path.display()
                    ))
                })?;
                drop(raw_stream);
                let packed = compress_zip_entry(&out_name, &rewritten, deflate_opts)?;
                drop(rewritten);
                wtx.send(packed)
                    .map_err(|_| MubError::Replay("Splice writer stopped".to_string()))
            })
        },
        |i, ()| {
            chunks_done += 1;
            max_clip_done = max_clip_done.max(chunk_units[i].0 + 1);
            progress_cb(SpliceProgress {
                phase: "rewrite_streams".to_string(),
                current_clip: max_clip_done,
                total_clips,
                message: format!(
                    "Pass 2/2: Rewriting stream chunk {chunks_done}/{total_chunks} ({thread_note})"
                ),
                fraction: pass1_share
                    + (0.97 - pass1_share) * (chunks_done as f32 / total_chunks.max(1) as f32),
            });
            Ok(())
        },
    )?;

    // Wait for the last chunk-cache buckets to finish compressing.
    while shared.pending_compress.load(Ordering::SeqCst) > 0 {
        check_cancelled(cancel_flag)?;
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if shared.stop.load(Ordering::Relaxed) {
        return Err(MubError::Replay("Splice aborted".to_string()));
    }
    check_cancelled(cancel_flag)?;

    // Merge markers and metadata (cheap, sequential).
    let mut cumulative_ticks: u64 = 0;
    let mut merged_markers: BTreeMap<String, ReplayMarkerEntry> = BTreeMap::new();
    let mut markers_written: usize = 0;
    let mut merged_mod_versions: BTreeMap<String, String> = BTreeMap::new();
    let mut merged_custom_ns = serde_json::Value::Null;
    let mut merged_dh_paths = serde_json::Value::Null;
    for (clip_idx, ((_, sidecar_opt), scan)) in
        clip_paths_and_meta.iter().zip(scans.iter()).enumerate()
    {
        let meta = &scan.meta;
        if clip_idx > 0 && options.insert_handoff_markers {
            let prev_sidecar = clip_paths_and_meta[clip_idx - 1].1.as_ref();
            let marker = build_boundary_marker(prev_sidecar, sidecar_opt.as_ref(), clip_idx);
            insert_marker_unique(&mut merged_markers, cumulative_ticks, marker);
            markers_written += 1;
        }
        for (tick_str, marker) in &meta.replay_markers {
            if let Ok(local_tick) = tick_str.trim().parse::<u64>() {
                let shifted_tick = cumulative_ticks.saturating_add(local_tick);
                insert_marker_unique(&mut merged_markers, shifted_tick, marker.clone());
                markers_written += 1;
            }
        }
        cumulative_ticks = cumulative_ticks.saturating_add(meta.total_ticks);
        for (k, v) in &meta.mod_versions {
            merged_mod_versions
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        union_json_value(&mut merged_custom_ns, &meta.custom_namespaces_for_registries);
        union_json_value(&mut merged_dh_paths, &meta.distant_horizon_paths);
    }

    progress_cb(SpliceProgress {
        phase: "finalize".to_string(),
        current_clip: total_clips,
        total_clips,
        message: "Writing merged metadata.json and finalizing archive...".to_string(),
        fraction: 0.98,
    });

    let mut base_extra = scans
        .first()
        .map(|s| s.meta.extra.clone())
        .unwrap_or_default();
    base_extra.remove("flashback_pid");
    base_extra.retain(|_, v| !v.is_null());
    let icon_bytes = scans.iter_mut().find_map(|s| s.icon.take());
    let chunk_count = out_chunks.len();

    let out_meta = FlashbackMeta {
        uuid: Uuid::new_v4().to_string(),
        name: options.output_name.clone(),
        total_ticks: cumulative_ticks,
        data_version,
        flashback_pid: None,
        chunks: OrderedChunkMap(out_chunks),
        replay_markers: merged_markers,
        mod_versions: merged_mod_versions,
        custom_namespaces_for_registries: merged_custom_ns,
        distant_horizon_paths: merged_dh_paths,
        extra: base_extra,
    };
    let meta_json = serde_json::to_string_pretty(&out_meta)?;

    // Hand the writer its last entries, then take the archive back to finish it.
    drop(pool);
    drop(wtx);
    let mut out_zip = writer
        .join()
        .map_err(|_| MubError::Replay("Splice writer thread panicked".to_string()))??;

    out_zip.start_file("metadata.json", deflate_opts)?;
    out_zip.write_all(meta_json.as_bytes())?;
    if let Some(icon) = icon_bytes {
        out_zip.start_file("icon.png", deflate_opts)?;
        out_zip.write_all(&icon)?;
    }

    let finished = out_zip.finish()?;
    finished.into_inner().map_err(|e| MubError::Io(e.into_error()))?.sync_all()?;

    std::fs::rename(tmp_path, output_zip)?;
    let output_bytes = std::fs::metadata(output_zip)?.len();
    tracing::info!(
        "Spliced {total_clips} clip(s) into '{}' with {threads} thread(s) in {:.2}s",
        output_zip.display(),
        started.elapsed().as_secs_f64()
    );

    Ok(SpliceResult {
        output_path: output_zip.to_path_buf(),
        output_name: options.output_name.clone(),
        clip_count: total_clips,
        chunk_count,
        total_ticks: cumulative_ticks,
        output_bytes,
        total_chunk_packets,
        unique_chunk_packets,
        raw_chunk_bytes,
        deduped_chunk_bytes,
        markers_written,
        data_version,
        threads_used: threads,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn rewrite_flashback_stream(input: &[u8], remap: &HashMap<u32, u32>) -> Result<Vec<u8>> {
    if input.len() < 4 {
        return Err(MubError::Replay("Flashback chunk too short (< 4 bytes)".into()));
    }
    let mut pos = 0usize;
    let magic = read_i32_be(input, &mut pos)?;
    if magic != FLASHBACK_MAGIC {
        return Err(MubError::Replay(format!(
            "Invalid Flashback magic: expected {FLASHBACK_MAGIC} (0x{:08X}), got {magic} (0x{:08X})",
            FLASHBACK_MAGIC as u32, magic as u32
        )));
    }

    let action_count = read_varint(input, &mut pos)?;
    if action_count < 0 {
        return Err(MubError::Replay(format!(
            "Negative action_count in Flashback header: {action_count}"
        )));
    }

    let mut cached_chunk_action_id: Option<i32> = None;
    for i in 0..action_count {
        let str_len = read_varint(input, &mut pos)?;
        if str_len < 0 || (str_len as usize) > MAX_ACTION_NAME_BYTES {
            return Err(MubError::Replay(format!(
                "Invalid action name length {str_len}"
            )));
        }
        let end = pos
            .checked_add(str_len as usize)
            .filter(|&e| e <= input.len())
            .ok_or_else(|| MubError::Replay("Truncated action name in Flashback header".into()))?;
        let name = std::str::from_utf8(&input[pos..end])
            .map_err(|e| MubError::Replay(format!("Invalid UTF-8 action name: {e}")))?;
        if name == ACTION_LEVEL_CHUNK_CACHED {
            cached_chunk_action_id = Some(i);
        }
        pos = end;
    }

    let Some(cached_id) = cached_chunk_action_id else {
        return Ok(input.to_vec());
    };

    let mut output = Vec::with_capacity(input.len() + 64);
    // Copy header (magic + action table) verbatim
    output.extend_from_slice(&input[..pos]);

    let snapshot_size = read_i32_be(input, &mut pos)?;
    if snapshot_size < 0 {
        return Err(MubError::Replay(format!(
            "Negative snapshot_size in Flashback stream: {snapshot_size}"
        )));
    }
    let snapshot_end = pos
        .checked_add(snapshot_size as usize)
        .filter(|&e| e <= input.len())
        .ok_or_else(|| {
            MubError::Replay(format!(
                "Flashback snapshot_size ({snapshot_size}) exceeds stream length ({})",
                input.len()
            ))
        })?;

    let snapshot_size_offset = output.len();
    output.extend_from_slice(&[0u8; 4]);
    let snapshot_start = output.len();
    let mut new_snapshot_end = snapshot_start;

    while pos < input.len() {
        let in_snapshot = pos < snapshot_end;
        let action_id = read_varint(input, &mut pos)?;
        let payload_len = read_i32_be(input, &mut pos)?;
        if payload_len < 0 {
            return Err(MubError::Replay(format!(
                "Negative action payload length: {payload_len}"
            )));
        }
        let payload_end = pos
            .checked_add(payload_len as usize)
            .filter(|&e| e <= input.len())
            .ok_or_else(|| MubError::Replay("Truncated action payload in Flashback stream".into()))?;

        if action_id == cached_id {
            let mut sub_pos = pos;
            let old_cache_idx_signed = read_varint(&input[..payload_end], &mut sub_pos)?;
            let old_cache_idx = u32::try_from(old_cache_idx_signed).map_err(|_| {
                MubError::Replay(format!(
                    "Negative chunk cache index: {old_cache_idx_signed}"
                ))
            })?;
            let new_cache_idx = remap.get(&old_cache_idx).copied().ok_or_else(|| {
                MubError::Replay(format!(
                    "Unmapped level_chunk_cached index {old_cache_idx}"
                ))
            })?;
            let new_cache_idx_i32 = i32::try_from(new_cache_idx).map_err(|_| {
                MubError::Replay(format!(
                    "Remapped chunk cache index {new_cache_idx} overflows i32"
                ))
            })?;

            let mut encoded_idx = Vec::with_capacity(5);
            write_varint(&mut encoded_idx, new_cache_idx_i32);

            write_varint(&mut output, action_id);
            output.extend_from_slice(&(encoded_idx.len() as i32).to_be_bytes());
            output.extend_from_slice(&encoded_idx);
        } else {
            write_varint(&mut output, action_id);
            output.extend_from_slice(&payload_len.to_be_bytes());
            output.extend_from_slice(&input[pos..payload_end]);
        }

        pos = payload_end;
        if in_snapshot {
            new_snapshot_end = output.len();
        }
    }

    let new_snapshot_size = i32::try_from(new_snapshot_end - snapshot_start)
        .map_err(|_| MubError::Replay("Rewritten snapshot size overflows i32".into()))?;
    output[snapshot_size_offset..snapshot_size_offset + 4]
        .copy_from_slice(&new_snapshot_size.to_be_bytes());

    Ok(output)
}

fn read_i32_be(data: &[u8], pos: &mut usize) -> Result<i32> {
    if *pos + 4 > data.len() {
        return Err(MubError::Replay("Unexpected EOF reading i32_be".into()));
    }
    let val = i32::from_be_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]]);
    *pos += 4;
    Ok(val)
}

fn read_varint(data: &[u8], pos: &mut usize) -> Result<i32> {
    let mut value: u32 = 0;
    let mut shift: u32 = 0;
    loop {
        if *pos >= data.len() {
            return Err(MubError::Replay("Unexpected EOF reading VarInt".into()));
        }
        let b = data[*pos];
        *pos += 1;
        value |= ((b & 0x7F) as u32) << shift;
        if (b & 0x80) == 0 {
            return Ok(value as i32);
        }
        shift += 7;
        if shift >= 35 {
            return Err(MubError::Replay("VarInt exceeds 5 bytes".into()));
        }
    }
}

fn write_varint(out: &mut Vec<u8>, value: i32) {
    let mut v = value as u32;
    loop {
        if (v & !0x7Fu32) == 0 {
            out.push(v as u8);
            return;
        }
        out.push(((v & 0x7F) | 0x80) as u8);
        v >>= 7;
    }
}

fn parse_chunk_index(name: &str) -> Option<u64> {
    name.strip_prefix('c')
        .and_then(|s| s.strip_suffix(".flashback"))
        .and_then(|n| n.parse::<u64>().ok())
}

fn sort_chunk_entries(entries: &mut [(String, ChunkMetaEntry)]) {
    entries.sort_by(|(a, _), (b, _)| {
        let ia = parse_chunk_index(a);
        let ib = parse_chunk_index(b);
        match (ia, ib) {
            (Some(na), Some(nb)) => na.cmp(&nb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.cmp(b),
        }
    });
}

fn build_boundary_marker(
    prev: Option<&ClipSidecar>,
    curr: Option<&ClipSidecar>,
    clip_idx: usize,
) -> ReplayMarkerEntry {
    let prev_end = prev.map(|s| s.end_reason.as_str()).unwrap_or("");
    let curr_start = curr.map(|s| s.start_reason.as_str()).unwrap_or("");
    let prev_bot = prev
        .map(|s| s.bot_name.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("?");
    let curr_bot = curr
        .map(|s| s.bot_name.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("?");

    let is_kick_or_recovered = prev_end.eq_ignore_ascii_case("recovered")
        || prev_end.eq_ignore_ascii_case("kick")
        || prev_end.eq_ignore_ascii_case("disconnect")
        || curr_start.eq_ignore_ascii_case("kick")
        || curr_start.eq_ignore_ascii_case("recovered");

    let is_rotation = prev_end.eq_ignore_ascii_case("rotation")
        || curr_start.eq_ignore_ascii_case("rotation");

    let colour = if is_kick_or_recovered {
        MARKER_COLOR_KICK_RECOVERED
    } else if is_rotation {
        MARKER_COLOR_ROTATION
    } else {
        MARKER_COLOR_HANDOFF
    };

    let reason_tag = if !prev_end.is_empty() {
        prev_end
    } else if !curr_start.is_empty() {
        curr_start
    } else {
        "handoff"
    };

    let description = if is_rotation && prev_bot == curr_bot {
        format!("Segment {}: {} ({})", clip_idx + 1, curr_bot, reason_tag)
    } else if prev_bot != "?" || curr_bot != "?" {
        format!("{} -> {} ({})", prev_bot, curr_bot, reason_tag)
    } else {
        format!("Clip {} ({})", clip_idx + 1, reason_tag)
    };

    ReplayMarkerEntry {
        colour,
        description,
        extra: serde_json::Map::new(),
    }
}

fn insert_marker_unique(
    markers: &mut BTreeMap<String, ReplayMarkerEntry>,
    mut tick: u64,
    entry: ReplayMarkerEntry,
) {
    while markers.contains_key(&tick.to_string()) {
        tick = tick.saturating_add(1);
    }
    markers.insert(tick.to_string(), entry);
}

fn union_json_value(dst: &mut serde_json::Value, src: &serde_json::Value) {
    use serde_json::Value;
    match (dst, src) {
        (dst_slot, Value::Null) => {
            let _ = dst_slot;
        }
        (dst_slot @ Value::Null, src_val) => {
            *dst_slot = src_val.clone();
        }
        (Value::Array(dst_arr), Value::Array(src_arr)) => {
            for item in src_arr {
                if !dst_arr.contains(item) {
                    dst_arr.push(item.clone());
                }
            }
        }
        (Value::Object(dst_map), Value::Object(src_map)) => {
            for (k, v) in src_map {
                match dst_map.get_mut(k) {
                    Some(existing) => union_json_value(existing, v),
                    None => {
                        dst_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Helpers: icon extraction, target transfer, raw cleanup, Modrinth detection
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

pub fn send_replay_to_target(spliced_zip: &Path, target_dir: &Path) -> Result<PathBuf> {
    if !spliced_zip.is_file() {
        return Err(MubError::Replay(format!(
            "Spliced replay not found: {}",
            spliced_zip.display()
        )));
    }
    let file_name = spliced_zip
        .file_name()
        .ok_or_else(|| MubError::Replay("Spliced replay path has no filename".into()))?;
    std::fs::create_dir_all(target_dir)?;
    let dest = target_dir.join(file_name);

    if let (Ok(src_c), Ok(dst_c)) = (
        std::fs::canonicalize(spliced_zip),
        std::fs::canonicalize(&dest),
    ) && src_c == dst_c
    {
        return Ok(dest);
    }

    if dest.exists() {
        std::fs::remove_file(&dest)?;
    }

    if std::fs::hard_link(spliced_zip, &dest).is_err() {
        std::fs::copy(spliced_zip, &dest)?;
    }
    Ok(dest)
}

pub fn archive_raw_session(paths: &AppPaths, session: &ReplaySession) -> Result<PathBuf> {
    if session.status == ReplaySessionStatus::Live {
        return Err(MubError::Replay(format!(
            "Cannot archive live session '{}'",
            session.session_id
        )));
    }

    let archive_dir = paths
        .replays_archive_dir()
        .join(sanitize_name(&session.session_id));
    std::fs::create_dir_all(&archive_dir)?;

    for clip in &session.clips {
        let preview = clip_preview_path(&clip.zip_path);
        for src in [&clip.zip_path, &clip.sidecar_path, &preview] {
            if src.is_file()
                && let Some(fname) = src.file_name()
            {
                let dst = archive_dir.join(fname);
                if std::fs::rename(src, &dst).is_err() {
                    std::fs::copy(src, &dst)?;
                    std::fs::remove_file(src)?;
                }
            }
        }
    }

    for dir in &session.raw_dirs {
        let _ = std::fs::remove_dir(dir);
    }

    Ok(archive_dir)
}

pub fn delete_raw_session(session: &ReplaySession) -> Result<u64> {
    if session.status == ReplaySessionStatus::Live {
        return Err(MubError::Replay(format!(
            "Cannot delete raw clips for live session '{}'",
            session.session_id
        )));
    }

    let mut freed_bytes: u64 = 0;
    for clip in &session.clips {
        let preview = clip_preview_path(&clip.zip_path);
        for path in [&clip.zip_path, &clip.sidecar_path, &preview] {
            if path.is_file() {
                if let Ok(meta) = std::fs::metadata(path) {
                    freed_bytes += meta.len();
                }
                std::fs::remove_file(path)?;
            }
        }
    }

    for dir in &session.raw_dirs {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && let Some(name) = p.file_name().and_then(|s| s.to_str())
                    && name.ends_with(INPROGRESS_SIDECAR_SUFFIX)
                    && let Ok(raw) = std::fs::read_to_string(&p)
                    && let Ok(ip) = serde_json::from_str::<InProgressSidecar>(&raw)
                    && ip.session_id == session.session_id
                    && !is_pid_alive(ip.pid)
                {
                    if let Ok(meta) = std::fs::metadata(&p) {
                        freed_bytes += meta.len();
                    }
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        let _ = std::fs::remove_dir(dir);
    }

    Ok(freed_bytes)
}

pub fn detect_modrinth_replay_targets() -> Vec<ExternalReplayTarget> {
    let mut candidate_roots: Vec<PathBuf> = Vec::new();

    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            let base = PathBuf::from(appdata);
            candidate_roots.push(base.join("ModrinthApp").join("profiles"));
            candidate_roots.push(base.join("com.modrinth.theseus").join("profiles"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let app_sup = PathBuf::from(home).join("Library").join("Application Support");
            candidate_roots.push(app_sup.join("ModrinthApp").join("profiles"));
            candidate_roots.push(app_sup.join("com.modrinth.theseus").join("profiles"));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(data_home) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            candidate_roots.push(PathBuf::from(data_home).join("ModrinthApp").join("profiles"));
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let h = PathBuf::from(home);
            candidate_roots.push(h.join(".local").join("share").join("ModrinthApp").join("profiles"));
            candidate_roots.push(h.join(".config").join("ModrinthApp").join("profiles"));
        }
    }

    let mut targets = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();

    for profiles_root in candidate_roots {
        if !profiles_root.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&profiles_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let prof_dir = entry.path();
            if !prof_dir.is_dir() {
                continue;
            }
            let replays_dir = prof_dir.join("flashback").join("replays");
            if !replays_dir.is_dir() {
                continue;
            }
            let canon = std::fs::canonicalize(&replays_dir).unwrap_or_else(|_| replays_dir.clone());
            if !seen_paths.insert(canon) {
                continue;
            }
            let folder_name = prof_dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("profile")
                .to_string();
            let display_name = read_modrinth_profile_name(&prof_dir).unwrap_or_else(|| folder_name.clone());
            targets.push(ExternalReplayTarget {
                id: format!("modrinth:{folder_name}"),
                name: format!("Modrinth: {display_name}"),
                path: replays_dir,
                source: "modrinth".to_string(),
            });
        }
    }

    targets.sort_by(|a, b| a.name.cmp(&b.name));
    targets
}

fn read_modrinth_profile_name(profile_dir: &Path) -> Option<String> {
    let json_path = profile_dir.join("profile.json");
    let raw = std::fs::read_to_string(json_path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("name")
        .and_then(|n| n.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn sanitize_name(s: &str) -> String {
    let out: String = s
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "replay".to_string()
    } else {
        out
    }
}

pub fn resolve_replay_target_dir(
    paths: &AppPaths,
    profiles: &ProfileStore,
    settings: &LauncherSettings,
    query: &str,
) -> PathBuf {
    if let Some(p) = profiles.get(query).or_else(|| profiles.find_by_name(query)) {
        return paths.instance_dir(&p.id).join("flashback").join("replays");
    }
    for t in &settings.replay_external_targets {
        if t.id.eq_ignore_ascii_case(query) || t.name.eq_ignore_ascii_case(query) {
            return t.path.clone();
        }
    }
    for t in detect_modrinth_replay_targets() {
        if t.id.eq_ignore_ascii_case(query) || t.name.eq_ignore_ascii_case(query) {
            return t.path;
        }
    }
    PathBuf::from(query)
}

pub fn resolve_spliced_replay_path(paths: &AppPaths, query: &str) -> Result<PathBuf> {
    let direct = PathBuf::from(query);
    if direct.is_file() {
        return Ok(direct);
    }
    let in_spliced = paths.replays_spliced_dir().join(query);
    if in_spliced.is_file() {
        return Ok(in_spliced);
    }
    let index = load_replay_index(paths)?;
    if let Some(rec) = index.spliced.iter().find(|r| {
        r.id == query
            || r.session_id == query
            || r.name.eq_ignore_ascii_case(query)
            || r.output_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(query))
    }) && rec.output_path.is_file()
    {
        return Ok(rec.output_path.clone());
    }
    Err(MubError::Replay(format!(
        "Spliced replay '{query}' not found"
    )))
}

pub fn record_replay_export(paths: &AppPaths, src: &Path, dest: &Path) -> Result<()> {
    let mut index = load_replay_index(paths)?;
    let src_canon = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let mut changed = false;
    for rec in &mut index.spliced {
        let rec_canon =
            std::fs::canonicalize(&rec.output_path).unwrap_or_else(|_| rec.output_path.clone());
        if rec_canon == src_canon && !rec.exported_targets.iter().any(|p| p == dest) {
            rec.exported_targets.push(dest.to_path_buf());
            changed = true;
        }
    }
    if changed {
        save_replay_index(paths, &index)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{ModLoader, ProfileKind};

    fn write_mc_string(out: &mut Vec<u8>, s: &str) {
        write_varint(out, s.len() as i32);
        out.extend_from_slice(s.as_bytes());
    }

    fn build_flashback_stream(
        snapshot_actions: &[(i32, Vec<u8>)],
        tick_actions: &[(i32, Vec<u8>)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&FLASHBACK_MAGIC.to_be_bytes());
        write_varint(&mut out, 2); // action_count
        write_mc_string(&mut out, "flashback:action/dummy"); // id 0
        write_mc_string(&mut out, ACTION_LEVEL_CHUNK_CACHED); // id 1

        let mut snap = Vec::new();
        for (id, payload) in snapshot_actions {
            write_varint(&mut snap, *id);
            snap.extend_from_slice(&(payload.len() as i32).to_be_bytes());
            snap.extend_from_slice(payload);
        }
        out.extend_from_slice(&(snap.len() as i32).to_be_bytes());
        out.extend_from_slice(&snap);

        for (id, payload) in tick_actions {
            write_varint(&mut out, *id);
            out.extend_from_slice(&(payload.len() as i32).to_be_bytes());
            out.extend_from_slice(payload);
        }
        out
    }

    fn parse_flashback_stream(data: &[u8]) -> (i32, Vec<String>, i32, Vec<(i32, Vec<u8>, bool)>) {
        let mut pos = 0usize;
        let magic = read_i32_be(data, &mut pos).unwrap();
        let count = read_varint(data, &mut pos).unwrap();
        let mut actions = Vec::new();
        for _ in 0..count {
            let len = read_varint(data, &mut pos).unwrap() as usize;
            let s = std::str::from_utf8(&data[pos..pos + len]).unwrap().to_string();
            pos += len;
            actions.push(s);
        }
        let snap_size = read_i32_be(data, &mut pos).unwrap();
        let snap_end = pos + snap_size as usize;
        let mut parsed = Vec::new();
        while pos < data.len() {
            let in_snap = pos < snap_end;
            let id = read_varint(data, &mut pos).unwrap();
            let plen = read_i32_be(data, &mut pos).unwrap() as usize;
            let payload = data[pos..pos + plen].to_vec();
            pos += plen;
            parsed.push((id, payload, in_snap));
        }
        assert_eq!(pos, data.len());
        (magic, actions, snap_size, parsed)
    }

    fn varint_bytes(v: i32) -> Vec<u8> {
        let mut b = Vec::new();
        write_varint(&mut b, v);
        b
    }

    fn make_cache_packet(tag: &str) -> Vec<u8> {
        tag.as_bytes().to_vec()
    }

    fn write_synthetic_clip_zip(
        path: &Path,
        data_version: i64,
        chunks: Vec<(String, u64, bool, Vec<u8>)>,
        cache_packets: &[Vec<u8>],
        markers: BTreeMap<String, ReplayMarkerEntry>,
        icon: Option<&[u8]>,
    ) {
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1));
        let mut zip = ZipWriter::new(File::create(path).unwrap());

        // Intentionally insert chunks in reverse order if needed; JSON will reflect input Vec order
        let mut chunk_meta_entries = Vec::new();
        let mut total_ticks = 0u64;
        for (name, dur, force, bytes) in chunks {
            total_ticks += dur;
            zip.start_file(&name, opts).unwrap();
            zip.write_all(&bytes).unwrap();
            chunk_meta_entries.push((
                name,
                ChunkMetaEntry {
                    duration: dur,
                    force_play_snapshot: force,
                    extra: serde_json::Map::new(),
                },
            ));
        }

        // Write cache buckets of 10,000
        for (bucket_idx, bucket) in cache_packets.chunks(CACHE_BUCKET_SIZE).enumerate() {
            zip.start_file(format!("level_chunk_caches/{bucket_idx}"), opts)
                .unwrap();
            for pkt in bucket {
                zip.write_all(&(pkt.len() as u32).to_be_bytes()).unwrap();
                zip.write_all(pkt).unwrap();
            }
        }

        if let Some(ic) = icon {
            zip.start_file("icon.png", opts).unwrap();
            zip.write_all(ic).unwrap();
        }

        let mut mod_versions = BTreeMap::new();
        mod_versions.insert("flashback".to_string(), "0.43.6".to_string());
        let meta = FlashbackMeta {
            uuid: Uuid::new_v4().to_string(),
            name: "clip".to_string(),
            total_ticks,
            data_version,
            flashback_pid: None,
            chunks: OrderedChunkMap(chunk_meta_entries),
            replay_markers: markers,
            mod_versions,
            custom_namespaces_for_registries: serde_json::json!({"worldgen": ["minecraft:overworld"]}),
            distant_horizon_paths: serde_json::json!(["dh/clip"]),
            extra: serde_json::Map::new(),
        };
        zip.start_file("metadata.json", opts).unwrap();
        zip.write_all(serde_json::to_string(&meta).unwrap().as_bytes())
            .unwrap();
        zip.finish().unwrap();
    }

    fn read_zip_entries(path: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut ar = ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut out = BTreeMap::new();
        for i in 0..ar.len() {
            let mut f = ar.by_index(i).unwrap();
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            out.insert(f.name().to_string(), buf);
        }
        out
    }

    fn build_parallel_fixture(dir: &Path) -> Vec<(PathBuf, Option<ClipSidecar>)> {
        let mut clips = Vec::new();
        for c in 0..6usize {
            // 12,500 packets per clip: two source buckets, and half the packets repeat
            // across clips so dedup and bucket boundaries both get exercised.
            let pkts: Vec<Vec<u8>> = (0..12_500usize)
                .map(|i| {
                    if i % 2 == 0 {
                        make_cache_packet(&format!("shared_{}", i % 7_000))
                    } else {
                        make_cache_packet(&format!("clip{c}_{i}"))
                    }
                })
                .collect();
            let chunks: Vec<(String, u64, bool, Vec<u8>)> = (0..9usize)
                .map(|k| {
                    let refs: Vec<(i32, Vec<u8>)> = (0..40usize)
                        .map(|j| (1, varint_bytes(((k * 1_377 + j * 311) % 12_500) as i32)))
                        .collect();
                    let stream = build_flashback_stream(
                        &[(0, vec![c as u8, k as u8]), (1, varint_bytes((k * 97) as i32))],
                        &refs,
                    );
                    (format!("c{k}.flashback"), 40, false, stream)
                })
                .collect();
            let mut markers = BTreeMap::new();
            markers.insert(
                "10".to_string(),
                ReplayMarkerEntry {
                    colour: 0x101010 + c as i64,
                    description: format!("clip {c}"),
                    extra: serde_json::Map::new(),
                },
            );
            let path = dir.join(format!("p{c}.zip"));
            let icon: Option<&[u8]> = if c == 1 { Some(b"ICON1") } else { None };
            write_synthetic_clip_zip(&path, 4770, chunks, &pkts, markers, icon);
            clips.push((
                path,
                Some(ClipSidecar {
                    bot_name: format!("Bot{c}"),
                    start_reason: "rotation".into(),
                    end_reason: "rotation".into(),
                    ..Default::default()
                }),
            ));
        }
        clips
    }

    #[test]
    fn parallel_splice_matches_single_thread_output() {
        let dir = std::env::temp_dir().join(format!("mub_parallel_splice_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let clips = build_parallel_fixture(&dir);

        for dedup in [true, false] {
            let mut outputs = Vec::new();
            for threads in [1usize, 2, 8] {
                let out = dir.join(format!("out_{dedup}_{threads}.zip"));
                let mut fractions = Vec::new();
                let res = splice_replays(
                    &clips,
                    &out,
                    &SpliceOptions {
                        output_name: "Parallel".into(),
                        deduplicate_chunks: dedup,
                        threads,
                        ..Default::default()
                    },
                    |p| fractions.push(p.fraction),
                    None,
                )
                .unwrap();
                assert_eq!(res.threads_used, threads);
                assert_eq!(res.chunk_count, 6 * 9);
                assert_eq!(res.total_chunk_packets, 6 * 12_500);
                if dedup {
                    assert_eq!(res.unique_chunk_packets, 3_500 + 6 * 6_250);
                } else {
                    assert_eq!(res.unique_chunk_packets, 6 * 12_500);
                }
                assert!(fractions.windows(2).all(|w| w[1] >= w[0]), "progress went backwards");
                assert!(fractions.last().copied().unwrap_or(0.0) > 0.9);

                let mut entries = read_zip_entries(&out);
                let meta: serde_json::Value =
                    serde_json::from_slice(&entries.remove("metadata.json").unwrap()).unwrap();
                let mut meta = meta;
                meta.as_object_mut().unwrap().remove("uuid");
                assert_eq!(entries.get("icon.png").map(|v| v.as_slice()), Some(&b"ICON1"[..]));
                outputs.push((meta, entries, res));
            }
            let (m0, e0, r0) = &outputs[0];
            for (m, e, r) in &outputs[1..] {
                assert_eq!(m0, m, "metadata differs between thread counts (dedup={dedup})");
                assert_eq!(e0.keys().collect::<Vec<_>>(), e.keys().collect::<Vec<_>>());
                assert!(e0 == e, "entry bytes differ between thread counts (dedup={dedup})");
                assert_eq!(r0.unique_chunk_packets, r.unique_chunk_packets);
                assert_eq!(r0.deduped_chunk_bytes, r.deduped_chunk_bytes);
                assert_eq!(r0.markers_written, r.markers_written);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_splice_cancel_and_error_leave_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("mub_parallel_cancel_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut clips = build_parallel_fixture(&dir);

        // Cancel during pass 1.
        let cancel = AtomicBool::new(false);
        let out = dir.join("cancelled.zip");
        let err = splice_replays(
            &clips,
            &out,
            &SpliceOptions { threads: 4, ..Default::default() },
            |p| {
                if p.phase == "dedup_chunks" {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            Some(&cancel),
        )
        .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(!out.exists());

        // A corrupt .flashback chunk in the last clip surfaces its real error.
        let bad = dir.join("bad.zip");
        write_synthetic_clip_zip(
            &bad,
            4770,
            vec![("c0.flashback".to_string(), 10, false, vec![0, 1, 2, 3, 4, 5])],
            &[make_cache_packet("x")],
            BTreeMap::new(),
            None,
        );
        clips.push((bad, None));
        let out = dir.join("broken.zip");
        let err = splice_replays(
            &clips,
            &out,
            &SpliceOptions { threads: 4, ..Default::default() },
            |_| {},
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Invalid Flashback magic"), "{err}");
        assert!(!out.exists());

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn splice_dedup_varint_snapshot_markers_and_numeric_order() {
        let dir = std::env::temp_dir().join(format!("mub_splice_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Clip 1: 11 chunks (c10 intentionally placed before c2 in metadata JSON!)
        // 10 cache packets; packet 5 = "SHARED_CHUNK_PACKET" (1-byte VarInt 5)
        let mut c1_pkts: Vec<Vec<u8>> = (0..10).map(|i| make_cache_packet(&format!("c1_{i}"))).collect();
        c1_pkts[5] = make_cache_packet("SHARED_CHUNK_PACKET");

        let mut c1_chunks = Vec::new();
        // Put c10 first, then c0..c9 to verify numeric sorting puts c10 after c9!
        let c10_stream = build_flashback_stream(&[(0, vec![0xAA])], &[]);
        c1_chunks.push(("c10.flashback".to_string(), 100, false, c10_stream));
        for i in 0..10 {
            let stream = if i == 0 {
                build_flashback_stream(
                    &[(0, vec![1, 2, 3]), (1, varint_bytes(5))],
                    &[(1, varint_bytes(5)), (0, vec![9])],
                )
            } else {
                build_flashback_stream(&[(0, vec![i as u8])], &[])
            };
            c1_chunks.push((format!("c{i}.flashback"), 100, false, stream));
        }

        let mut c1_markers = BTreeMap::new();
        c1_markers.insert(
            "50".to_string(),
            ReplayMarkerEntry {
                colour: 0x112233,
                description: "Clip1 Marker".to_string(),
                extra: serde_json::Map::new(),
            },
        );
        let clip1_zip = dir.join("clip1.zip");
        write_synthetic_clip_zip(&clip1_zip, 4770, c1_chunks, &c1_pkts, c1_markers, Some(b"PNGDATA"));

        // Clip 2: 250 packets -> old idx 5 ("CLIP2_P5") remaps to 1-byte->2-byte boundary (>= 128)!
        // Packet 200 duplicates "SHARED_CHUNK_PACKET" from Clip 1!
        let mut c2_pkts: Vec<Vec<u8>> = (0..250).map(|i| make_cache_packet(&format!("c2_{i}"))).collect();
        c2_pkts[200] = make_cache_packet("SHARED_CHUNK_PACKET");
        let c2_stream = build_flashback_stream(
            &[(0, vec![0x10]), (1, varint_bytes(5)), (1, varint_bytes(200))],
            &[(1, varint_bytes(5))],
        );
        let mut c2_markers = BTreeMap::new();
        c2_markers.insert(
            "25".to_string(),
            ReplayMarkerEntry {
                colour: 0x445566,
                description: "Clip2 Marker".to_string(),
                extra: serde_json::Map::new(),
            },
        );
        let clip2_zip = dir.join("clip2.zip");
        write_synthetic_clip_zip(
            &clip2_zip,
            4770,
            vec![("c0.flashback".to_string(), 500, false, c2_stream)],
            &c2_pkts,
            c2_markers,
            None,
        );

        // Clip 3: 16,500 packets (across level_chunk_caches/0 and level_chunk_caches/1) so next unique
        // packet gets index >= 16,384 (3-byte VarInt!) and Clip 3's packet at old idx 5 remaps to 2-byte,
        // while Clip 4's packet at old idx 5 remaps to 3-byte (>= 16,384)!
        let mut c3_pkts: Vec<Vec<u8>> = (0..16_500)
            .map(|i| make_cache_packet(&format!("c3_{i}")))
            .collect();
        c3_pkts[10_005] = make_cache_packet("SHARED_CHUNK_PACKET");
        let c3_stream = build_flashback_stream(
            &[(1, varint_bytes(10_005))],
            &[(1, varint_bytes(5))],
        );
        let clip3_zip = dir.join("clip3.zip");
        write_synthetic_clip_zip(
            &clip3_zip,
            4770,
            vec![("c0.flashback".to_string(), 300, false, c3_stream)],
            &c3_pkts,
            BTreeMap::new(),
            None,
        );

        // Clip 4: old idx 5 ("CLIP4_P5") will get new idx >= 16858 (3-byte VarInt!)
        let c4_pkts = (0..10).map(|i| make_cache_packet(&format!("c4_{i}"))).collect::<Vec<_>>();
        let c4_stream = build_flashback_stream(
            &[(0, vec![0x77]), (1, varint_bytes(5))],
            &[(1, varint_bytes(5))],
        );
        let clip4_zip = dir.join("clip4.zip");
        write_synthetic_clip_zip(
            &clip4_zip,
            4770,
            vec![("c0.flashback".to_string(), 200, false, c4_stream)],
            &c4_pkts,
            BTreeMap::new(),
            None,
        );

        let side1 = ClipSidecar {
            bot_name: "BotA".into(),
            start_reason: "start".into(),
            end_reason: "rotation".into(),
            ..Default::default()
        };
        let side2 = ClipSidecar {
            bot_name: "BotA".into(),
            start_reason: "rotation".into(),
            end_reason: "handoff".into(),
            ..Default::default()
        };
        let side3 = ClipSidecar {
            bot_name: "BotB".into(),
            start_reason: "handoff".into(),
            end_reason: "kick".into(),
            ..Default::default()
        };
        let side4 = ClipSidecar {
            bot_name: "BotC".into(),
            start_reason: "kick".into(),
            end_reason: "job_done".into(),
            ..Default::default()
        };

        let out_zip = dir.join("spliced.zip");
        let res = splice_replays(
            &[
                (clip1_zip.clone(), Some(side1)),
                (clip2_zip, Some(side2)),
                (clip3_zip, Some(side3)),
                (clip4_zip, Some(side4)),
            ],
            &out_zip,
            &SpliceOptions {
                output_name: "Combined Build".to_string(),
                deduplicate_chunks: true,
                insert_handoff_markers: true,
                drop_clip_ids: Vec::new(),
                threads: 0,
            },
            |_| {},
            None,
        )
        .unwrap();

        assert_eq!(res.clip_count, 4);
        assert_eq!(res.chunk_count, 14);
        assert_eq!(res.total_ticks, 1100 + 500 + 300 + 200);
        // Two duplicates of SHARED_CHUNK_PACKET were deduplicated
        assert_eq!(res.total_chunk_packets, 10 + 250 + 16_500 + 10);
        assert_eq!(res.unique_chunk_packets, res.total_chunk_packets - 2);
        assert!(res.deduped_chunk_bytes < res.raw_chunk_bytes);

        // Verify output zip contents
        let mut archive = ZipArchive::new(File::open(&out_zip).unwrap()).unwrap();
        assert!(archive.by_name("level_chunk_caches/0").is_ok());
        assert!(archive.by_name("level_chunk_caches/1").is_ok());
        assert_eq!(extract_clip_icon(&out_zip).as_deref(), Some(b"PNGDATA".as_slice()));

        let out_meta: FlashbackMeta =
            serde_json::from_reader(archive.by_name("metadata.json").unwrap()).unwrap();
        assert_eq!(out_meta.name, "Combined Build");
        assert_eq!(out_meta.total_ticks, 2100);
        assert_eq!(out_meta.data_version, 4770);

        // Verify numeric ordering: c0..c13, with c10 having payload [0xAA] from clip1's c10.flashback!
        assert_eq!(out_meta.chunks.0.len(), 14);
        assert_eq!(out_meta.chunks.0[10].0, "c10.flashback");
        assert!(!out_meta.chunks.0[0].1.force_play_snapshot);
        assert!(out_meta.chunks.0[11].1.force_play_snapshot); // first chunk of clip 2
        assert!(out_meta.chunks.0[12].1.force_play_snapshot); // first chunk of clip 3
        assert!(out_meta.chunks.0[13].1.force_play_snapshot); // first chunk of clip 4

        let mut c10_bytes = Vec::new();
        archive.by_name("c10.flashback").unwrap().read_to_end(&mut c10_bytes).unwrap();
        let (_, _, _, c10_parsed) = parse_flashback_stream(&c10_bytes);
        assert_eq!(c10_parsed[0].1, vec![0xAA]);

        // Verify Clip 2 chunk (output c11.flashback):
        // Old idx 5 (1 byte) -> new idx 15 (1 byte) or >= 128? Wait: Clip 1 had 10 packets, so Clip 2's idx 5 -> 15 (1 byte)!
        // Let's check Clip 3 chunk (output c12.flashback) and Clip 4 chunk (output c13.flashback):
        // Clip 3 had 259 preceding packets -> old idx 5 -> 264 (2-byte VarInt!)
        let mut c12_bytes = Vec::new();
        archive.by_name("c12.flashback").unwrap().read_to_end(&mut c12_bytes).unwrap();
        let (magic3, _, snap3, c12_parsed) = parse_flashback_stream(&c12_bytes);
        assert_eq!(magic3, FLASHBACK_MAGIC);
        assert!(snap3 > 0);
        let mut p = 0;
        // Snapshot action in c12 was old idx 10_005 ("SHARED_CHUNK_PACKET") -> remapped to 5! (3-byte -> 1-byte shrink!)
        assert_eq!(read_varint(&c12_parsed[0].1, &mut p).unwrap(), 5);
        assert!(c12_parsed[0].2);
        p = 0;
        // Post-snapshot action in c12 was old idx 5 -> remapped to 264 (2-byte VarInt!)
        let remapped_c3_p5 = read_varint(&c12_parsed[1].1, &mut p).unwrap();
        assert_eq!(remapped_c3_p5, 264);
        assert_eq!(c12_parsed[1].1.len(), 2);
        assert!(!c12_parsed[1].2);

        // Clip 4 chunk (output c13.flashback): old idx 5 -> >= 16384 (3-byte VarInt!) AND inside snapshot!
        let mut c13_bytes = Vec::new();
        archive.by_name("c13.flashback").unwrap().read_to_end(&mut c13_bytes).unwrap();
        let (_, _, snap4, c13_parsed) = parse_flashback_stream(&c13_bytes);
        let mut p = 0;
        let remapped_c4_p5 = read_varint(&c13_parsed[1].1, &mut p).unwrap();
        assert!(remapped_c4_p5 >= 16384, "expected 3-byte VarInt >= 16384, got {remapped_c4_p5}");
        assert_eq!(c13_parsed[1].1.len(), 3);
        assert!(c13_parsed[1].2);
        // Snapshot size must match action 0 (1 + 4 + 1 = 6) + action 1 (1 + 4 + 3 = 8) = 14 bytes!
        assert_eq!(snap4, 14);

        // Verify markers: shifted (50, 1125) + 3 boundary markers (1100 rotation, 1600 handoff, 1900 kick)
        assert_eq!(out_meta.replay_markers["50"].description, "Clip1 Marker");
        assert_eq!(out_meta.replay_markers["1100"].colour, MARKER_COLOR_ROTATION);
        assert_eq!(out_meta.replay_markers["1125"].description, "Clip2 Marker");
        assert_eq!(out_meta.replay_markers["1600"].colour, MARKER_COLOR_HANDOFF);
        assert_eq!(out_meta.replay_markers["1900"].colour, MARKER_COLOR_KICK_RECOVERED);

        // Verify raw metadata.json uses Flashback's exact schema:
        // - no null top-level fields (FlashbackMeta.fromJson calls getAsJsonObject on present keys)
        // - markers serialized under "markers", not "replayMarkers"
        let raw_meta_json: serde_json::Value = {
            let meta_entry = archive.by_name("metadata.json").unwrap();
            serde_json::from_reader(BufReader::new(meta_entry)).unwrap()
        };
        let meta_obj = raw_meta_json.as_object().unwrap();
        for (k, v) in meta_obj {
            assert!(!v.is_null(), "metadata.json key '{k}' must not be null");
        }
        assert!(meta_obj.contains_key("markers"));
        assert!(!meta_obj.contains_key("replayMarkers"));

        // Verify mismatched data_version fails cleanly
        let mismatch_zip = dir.join("mismatch.zip");
        write_synthetic_clip_zip(
            &mismatch_zip,
            9999,
            vec![("c0.flashback".to_string(), 10, false, build_flashback_stream(&[], &[]))],
            &[],
            BTreeMap::new(),
            None,
        );
        let err = splice_replays(
            &[(clip1_zip, None), (mismatch_zip, None)],
            &dir.join("should_fail.zip"),
            &SpliceOptions::default(),
            |_| {},
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("data_version"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn splice_omits_null_metadata_fields_for_flashback_compat() {
        let dir = std::env::temp_dir().join(format!("mub_splice_null_meta_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Build two minimal clips whose metadata.json omits distantHorizonPaths & customNamespacesForRegistries
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1));
        let mut clips = Vec::new();
        for i in 0..2 {
            let p = dir.join(format!("clip{i}.zip"));
            let mut z = ZipWriter::new(File::create(&p).unwrap());
            z.start_file("c0.flashback", opts).unwrap();
            z.write_all(&build_flashback_stream(&[], &[])).unwrap();
            let raw_meta = serde_json::json!({
                "uuid": Uuid::new_v4().to_string(),
                "name": format!("clip{i}"),
                "version_string": "26.3",
                "data_version": 5023,
                "protocol_version": 777,
                "total_ticks": 100,
                "chunks": {
                    "c0.flashback": { "duration": 100, "forcePlaySnapshot": false }
                }
            });
            z.start_file("metadata.json", opts).unwrap();
            z.write_all(serde_json::to_string(&raw_meta).unwrap().as_bytes())
                .unwrap();
            z.finish().unwrap();
            clips.push((p, None));
        }

        let out_zip = dir.join("spliced.zip");
        splice_replays(&clips, &out_zip, &SpliceOptions::default(), |_| {}, None).unwrap();

        let mut archive = ZipArchive::new(File::open(&out_zip).unwrap()).unwrap();
        let raw_meta: serde_json::Value =
            serde_json::from_reader(BufReader::new(archive.by_name("metadata.json").unwrap()))
                .unwrap();
        let obj = raw_meta.as_object().unwrap();
        for (k, v) in obj {
            assert!(!v.is_null(), "metadata.json key '{k}' must not be null");
        }
        assert!(!obj.contains_key("distantHorizonPaths"));
        assert!(!obj.contains_key("customNamespacesForRegistries"));
        assert!(obj.contains_key("markers"));
        assert!(!obj.contains_key("replayMarkers"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recover_orphaned_temp_recording_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("mub_recover_test_{}", Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        paths.ensure_dirs().unwrap();

        let prof = Profile::new(
            "BotRec1",
            ProfileKind::Bot,
            "26.3",
            ModLoader::Fabric {
                loader_version: "0.18.0".to_string(),
            },
        );
        let temp_dir = paths
            .instance_dir(&prof.id)
            .join("flashback")
            .join("temp")
            .join("recording")
            .join("temp_seg_1");
        let cache_dir = temp_dir.join("level_chunk_caches");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let stream = build_flashback_stream(&[(0, vec![1, 2])], &[]);
        std::fs::write(temp_dir.join("c0.flashback"), &stream).unwrap();
        std::fs::write(temp_dir.join("c1.flashback"), &stream).unwrap();
        // c2.flashback is referenced in metadata.json, but missing on disk (crash mid-write)
        std::fs::write(cache_dir.join("0"), b"\x00\x00\x00\x04TEST").unwrap();
        std::fs::write(temp_dir.join("icon.png"), b"ICONBYTES").unwrap();

        let meta_json = serde_json::json!({
            "uuid": Uuid::new_v4().to_string(),
            "name": "TempSeg",
            "total_ticks": 600,
            "data_version": 4770,
            "flashback_pid": 99999999u64,
            "chunks": {
                "c0.flashback": { "duration": 200, "forcePlaySnapshot": false },
                "c1.flashback": { "duration": 200, "forcePlaySnapshot": false },
                "c2.flashback": { "duration": 200, "forcePlaySnapshot": false }
            }
        });
        std::fs::write(
            temp_dir.join("metadata.json"),
            serde_json::to_string_pretty(&meta_json).unwrap(),
        )
        .unwrap();

        let raw_session_dir = paths.replays_raw_dir().join("sess_crash_1");
        std::fs::create_dir_all(&raw_session_dir).unwrap();
        let ip_path = raw_session_dir.join("seg_0001_main_BotRec1.inprogress.manhattan-clip.json");
        let ip = InProgressSidecar {
            schema_version: 1,
            job_id: "job_1".into(),
            project_name: "Tower".into(),
            session_id: "sess_crash_1".into(),
            slot_id: "main".into(),
            segment_seq: 1,
            bot_name: "BotRec1".into(),
            bot_uuid: "uuid-1".into(),
            profile_id: Some(prof.id.clone()),
            world: Some("world".into()),
            dimension: "minecraft:overworld".into(),
            mc_version: "26.3".into(),
            start_utc_ms: 1_700_000_000_000,
            start_reason: "start".into(),
            pid: 99999999,
            flashback_temp_dir: Some(temp_dir.to_string_lossy().into_owned()),
        };
        std::fs::write(&ip_path, serde_json::to_string_pretty(&ip).unwrap()).unwrap();

        let scan = scan_replay_workspace(&paths, &[prof.clone()]).unwrap();
        assert_eq!(scan.orphaned_temps.len(), 1);
        assert_eq!(scan.orphaned_temps[0].chunk_count, 3);
        assert_eq!(scan.orphaned_temps[0].existing_chunk_count, 2);
        assert_eq!(scan.sessions.len(), 1);
        assert_eq!(scan.sessions[0].status, ReplaySessionStatus::Partial);

        let recovered = recover_orphaned_recording(&paths, &scan.orphaned_temps[0]).unwrap();
        assert!(recovered.zip_path.is_file());
        assert!(recovered.sidecar_path.is_file());
        assert!(recovered.is_recovered);
        assert_eq!(recovered.sidecar.end_reason, "recovered");
        assert_eq!(recovered.sidecar.duration_ticks, 400);
        assert!(!temp_dir.exists());
        assert!(!ip_path.exists());
        assert_eq!(
            extract_clip_icon(&recovered.zip_path).as_deref(),
            Some(b"ICONBYTES".as_slice())
        );

        let archive = ZipArchive::new(File::open(&recovered.zip_path).unwrap()).unwrap();
        assert_eq!(archive.len(), 5);
        drop(archive);

        let scan_after = scan_replay_workspace(&paths, &[prof]).unwrap();
        assert!(scan_after.orphaned_temps.is_empty());
        assert_eq!(scan_after.sessions[0].status, ReplaySessionStatus::Ready);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecar_scan_gaps_live_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("mub_scan_test_{}", Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        paths.ensure_dirs().unwrap();

        let prof = Profile::new("PlayerView", ProfileKind::Player, "26.3", ModLoader::Vanilla);
        let raw_dir = paths.replays_raw_dir().join("sess_gap");
        let inst_manhattan_dir = paths
            .instance_dir(&prof.id)
            .join("flashback")
            .join("replays")
            .join("manhattan")
            .join("sess_gap");
        std::fs::create_dir_all(&raw_dir).unwrap();
        std::fs::create_dir_all(&inst_manhattan_dir).unwrap();

        // Clip 1 in replays/raw/sess_gap (1000..2000)
        let zip1 = raw_dir.join("seg_0001_main_Bot1.zip");
        write_synthetic_clip_zip(
            &zip1,
            4770,
            vec![("c0.flashback".to_string(), 100, false, build_flashback_stream(&[], &[]))],
            &[],
            BTreeMap::new(),
            None,
        );
        let side1 = ClipSidecar {
            schema_version: 1,
            job_id: "job_g".into(),
            project_name: "Bridge".into(),
            session_id: "sess_gap".into(),
            slot_id: "main".into(),
            segment_seq: 1,
            bot_name: "Bot1".into(),
            bot_uuid: "u1".into(),
            profile_id: None,
            world: None,
            dimension: "minecraft:overworld".into(),
            mc_version: "26.3".into(),
            flashback_version: Some("0.43.6".into()),
            clip_file: Some("seg_0001_main_Bot1.zip".into()),
            start_utc_ms: 10_000,
            end_utc_ms: 20_000,
            duration_ticks: 100,
            start_reason: "start".into(),
            end_reason: "kick".into(),
            file_size_bytes: Some(123),
            chunks_worked: vec![[0, 0]],
            path_samples: vec![PathSample {
                t_ms: 10_000,
                x: 10,
                y: 64,
                z: -5,
            }],
            error: None,
        };
        std::fs::write(
            raw_dir.join("seg_0001_main_Bot1.manhattan-clip.json"),
            serde_json::to_string_pretty(&side1).unwrap(),
        )
        .unwrap();

        // Clip 2 in instance/flashback/replays/manhattan/sess_gap (25_000..35_000 -> 5,000ms gap!)
        let zip2 = inst_manhattan_dir.join("seg_0002_main_Bot2.zip");
        write_synthetic_clip_zip(
            &zip2,
            4770,
            vec![("c0.flashback".to_string(), 150, false, build_flashback_stream(&[], &[]))],
            &[],
            BTreeMap::new(),
            None,
        );
        let side2 = ClipSidecar {
            segment_seq: 2,
            bot_name: "Bot2".into(),
            clip_file: Some("seg_0002_main_Bot2.zip".into()),
            start_utc_ms: 25_000,
            end_utc_ms: 35_000,
            duration_ticks: 150,
            start_reason: "handoff".into(),
            end_reason: "job_done".into(),
            ..side1.clone()
        };
        std::fs::write(
            inst_manhattan_dir.join("seg_0002_main_Bot2.manhattan-clip.json"),
            serde_json::to_string_pretty(&side2).unwrap(),
        )
        .unwrap();

        // Live session using current test process PID
        let live_dir = paths.replays_raw_dir().join("sess_live");
        std::fs::create_dir_all(&live_dir).unwrap();
        let live_ip = InProgressSidecar {
            schema_version: 1,
            job_id: "job_l".into(),
            project_name: "Castle".into(),
            session_id: "sess_live".into(),
            slot_id: "main".into(),
            segment_seq: 1,
            bot_name: "BotLive".into(),
            bot_uuid: "ul".into(),
            profile_id: None,
            world: None,
            dimension: "minecraft:overworld".into(),
            mc_version: "26.3".into(),
            start_utc_ms: 50_000,
            start_reason: "start".into(),
            pid: std::process::id() as u64,
            flashback_temp_dir: None,
        };
        std::fs::write(
            live_dir.join("seg_0001_main_BotLive.inprogress.manhattan-clip.json"),
            serde_json::to_string_pretty(&live_ip).unwrap(),
        )
        .unwrap();

        let scan = scan_replay_workspace(&paths, &[prof.clone()]).unwrap();
        assert_eq!(scan.sessions.len(), 2);

        let live_sess = scan.sessions.iter().find(|s| s.session_id == "sess_live").unwrap();
        assert_eq!(live_sess.status, ReplaySessionStatus::Live);
        assert!(delete_raw_session(live_sess).is_err());
        assert!(archive_raw_session(&paths, live_sess).is_err());

        let gap_sess = scan.sessions.iter().find(|s| s.session_id == "sess_gap").unwrap();
        assert_eq!(gap_sess.status, ReplaySessionStatus::Partial);
        assert_eq!(gap_sess.clips.len(), 2);
        assert_eq!(gap_sess.bots, vec!["Bot1", "Bot2"]);
        assert_eq!(gap_sess.gaps.len(), 1);
        assert_eq!(gap_sess.gaps[0].duration_ms, 5_000);
        assert_eq!(gap_sess.total_ticks, 250);

        // Splice and send to target
        let (splice_res, _) = splice_session(
            &paths,
            gap_sess,
            None,
            &SpliceOptions {
                output_name: "Bridge Splice".into(),
                ..Default::default()
            },
            |_| {},
            None,
        )
        .unwrap();
        let target_dir = dir.join("external_target");
        let sent_path = send_replay_to_target(&splice_res.output_path, &target_dir).unwrap();
        assert!(sent_path.is_file());

        let scan_spliced = scan_replay_workspace(&paths, &[prof]).unwrap();
        let gap_sess_spliced = scan_spliced
            .sessions
            .iter()
            .find(|s| s.session_id == "sess_gap")
            .unwrap();
        assert_eq!(gap_sess_spliced.status, ReplaySessionStatus::Spliced);

        // Archive then delete test
        let archived_dir = archive_raw_session(&paths, gap_sess_spliced).unwrap();
        assert!(archived_dir.join("seg_0001_main_Bot1.zip").is_file());
        assert!(!zip1.exists());
        assert!(!zip2.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_splice_preserves_flashback_050_pov_changes_action() {
        let dir = std::env::temp_dir().join(format!("mub_fb050_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let build_050_stream = |snap: &[(i32, Vec<u8>)], tick: &[(i32, Vec<u8>)]| -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&FLASHBACK_MAGIC.to_be_bytes());
            write_varint(&mut out, 3); // action_count
            write_mc_string(&mut out, "flashback:action/dummy"); // id 0
            write_mc_string(&mut out, ACTION_LEVEL_CHUNK_CACHED); // id 1
            write_mc_string(&mut out, "flashback:action/pov_changes"); // id 2 (new in 0.50.0)

            let mut snap_buf = Vec::new();
            for (id, payload) in snap {
                write_varint(&mut snap_buf, *id);
                snap_buf.extend_from_slice(&(payload.len() as i32).to_be_bytes());
                snap_buf.extend_from_slice(payload);
            }
            out.extend_from_slice(&(snap_buf.len() as i32).to_be_bytes());
            out.extend_from_slice(&snap_buf);

            for (id, payload) in tick {
                write_varint(&mut out, *id);
                out.extend_from_slice(&(payload.len() as i32).to_be_bytes());
                out.extend_from_slice(payload);
            }
            out
        };

        let pov_snap_payload_1 = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01];
        let pov_tick_payload_1 = vec![0xCA, 0xFE, 0xBA, 0xBE, 0x02];
        let pov_snap_payload_2 = vec![0x11, 0x22, 0x33, 0x44];
        let pov_tick_payload_2 = vec![0x55, 0x66, 0x77, 0x88, 0x99];

        let zip1 = dir.join("clip1_050.zip");
        write_synthetic_clip_zip(
            &zip1,
            4770,
            vec![(
                "c0.flashback".into(),
                100,
                false,
                build_050_stream(
                    &[(1, varint_bytes(0)), (2, pov_snap_payload_1.clone())],
                    &[(2, pov_tick_payload_1.clone()), (1, varint_bytes(1))],
                ),
            )],
            &[make_cache_packet("SHARED_050"), make_cache_packet("UNIQUE_A")],
            BTreeMap::new(),
            None,
        );

        let zip2 = dir.join("clip2_050.zip");
        write_synthetic_clip_zip(
            &zip2,
            4770,
            vec![(
                "c0.flashback".into(),
                120,
                false,
                build_050_stream(
                    &[(1, varint_bytes(0)), (2, pov_snap_payload_2.clone())],
                    &[(1, varint_bytes(1)), (2, pov_tick_payload_2.clone())],
                ),
            )],
            &[make_cache_packet("SHARED_050"), make_cache_packet("UNIQUE_B")],
            BTreeMap::new(),
            None,
        );

        let out_zip = dir.join("spliced_050.zip");
        let res = splice_replays(
            &[(zip1, None), (zip2, None)],
            &out_zip,
            &SpliceOptions {
                output_name: "Flashback 0.50.0 POV Test".into(),
                deduplicate_chunks: true,
                insert_handoff_markers: false,
                drop_clip_ids: Vec::new(),
                threads: 0,
            },
            |_| {},
            None,
        )
        .unwrap();

        assert_eq!(res.clip_count, 2);
        assert_eq!(res.total_chunk_packets, 4);
        assert_eq!(res.unique_chunk_packets, 3); // SHARED_050 deduplicated

        let mut archive = ZipArchive::new(File::open(&out_zip).unwrap()).unwrap();

        let mut c0_bytes = Vec::new();
        archive.by_name("c0.flashback").unwrap().read_to_end(&mut c0_bytes).unwrap();
        let (m0, a0, _, p0) = parse_flashback_stream(&c0_bytes);
        assert_eq!(m0, FLASHBACK_MAGIC);
        assert_eq!(a0[2], "flashback:action/pov_changes");
        assert_eq!(p0[1], (2, pov_snap_payload_1, true));
        assert_eq!(p0[2], (2, pov_tick_payload_1, false));

        let mut c1_bytes = Vec::new();
        archive.by_name("c1.flashback").unwrap().read_to_end(&mut c1_bytes).unwrap();
        let (m1, a1, _, p1) = parse_flashback_stream(&c1_bytes);
        assert_eq!(m1, FLASHBACK_MAGIC);
        assert_eq!(a1[2], "flashback:action/pov_changes");
        // Snapshot chunk cache packet in clip 2 was SHARED_050 -> remapped to global index 0
        let mut ptr = 0;
        assert_eq!(p1[0].0, 1);
        assert_eq!(read_varint(&p1[0].1, &mut ptr).unwrap(), 0);
        // POV changes preserved verbatim
        assert_eq!(p1[1], (2, pov_snap_payload_2, true));
        // Tick chunk cache packet in clip 2 was UNIQUE_B -> remapped to global index 2
        ptr = 0;
        assert_eq!(p1[2].0, 1);
        assert_eq!(read_varint(&p1[2].1, &mut ptr).unwrap(), 2);
        assert_eq!(p1[3], (2, pov_tick_payload_2, false));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_clip_icon_prefers_preview_png_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("mub_prev_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let zip_path = dir.join("seg_0001_main_Bot1.zip");
        write_synthetic_clip_zip(
            &zip_path,
            4770,
            vec![("c0.flashback".into(), 50, false, build_flashback_stream(&[], &[]))],
            &[],
            BTreeMap::new(),
            Some(b"ZIP_ICON_64"),
        );

        // Without sidecar .preview.png, falls back to icon.png inside zip
        assert_eq!(
            extract_clip_icon(&zip_path).as_deref(),
            Some(b"ZIP_ICON_64".as_slice())
        );

        // With sidecar .preview.png, prefers the crisp sidecar image
        let preview_path = clip_preview_path(&zip_path);
        assert_eq!(preview_path, dir.join("seg_0001_main_Bot1.preview.png"));
        std::fs::write(&preview_path, b"CRISP_PREVIEW_PNG").unwrap();
        assert_eq!(
            extract_clip_icon(&zip_path).as_deref(),
            Some(b"CRISP_PREVIEW_PNG".as_slice())
        );

        // Deleting raw session cleans up .preview.png alongside .zip and .manhattan-clip.json
        let sidecar_path = dir.join("seg_0001_main_Bot1.manhattan-clip.json");
        std::fs::write(&sidecar_path, "{}").unwrap();
        let sess = ReplaySession {
            session_id: "sess_p".into(),
            job_id: "job_p".into(),
            project_name: "Test".into(),
            dimension: "minecraft:overworld".into(),
            mc_version: "26.3".into(),
            status: ReplaySessionStatus::Ready,
            clips: vec![ReplayClip {
                clip_id: "c1".into(),
                zip_path: zip_path.clone(),
                sidecar_path: sidecar_path.clone(),
                sidecar: ClipSidecar::default(),
                file_size_bytes: 100,
                zip_exists: true,
                is_recovered: false,
            }],
            in_progress: vec![],
            gaps: vec![],
            total_duration_ms: 2500,
            total_ticks: 50,
            total_raw_bytes: 100,
            bots: vec!["Bot1".into()],
            start_utc_ms: 0,
            end_utc_ms: 2500,
            spliced_records: vec![],
            raw_dirs: vec![dir.clone()],
        };
        delete_raw_session(&sess).unwrap();
        assert!(!zip_path.exists());
        assert!(!sidecar_path.exists());
        assert!(!preview_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

}
