pub mod codec;
pub mod index;
pub mod recover;
pub mod scanner;
pub mod splice;
pub mod targets;

pub use index::{load_replay_index, record_spliced_replay, save_replay_index};
pub use recover::{clip_preview_path, extract_clip_icon, recover_orphaned_recording};
pub use scanner::scan_replay_workspace;
pub use splice::{default_splice_threads, splice_replays, splice_session};
use std::collections::BTreeMap;
use std::path::PathBuf;
pub use targets::{
    archive_raw_session, delete_raw_session, detect_modrinth_replay_targets, record_replay_export,
    resolve_replay_target_dir, resolve_spliced_replay_path, send_replay_to_target,
};

use chrono::{DateTime, Utc};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(crate) const FLASHBACK_MAGIC: i32 = -679417724; // 0xD7814F84u32 as i32
pub(crate) const CACHE_BUCKET_SIZE: usize = 10_000;
pub(crate) const GAP_THRESHOLD_MS: i64 = 3_000;
pub(crate) const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_ACTION_NAME_BYTES: usize = 1024 * 1024;

pub const MARKER_COLOR_HANDOFF: i64 = 0xC084FC;
pub const MARKER_COLOR_ROTATION: i64 = 0x38BDF8;
pub const MARKER_COLOR_KICK_RECOVERED: i64 = 0xF45B69;

pub(crate) const CLIP_SIDECAR_SUFFIX: &str = ".manhattan-clip.json";
pub(crate) const INPROGRESS_SIDECAR_SUFFIX: &str = ".inprogress.manhattan-clip.json";
pub(crate) const ACTION_LEVEL_CHUNK_CACHED: &str = "flashback:action/level_chunk_cached";

fn default_schema_version() -> u32 {
    1
}

pub(crate) fn default_slot_id() -> String {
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
pub(crate) struct ChunkMetaEntry {
    #[serde(default)]
    pub duration: u64,
    #[serde(default, rename = "forcePlaySnapshot")]
    pub force_play_snapshot: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct OrderedChunkMap(pub Vec<(String, ChunkMetaEntry)>);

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
pub(crate) struct ReplayMarkerEntry {
    #[serde(default)]
    pub colour: i64,
    #[serde(default)]
    pub description: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn is_json_null_or_empty_obj(v: &serde_json::Value) -> bool {
    v.is_null() || v.as_object().is_some_and(|m| m.is_empty())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct FlashbackMeta {
    #[serde(default)]
    pub uuid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, alias = "totalTicks")]
    pub total_ticks: u64,
    #[serde(default, alias = "dataVersion")]
    pub data_version: i64,
    #[serde(
        default,
        alias = "flashbackPid",
        skip_serializing_if = "Option::is_none"
    )]
    pub flashback_pid: Option<u64>,
    #[serde(default)]
    pub chunks: OrderedChunkMap,
    #[serde(
        default,
        rename = "markers",
        alias = "replayMarkers",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub replay_markers: BTreeMap<String, ReplayMarkerEntry>,
    #[serde(
        default,
        rename = "modVersions",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mod_versions: BTreeMap<String, String>,
    #[serde(
        default,
        rename = "customNamespacesForRegistries",
        skip_serializing_if = "is_json_null_or_empty_obj"
    )]
    pub custom_namespaces_for_registries: serde_json::Value,
    #[serde(
        default,
        rename = "distantHorizonPaths",
        skip_serializing_if = "is_json_null_or_empty_obj"
    )]
    pub distant_horizon_paths: serde_json::Value,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

// ---------------------------------------------------------------------------
// OS process check
// ---------------------------------------------------------------------------

pub fn is_pid_alive(pid: u64) -> bool {
    let Ok(pid32) = u32::try_from(pid) else {
        return false;
    };
    pid32 != 0 && crate::window::process_alive(pid32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::AppPaths;
    use crate::profile::{ModLoader, Profile, ProfileKind};
    use crate::replay::codec::{read_i32_be, read_varint, write_varint};
    use std::fs::File;
    use std::io::{BufReader, Read, Write};
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use uuid::Uuid;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipArchive, ZipWriter};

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

    type ParsedFlashbackStream = (i32, Vec<String>, i32, Vec<(i32, Vec<u8>, bool)>);

    fn parse_flashback_stream(data: &[u8]) -> ParsedFlashbackStream {
        let mut pos = 0usize;
        let magic = read_i32_be(data, &mut pos).unwrap();
        let count = read_varint(data, &mut pos).unwrap();
        let mut actions = Vec::new();
        for _ in 0..count {
            let len = read_varint(data, &mut pos).unwrap() as usize;
            let s = std::str::from_utf8(&data[pos..pos + len])
                .unwrap()
                .to_string();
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
            out.insert(f.name().unwrap().into_owned(), buf);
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
                        &[
                            (0, vec![c as u8, k as u8]),
                            (1, varint_bytes((k * 97) as i32)),
                        ],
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
                assert!(
                    fractions.windows(2).all(|w| w[1] >= w[0]),
                    "progress went backwards"
                );
                assert!(fractions.last().copied().unwrap_or(0.0) > 0.9);

                let mut entries = read_zip_entries(&out);
                let meta: serde_json::Value =
                    serde_json::from_slice(&entries.remove("metadata.json").unwrap()).unwrap();
                let mut meta = meta;
                meta.as_object_mut().unwrap().remove("uuid");
                assert_eq!(
                    entries.get("icon.png").map(|v| v.as_slice()),
                    Some(&b"ICON1"[..])
                );
                outputs.push((meta, entries, res));
            }
            let (m0, e0, r0) = &outputs[0];
            for (m, e, r) in &outputs[1..] {
                assert_eq!(
                    m0, m,
                    "metadata differs between thread counts (dedup={dedup})"
                );
                assert_eq!(e0.keys().collect::<Vec<_>>(), e.keys().collect::<Vec<_>>());
                assert!(
                    e0 == e,
                    "entry bytes differ between thread counts (dedup={dedup})"
                );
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
            &SpliceOptions {
                threads: 4,
                ..Default::default()
            },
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
            vec![(
                "c0.flashback".to_string(),
                10,
                false,
                vec![0, 1, 2, 3, 4, 5],
            )],
            &[make_cache_packet("x")],
            BTreeMap::new(),
            None,
        );
        clips.push((bad, None));
        let out = dir.join("broken.zip");
        let err = splice_replays(
            &clips,
            &out,
            &SpliceOptions {
                threads: 4,
                ..Default::default()
            },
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
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn splice_dedup_varint_snapshot_markers_and_numeric_order() {
        let dir = std::env::temp_dir().join(format!("mub_splice_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Clip 1: 11 chunks (c10 intentionally placed before c2 in metadata JSON!)
        // 10 cache packets; packet 5 = "SHARED_CHUNK_PACKET" (1-byte VarInt 5)
        let mut c1_pkts: Vec<Vec<u8>> = (0..10)
            .map(|i| make_cache_packet(&format!("c1_{i}")))
            .collect();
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
        write_synthetic_clip_zip(
            &clip1_zip,
            4770,
            c1_chunks,
            &c1_pkts,
            c1_markers,
            Some(b"PNGDATA"),
        );

        // Clip 2: 250 packets -> old idx 5 ("CLIP2_P5") remaps to 1-byte->2-byte boundary (>= 128)!
        // Packet 200 duplicates "SHARED_CHUNK_PACKET" from Clip 1!
        let mut c2_pkts: Vec<Vec<u8>> = (0..250)
            .map(|i| make_cache_packet(&format!("c2_{i}")))
            .collect();
        c2_pkts[200] = make_cache_packet("SHARED_CHUNK_PACKET");
        let c2_stream = build_flashback_stream(
            &[
                (0, vec![0x10]),
                (1, varint_bytes(5)),
                (1, varint_bytes(200)),
            ],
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
        let c3_stream =
            build_flashback_stream(&[(1, varint_bytes(10_005))], &[(1, varint_bytes(5))]);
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
        let c4_pkts = (0..10)
            .map(|i| make_cache_packet(&format!("c4_{i}")))
            .collect::<Vec<_>>();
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
        assert_eq!(
            extract_clip_icon(&out_zip).as_deref(),
            Some(b"PNGDATA".as_slice())
        );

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
        archive
            .by_name("c10.flashback")
            .unwrap()
            .read_to_end(&mut c10_bytes)
            .unwrap();
        let (_, _, _, c10_parsed) = parse_flashback_stream(&c10_bytes);
        assert_eq!(c10_parsed[0].1, vec![0xAA]);

        // Verify Clip 2 chunk (output c11.flashback):
        // Old idx 5 (1 byte) -> new idx 15 (1 byte) or >= 128? Wait: Clip 1 had 10 packets, so Clip 2's idx 5 -> 15 (1 byte)!
        // Let's check Clip 3 chunk (output c12.flashback) and Clip 4 chunk (output c13.flashback):
        // Clip 3 had 259 preceding packets -> old idx 5 -> 264 (2-byte VarInt!)
        let mut c12_bytes = Vec::new();
        archive
            .by_name("c12.flashback")
            .unwrap()
            .read_to_end(&mut c12_bytes)
            .unwrap();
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
        archive
            .by_name("c13.flashback")
            .unwrap()
            .read_to_end(&mut c13_bytes)
            .unwrap();
        let (_, _, snap4, c13_parsed) = parse_flashback_stream(&c13_bytes);
        let mut p = 0;
        let remapped_c4_p5 = read_varint(&c13_parsed[1].1, &mut p).unwrap();
        assert!(
            remapped_c4_p5 >= 16384,
            "expected 3-byte VarInt >= 16384, got {remapped_c4_p5}"
        );
        assert_eq!(c13_parsed[1].1.len(), 3);
        assert!(c13_parsed[1].2);
        // Snapshot size must match action 0 (1 + 4 + 1 = 6) + action 1 (1 + 4 + 3 = 8) = 14 bytes!
        assert_eq!(snap4, 14);

        // Verify markers: shifted (50, 1125) + 3 boundary markers (1100 rotation, 1600 handoff, 1900 kick)
        assert_eq!(out_meta.replay_markers["50"].description, "Clip1 Marker");
        assert_eq!(
            out_meta.replay_markers["1100"].colour,
            MARKER_COLOR_ROTATION
        );
        assert_eq!(out_meta.replay_markers["1125"].description, "Clip2 Marker");
        assert_eq!(out_meta.replay_markers["1600"].colour, MARKER_COLOR_HANDOFF);
        assert_eq!(
            out_meta.replay_markers["1900"].colour,
            MARKER_COLOR_KICK_RECOVERED
        );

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
            vec![(
                "c0.flashback".to_string(),
                10,
                false,
                build_flashback_stream(&[], &[]),
            )],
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

        let scan = scan_replay_workspace(&paths, std::slice::from_ref(&prof)).unwrap();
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

        let prof = Profile::new(
            "PlayerView",
            ProfileKind::Player,
            "26.3",
            ModLoader::Vanilla,
        );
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
            vec![(
                "c0.flashback".to_string(),
                100,
                false,
                build_flashback_stream(&[], &[]),
            )],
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
            vec![(
                "c0.flashback".to_string(),
                150,
                false,
                build_flashback_stream(&[], &[]),
            )],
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

        let scan = scan_replay_workspace(&paths, std::slice::from_ref(&prof)).unwrap();
        assert_eq!(scan.sessions.len(), 2);

        let live_sess = scan
            .sessions
            .iter()
            .find(|s| s.session_id == "sess_live")
            .unwrap();
        assert_eq!(live_sess.status, ReplaySessionStatus::Live);
        assert!(delete_raw_session(live_sess).is_err());
        assert!(archive_raw_session(&paths, live_sess).is_err());

        let gap_sess = scan
            .sessions
            .iter()
            .find(|s| s.session_id == "sess_gap")
            .unwrap();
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
            &[
                make_cache_packet("SHARED_050"),
                make_cache_packet("UNIQUE_A"),
            ],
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
            &[
                make_cache_packet("SHARED_050"),
                make_cache_packet("UNIQUE_B"),
            ],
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
        archive
            .by_name("c0.flashback")
            .unwrap()
            .read_to_end(&mut c0_bytes)
            .unwrap();
        let (m0, a0, _, p0) = parse_flashback_stream(&c0_bytes);
        assert_eq!(m0, FLASHBACK_MAGIC);
        assert_eq!(a0[2], "flashback:action/pov_changes");
        assert_eq!(p0[1], (2, pov_snap_payload_1, true));
        assert_eq!(p0[2], (2, pov_tick_payload_1, false));

        let mut c1_bytes = Vec::new();
        archive
            .by_name("c1.flashback")
            .unwrap()
            .read_to_end(&mut c1_bytes)
            .unwrap();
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
            vec![(
                "c0.flashback".into(),
                50,
                false,
                build_flashback_stream(&[], &[]),
            )],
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
