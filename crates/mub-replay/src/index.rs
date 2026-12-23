use chrono::Utc;
use uuid::Uuid;

use mub_base::error::Result;
use mub_base::fs_util;
use mub_base::paths::AppPaths;

use super::{ReplayIndex, SpliceResult, SplicedReplayRecord};

pub fn load_replay_index(paths: &AppPaths) -> Result<ReplayIndex> {
    let file = paths.replays_index_file();
    if !file.exists() {
        return Ok(ReplayIndex::default());
    }
    let raw = std::fs::read_to_string(&file)?;
    Ok(serde_json::from_str(&raw)?)
}

pub fn save_replay_index(paths: &AppPaths, index: &ReplayIndex) -> Result<()> {
    fs_util::atomic_write_json(&paths.replays_index_file(), index)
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
    index
        .spliced
        .retain(|r| r.output_path != record.output_path);
    index.spliced.push(record.clone());
    save_replay_index(paths, &index)?;
    Ok(record)
}

// ---------------------------------------------------------------------------
// Workspace scanner
// ---------------------------------------------------------------------------
