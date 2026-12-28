//! Fleet v5 wire protocol constants, `packet_chunk` framing/reassembly, and typed message envelopes.

use crate::project::SectionSpec;
use crate::protection::Protection;
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::time::{Duration, Instant};

pub const PROTOCOL_VERSION: i32 = 5;
pub const RELEASE: &str = "3.0.0/1.0.0";
pub const POLICY: &str = "bounded-work-v1";
pub const SCHEMA: &str = "fleet-v5:hello,heartbeat,claim_work,chunk_report,chest_report,chest_lock,sleep_status,submit_job,job_control,worker_control,path_intent,hazard_report,stock_report,reserve_items,recording_status,road_edit,road_report,packet_chunk|welcome,fleet_snapshot,work_lease,report_ack,sleep_order,chest_sync,chest_lock_reply,worker_command,job_ack,error,peer_paths,hazard_sync,stock_sync,reserve_reply,recording_order,road_sync,failure_log,packet_chunk";
pub const CHANNEL: &str = "manhattan_fleet:msg";
pub const MSG_HELLO: &str = "hello";
pub const MSG_WELCOME: &str = "welcome";
/// Tells the server that nobody watches this client's screen (see FleetWire.java).
pub const CLIENT_ENGINE: &str = "engine";
pub const PACKET_CHUNK: &str = "packet_chunk";

pub const MAX_SINGLE_PACKET_BYTES: usize = 24 * 1024;
pub const CHUNK_DATA_CHARS: usize = 20 * 1024;
pub const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CHUNKS_PER_TRANSFER: usize = 2048;
pub const CHUNK_TTL: Duration = Duration::from_secs(60);

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    ensure!(bytes.len().is_multiple_of(4), "invalid base64 length");
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, quad) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &c) in quad.iter().enumerate() {
            if c == b'=' {
                ensure!(is_last && i >= 2, "unexpected base64 padding");
                pad += 1;
            } else {
                ensure!(pad == 0, "non-trailing base64 padding");
                vals[i] = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => bail!("invalid base64 byte {c}"),
                };
            }
        }
        let n = (u32::from(vals[0]) << 18)
            | (u32::from(vals[1]) << 12)
            | (u32::from(vals[2]) << 6)
            | u32::from(vals[3]);
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad == 0 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

pub fn gzip(raw: &[u8]) -> Result<Vec<u8>> {
    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(raw)?;
    Ok(gz.finish()?)
}

pub fn gunzip(compressed: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    if compressed.is_empty() {
        return Ok(Vec::new());
    }
    let limit = max_bytes.max(1);
    let mut out = Vec::new();
    let mut reader = GzDecoder::new(compressed).take(limit as u64 + 1);
    reader.read_to_end(&mut out)?;
    ensure!(
        out.len() <= limit,
        "Decompressed fleet payload exceeds limit of {limit} bytes"
    );
    Ok(out)
}

/// Frames a JSON envelope for `manhattan_fleet:msg`, gzipping + splitting into `packet_chunk`
/// frames when larger than `MAX_SINGLE_PACKET_BYTES`.
pub fn frame_for_wire(envelope_json: &str) -> Result<Vec<String>> {
    if envelope_json.len() <= MAX_SINGLE_PACKET_BYTES {
        return Ok(vec![envelope_json.to_owned()]);
    }
    let encoded = base64_encode(&gzip(envelope_json.as_bytes())?);
    let transfer_id: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(12)
        .collect();
    let total = encoded.len().div_ceil(CHUNK_DATA_CHARS).max(1);
    ensure!(
        total <= MAX_CHUNKS_PER_TRANSFER,
        "Fleet envelope too large ({total} chunks)"
    );
    let mut frames = Vec::with_capacity(total);
    for (i, slice) in encoded.as_bytes().chunks(CHUNK_DATA_CHARS).enumerate() {
        let slice_str = std::str::from_utf8(slice)?;
        frames.push(
            json!({
                "v": PROTOCOL_VERSION,
                "type": PACKET_CHUNK,
                "body": {
                    "id": transfer_id,
                    "i": i,
                    "n": total,
                    "gz": true,
                    "d": slice_str,
                }
            })
            .to_string(),
        );
    }
    Ok(frames)
}

struct PendingTransfer {
    created_at: Instant,
    gzipped: bool,
    parts: Vec<Option<String>>,
    received: usize,
}

#[derive(Default)]
pub struct PacketReassembler {
    transfers: HashMap<String, PendingTransfer>,
}

impl PacketReassembler {
    pub fn accept_value(&mut self, sender_key: &str, body: &Value) -> Result<Option<String>> {
        let transfer_id = body["id"].as_str().unwrap_or("");
        let index = body["i"].as_i64().unwrap_or(-1);
        let total = body["n"].as_i64().unwrap_or(0);
        let gzipped = body["gz"].as_bool().unwrap_or(true);
        let data = body["d"].as_str();
        self.accept(sender_key, transfer_id, index, total, gzipped, data)
    }

    pub fn accept(
        &mut self,
        sender_key: &str,
        transfer_id: &str,
        index: i64,
        total: i64,
        gzipped: bool,
        data: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(data) = data else { return Ok(None) };
        if transfer_id.trim().is_empty()
            || total < 1
            || total as usize > MAX_CHUNKS_PER_TRANSFER
            || index < 0
            || index >= total
        {
            return Ok(None);
        }
        let now = Instant::now();
        self.transfers
            .retain(|_, p| now.saturating_duration_since(p.created_at) <= CHUNK_TTL);

        let key = format!("{sender_key}|{transfer_id}");
        let total_usize = total as usize;
        let idx_usize = index as usize;
        let entry = self
            .transfers
            .entry(key.clone())
            .or_insert_with(|| PendingTransfer {
                created_at: now,
                gzipped,
                parts: vec![None; total_usize],
                received: 0,
            });
        if entry.parts.len() != total_usize {
            return Ok(None);
        }
        if entry.parts[idx_usize].is_none() {
            entry.parts[idx_usize] = Some(data.to_owned());
            entry.received += 1;
        }
        if entry.received < entry.parts.len() {
            return Ok(None);
        }
        let finished = self.transfers.remove(&key).context("missing transfer")?;
        let mut joined = String::new();
        for p in finished.parts {
            joined.push_str(&p.unwrap_or_default());
        }
        if !finished.gzipped {
            return Ok(Some(joined));
        }
        let compressed = base64_decode(&joined)?;
        let raw = gunzip(&compressed, MAX_DECOMPRESSED_BYTES)?;
        Ok(Some(String::from_utf8(raw)?))
    }

    pub fn clear_all(&mut self) {
        self.transfers.clear();
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkGrant {
    #[serde(default)]
    pub idle: bool,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub project_hash: Option<String>,
    #[serde(default)]
    pub project_json: Option<String>,
    #[serde(default)]
    pub chunk_key: Option<String>,
    #[serde(default)]
    pub cx: i32,
    #[serde(default)]
    pub cz: i32,
    #[serde(default)]
    pub lease_expires_at_ms: i64,
    #[serde(default)]
    pub lease_epoch: i64,
    #[serde(default)]
    pub claim_id: Option<String>,
    #[serde(default)]
    pub done_chunk_keys: Vec<String>,
    /// Only with a section of a tunnel.
    #[serde(default)]
    pub tunnel: Option<TunnelGrant>,
}

/// A section of a tunnel: the bot digs nothing but `boxes` and what lies in the open part.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TunnelGrant {
    /// false: dig the boxes; true: close the holes, clear what is left, set the torches.
    pub finish: bool,
    pub boxes: Vec<[i32; 6]>,
    pub open: Vec<[i32; 6]>,
    /// Ways in: the opening's cell, then the cell to go to in the tunnel.
    pub ways: Vec<[i32; 6]>,
    /// Every opening of the tunnel, also those that do not lead to the section: the way out from another part of it.
    pub exits: Vec<[i32; 3]>,
    pub seal: Vec<[i32; 3]>,
    pub torches: Vec<[i32; 3]>,
    /// Only in a strip mine: ores to take once a face of one is uncovered, and the way in, from the entrance on.
    pub ores: Vec<String>,
    pub route: Vec<[i32; 3]>,
}

/// Whether this Engine takes sections of tunnels (MANHATTAN_NO_TUNNEL=1: as one from before they were known).
pub fn knows_tunnels() -> bool {
    std::env::var("MANHATTAN_NO_TUNNEL").map_or(true, |v| v != "1")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WelcomeBody {
    #[serde(default)]
    pub locks: Protection,
    #[serde(default)]
    pub pending: bool,
    #[serde(default)]
    pub protocol_version: i32,
    #[serde(default)]
    pub schema: String,
    #[serde(default)]
    pub release: String,
    #[serde(default)]
    pub policy: String,
    #[serde(default)]
    pub world_id: String,
    #[serde(default)]
    pub snapshot: Value,
}

impl WelcomeBody {
    pub fn is_compatible(&self) -> bool {
        self.schema == SCHEMA && self.release == RELEASE && self.policy == POLICY
    }
}

pub fn hello_msg(mode: &str, tags: &[String]) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": MSG_HELLO,
        "body": {
            "mode": mode,
            "tags": tags,
            "client": CLIENT_ENGINE,
            "schema": SCHEMA,
            "release": RELEASE,
            "policy": POLICY,
            "tunnels": knows_tunnels(),
            "stripMines": knows_tunnels(),
        }
    })
}

pub fn phase_ack_msg(revision: i64) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "phase_ack",
        "body": { "revision": revision }
    })
}

pub fn claim_work_msg(claim_id: &str, known_project_hash: Option<&str>) -> Value {
    let mut body = json!({ "claimId": claim_id });
    if let Some(hash) = known_project_hash {
        body["knownProjectHash"] = json!(hash);
    }
    json!({
        "v": PROTOCOL_VERSION,
        "type": "claim_work",
        "body": body
    })
}

#[allow(clippy::too_many_arguments)]
pub fn heartbeat_msg(
    health: f32,
    food: i32,
    free_slots: i32,
    in_danger: bool,
    active_job_id: Option<&str>,
    active_chunk_key: Option<&str>,
    phase: &str,
    lease_epoch: i64,
    step: &str,
) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "type": "heartbeat",
        "body": {
            "health": health,
            "food": food,
            "freeSlots": free_slots,
            "inDanger": in_danger,
            "activeJobId": active_job_id,
            "activeChunkKey": active_chunk_key,
            "phase": phase,
            "alertSummary": "",
            "leaseEpoch": lease_epoch,
            "step": step,
        }
    })
}

#[allow(clippy::too_many_arguments)]
pub fn chunk_report_msg(
    msg_id: &str,
    job_id: &str,
    chunk_key: &str,
    outcome: &str,
    reason: &str,
    lease_epoch: i64,
    want_next: bool,
    claim_id: Option<&str>,
    known_project_hash: Option<&str>,
) -> Value {
    let mut body = json!({
        "msgId": msg_id,
        "jobId": job_id,
        "chunkKey": chunk_key,
        "outcome": outcome,
        "reason": reason,
        "leaseEpoch": lease_epoch,
        "wantNext": want_next,
    });
    if let Some(cid) = claim_id {
        body["claimId"] = json!(cid);
    }
    if let Some(hash) = known_project_hash {
        body["knownProjectHash"] = json!(hash);
    }
    json!({
        "v": PROTOCOL_VERSION,
        "type": "chunk_report",
        "body": body
    })
}

pub fn submit_job_msg(
    project: &Value,
    dimension: &str,
    max_bots: u32,
    sections: &[SectionSpec],
) -> Value {
    let chunks: Vec<Value> = sections.iter().map(SectionSpec::to_wire_json).collect();
    json!({
        "v": PROTOCOL_VERSION,
        "type": "submit_job",
        "body": {
            "projectId": project["id"],
            "projectName": project["name"],
            "projectJson": project.to_string(),
            "dimension": dimension,
            "assignment": {
                "mode": "AUTO_POOL",
                "maxBots": max_bots,
            },
            "chunks": chunks,
            "bedPool": [],
            "submitId": uuid::Uuid::new_v4().to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_vectors() {
        for (raw, enc) in [
            (b"".as_slice(), ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(raw), enc);
            assert_eq!(base64_decode(enc).unwrap(), raw);
        }
    }

    #[test]
    fn hello_says_it_is_an_engine() {
        assert_eq!(hello_msg("WORKER", &[])["body"]["client"], "engine");
    }

    #[test]
    fn packet_chunk_roundtrip_out_of_order() {
        let small = r#"{"v":5,"type":"ping","body":{}}"#;
        assert_eq!(frame_for_wire(small).unwrap(), vec![small]);

        let mut state = 0x1234_5678u32;
        let noisy: String = (0..40_000)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (b'A' + ((state >> 24) % 26) as u8) as char
            })
            .collect();
        let big_noisy = json!({"v": 5, "type": "submit_job", "body": {"blob": noisy}}).to_string();
        let frames = frame_for_wire(&big_noisy).unwrap();
        assert!(frames.len() >= 2);

        let mut reassembler = PacketReassembler::default();
        let mut out = None;
        for f in frames.iter().rev() {
            let v: Value = serde_json::from_str(f).unwrap();
            assert_eq!(v["type"], PACKET_CHUNK);
            out = reassembler.accept_value("server", &v["body"]).unwrap();
        }
        assert_eq!(out.unwrap(), big_noisy);
    }

    #[test]
    fn gunzip_enforces_limit() {
        let gz = gzip(&vec![b'a'; 1024]).unwrap();
        assert!(gunzip(&gz, 512).is_err());
        assert_eq!(gunzip(&gz, 1024).unwrap().len(), 1024);
    }
}
