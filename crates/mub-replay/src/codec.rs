use std::collections::{BTreeMap, HashMap};

use mub_base::error::{MubError, Result};

use super::{
    ACTION_LEVEL_CHUNK_CACHED, ChunkMetaEntry, ClipSidecar, FLASHBACK_MAGIC, MARKER_COLOR_HANDOFF,
    MARKER_COLOR_KICK_RECOVERED, MARKER_COLOR_ROTATION, MAX_ACTION_NAME_BYTES, ReplayMarkerEntry,
};
pub(crate) fn rewrite_flashback_stream(input: &[u8], remap: &HashMap<u32, u32>) -> Result<Vec<u8>> {
    if input.len() < 4 {
        return Err(MubError::Replay(
            "Flashback chunk too short (< 4 bytes)".into(),
        ));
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
            .ok_or_else(|| {
                MubError::Replay("Truncated action payload in Flashback stream".into())
            })?;

        if action_id == cached_id {
            let mut sub_pos = pos;
            let old_cache_idx_signed = read_varint(&input[..payload_end], &mut sub_pos)?;
            let old_cache_idx = u32::try_from(old_cache_idx_signed).map_err(|_| {
                MubError::Replay(format!(
                    "Negative chunk cache index: {old_cache_idx_signed}"
                ))
            })?;
            let new_cache_idx = remap.get(&old_cache_idx).copied().ok_or_else(|| {
                MubError::Replay(format!("Unmapped level_chunk_cached index {old_cache_idx}"))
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

pub(crate) fn read_i32_be(data: &[u8], pos: &mut usize) -> Result<i32> {
    if *pos + 4 > data.len() {
        return Err(MubError::Replay("Unexpected EOF reading i32_be".into()));
    }
    let val = i32::from_be_bytes([data[*pos], data[*pos + 1], data[*pos + 2], data[*pos + 3]]);
    *pos += 4;
    Ok(val)
}

pub(crate) fn read_varint(data: &[u8], pos: &mut usize) -> Result<i32> {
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

pub(crate) fn write_varint(out: &mut Vec<u8>, value: i32) {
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

pub(crate) fn parse_chunk_index(name: &str) -> Option<u64> {
    name.strip_prefix('c')
        .and_then(|s| s.strip_suffix(".flashback"))
        .and_then(|n| n.parse::<u64>().ok())
}

pub(crate) fn sort_chunk_entries(entries: &mut [(String, ChunkMetaEntry)]) {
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

pub(crate) fn build_boundary_marker(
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

    let is_rotation =
        prev_end.eq_ignore_ascii_case("rotation") || curr_start.eq_ignore_ascii_case("rotation");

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

pub(crate) fn insert_marker_unique(
    markers: &mut BTreeMap<String, ReplayMarkerEntry>,
    mut tick: u64,
    entry: ReplayMarkerEntry,
) {
    while markers.contains_key(&tick.to_string()) {
        tick = tick.saturating_add(1);
    }
    markers.insert(tick.to_string(), entry);
}

pub(crate) fn union_json_value(dst: &mut serde_json::Value, src: &serde_json::Value) {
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
