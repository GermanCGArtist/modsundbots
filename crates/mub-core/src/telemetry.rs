use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;
use crate::sidecar::{INPROGRESS_SIDECAR_SUFFIX, InProgressSidecar};

/// High-level bot activity inferred from Minecraft logs or telemetry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotActivity {
    Starting,
    Connecting(Option<String>),
    InGame,
    Disconnected(Option<String>),
    Stopping,
}

/// Summary of recent log output for an instance tile / overview.
#[derive(Debug, Clone, Default)]
pub struct LogSummary {
    pub activity: Option<BotActivity>,
    pub connected_server: Option<String>,
    pub errors: usize,
    pub warnings: usize,
    pub last_line: Option<String>,
    pub last_issue: Option<String>,
    pub recent_lines: Vec<String>,
}

/// 3D world position (+ optional yaw in degrees) of a bot.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BotPosition {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    #[serde(default)]
    pub yaw: Option<f32>,
}

/// Where live bot telemetry originated from (ordered highest to lowest fidelity).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetrySource {
    JsonSidecar,
    ReplaySidecar,
    LogHeuristic,
}

impl TelemetrySource {
    pub fn label(self) -> &'static str {
        match self {
            Self::JsonSidecar => "telemetry.json",
            Self::ReplaySidecar => "replay sidecar",
            Self::LogHeuristic => "logs",
        }
    }
}

/// JSON file contract (`instances/<profile_id>/mub-telemetry.json`) that bot mods
/// (`manhattan`, `vitruvius`, `heavymatica`, etc.) may write atomically.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotTelemetryFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub updated_at_ms: Option<i64>,
    #[serde(default)]
    pub dimension: Option<String>,
    #[serde(default)]
    pub position: Option<BotPosition>,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub target: Option<[f64; 3]>,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub project_name: Option<String>,
}

fn default_schema_version() -> u32 {
    1
}

/// Merged live bot telemetry used by Bot Wall tiles, the 2D Fleet Map, and MCP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotTelemetry {
    pub position: Option<BotPosition>,
    pub dimension: Option<String>,
    pub objective: Option<String>,
    pub phase: Option<String>,
    pub progress: Option<f32>,
    pub target: Option<[f64; 3]>,
    pub job_id: Option<String>,
    pub project_name: Option<String>,
    pub source: TelemetrySource,
    pub updated_at_ms: Option<i64>,
}

/// Canonical path to a profile's optional live telemetry JSON file.
pub fn telemetry_file_path(paths: &AppPaths, profile_id: &str) -> PathBuf {
    paths.instance_dir(profile_id).join("mub-telemetry.json")
}

/// Read `mub-telemetry.json` if present and newer than `max_age_secs` (0 = no age limit).
pub fn read_telemetry_file(
    paths: &AppPaths,
    profile_id: &str,
    max_age_secs: u64,
) -> Option<BotTelemetryFile> {
    let path = telemetry_file_path(paths, profile_id);
    let meta = std::fs::metadata(&path).ok()?;
    if max_age_secs > 0
        && let Ok(modified) = meta.modified()
        && let Ok(age) = SystemTime::now().duration_since(modified)
        && age.as_secs() > max_age_secs
    {
        return None;
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: BotTelemetryFile = serde_json::from_str(&raw).ok()?;
    if max_age_secs > 0
        && let Some(ts_ms) = parsed.updated_at_ms
        && let Ok(now_ms) = SystemTime::now().duration_since(UNIX_EPOCH)
    {
        let age_ms = (now_ms.as_millis() as i64).saturating_sub(ts_ms);
        if age_ms > (max_age_secs as i64) * 1000 {
            return None;
        }
    }
    Some(parsed)
}

/// Read the newest active `.inprogress.manhattan-clip.json` sidecar matching `profile_id`.
pub fn read_inprogress_replay_sidecar(
    paths: &AppPaths,
    profile_id: &str,
) -> Option<InProgressSidecar> {
    let raw_dir = paths.replays_raw_dir();
    if !raw_dir.is_dir() {
        return None;
    }
    let mut best: Option<(SystemTime, InProgressSidecar)> = None;
    scan_inprogress_sidecars(&raw_dir, profile_id, 2, &mut best);
    best.map(|(_, s)| s)
}

/// Scan `replays/raw/` once and return the newest `.inprogress.manhattan-clip.json` sidecar
/// keyed by `profile_id`.
pub fn read_all_inprogress_replay_sidecars(paths: &AppPaths) -> HashMap<String, InProgressSidecar> {
    let mut out = HashMap::new();
    let raw_dir = paths.replays_raw_dir();
    if !raw_dir.is_dir() {
        return out;
    }
    let mut best: HashMap<String, (SystemTime, InProgressSidecar)> = HashMap::new();
    scan_all_inprogress_sidecars(&raw_dir, 2, &mut best);
    for (pid, (_, sidecar)) in best {
        out.insert(pid, sidecar);
    }
    out
}

fn scan_all_inprogress_sidecars(
    dir: &Path,
    depth: usize,
    best: &mut HashMap<String, (SystemTime, InProgressSidecar)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let p = entry.path();
        if ft.is_dir() {
            if depth > 0 {
                scan_all_inprogress_sidecars(&p, depth - 1, best);
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(INPROGRESS_SIDECAR_SUFFIX) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(sidecar) = serde_json::from_str::<InProgressSidecar>(&raw) else {
            continue;
        };
        let Some(pid) = sidecar.profile_id.clone().filter(|s| !s.is_empty()) else {
            continue;
        };
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        let replace = best.get(&pid).is_none_or(|(prev, _)| mtime > *prev);
        if replace {
            best.insert(pid, (mtime, sidecar));
        }
    }
}

fn scan_inprogress_sidecars(
    dir: &Path,
    profile_id: &str,
    depth: usize,
    best: &mut Option<(SystemTime, InProgressSidecar)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let p = entry.path();
        if ft.is_dir() {
            if depth > 0 {
                scan_inprogress_sidecars(&p, profile_id, depth - 1, best);
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(INPROGRESS_SIDECAR_SUFFIX) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(sidecar) = serde_json::from_str::<InProgressSidecar>(&raw) else {
            continue;
        };
        if sidecar.profile_id.as_deref() != Some(profile_id) {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(UNIX_EPOCH);
        if best.as_ref().is_none_or(|(prev, _)| mtime > *prev) {
            *best = Some((mtime, sidecar));
        }
    }
}

pub fn is_error_line(line: &str) -> bool {
    line.contains("/ERROR]")
        || line.contains("/FATAL]")
        || line.contains("Exception:")
        || line.contains("Caused by:")
        || line.starts_with("[MUB] Launch failed")
}

pub fn is_warn_line(line: &str) -> bool {
    line.contains("/WARN]")
}

/// Strip standard Minecraft log4j prefix `[HH:MM:SS] [Thread/LEVEL]: ` for compact display.
pub fn clean_log_line(line: &str) -> String {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((_, after_ts)) = rest.split_once("] [")
        && let Some((_, msg)) = after_ts.split_once("]: ")
    {
        return msg.trim().to_string();
    }
    if let Some(msg) = trimmed.strip_prefix("[MUB] ") {
        return msg.trim().to_string();
    }
    trimmed.to_string()
}

/// Extract server address from standard Minecraft `Connecting to host, port` log lines.
pub fn parse_connecting_server(msg: &str) -> Option<String> {
    let idx = msg.find("Connecting to ")?;
    let rest = &msg[idx + "Connecting to ".len()..];
    let (host, port_part) = rest.split_once(',')?;
    let host = host.trim().trim_end_matches('.');
    let port = port_part
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    if host.is_empty() {
        return None;
    }
    if port.is_empty() || port == "25565" {
        Some(host.to_string())
    } else {
        Some(format!("{host}:{port}"))
    }
}

/// Parse standard Minecraft activity, error/warning counts, plus best-effort objective and
/// coordinate telemetry from bot log lines.
pub fn extract_log_telemetry(logs: &VecDeque<String>) -> (LogSummary, Option<BotTelemetry>) {
    let mut summary = LogSummary::default();
    let mut pos: Option<BotPosition> = None;
    let mut dimension: Option<String> = None;
    let mut objective: Option<String> = None;
    let mut progress: Option<f32> = None;

    for raw in logs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = clean_log_line(trimmed);
        let lower = cleaned.to_ascii_lowercase();

        if is_error_line(trimmed) {
            summary.errors += 1;
            summary.last_issue = Some(cleaned.clone());
        } else if is_warn_line(trimmed) {
            summary.warnings += 1;
        }

        if let Some(srv) = parse_connecting_server(&cleaned) {
            summary.connected_server = Some(srv.clone());
            summary.activity = Some(BotActivity::Connecting(Some(srv)));
        } else if lower.contains("failed to connect to the server")
            || lower.contains("connection lost")
            || lower.contains("lost connection")
            || lower.contains("disconnected")
            || lower.contains("kicked")
            || lower.contains("internal exception:")
            || lower.contains("timed out")
        {
            summary.activity = Some(BotActivity::Disconnected(Some(cleaned.clone())));
            summary.last_issue = Some(cleaned.clone());
        } else if lower.contains("stopping!") {
            summary.activity = Some(BotActivity::Stopping);
        } else if lower.contains("joined the game")
            || lower.contains("joined game")
            || (lower.contains("loaded ") && lower.contains("advancements"))
            || lower.contains("[chat]")
            || lower.contains("logged in with entity id")
        {
            summary.activity = Some(BotActivity::InGame);
        } else if summary.activity.is_none()
            && (lower.contains("sound engine started") || lower.contains("created: "))
        {
            summary.activity = Some(BotActivity::Starting);
        }

        if let Some(parsed_pos) = parse_coords_from_line(&cleaned) {
            pos = Some(parsed_pos);
        }
        if let Some(dim) = parse_dimension_from_line(&lower) {
            dimension = Some(dim);
        }
        if let Some((obj, prog)) = parse_objective_from_line(&cleaned) {
            objective = Some(obj);
            if prog.is_some() {
                progress = prog;
            }
        }

        summary.last_line = Some(cleaned);
    }

    let tail_start = logs.len().saturating_sub(8);
    summary.recent_lines = logs
        .iter()
        .skip(tail_start)
        .map(|l| clean_log_line(l))
        .filter(|l| !l.is_empty())
        .collect();

    let telemetry = if pos.is_some() || objective.is_some() || dimension.is_some() {
        Some(BotTelemetry {
            position: pos,
            dimension,
            objective,
            phase: None,
            progress,
            target: None,
            job_id: None,
            project_name: None,
            source: TelemetrySource::LogHeuristic,
            updated_at_ms: None,
        })
    } else {
        None
    };

    (summary, telemetry)
}

/// Merge already-parsed telemetry inputs using Priority 1 (`mub-telemetry.json`), Priority 2
/// (`.inprogress.manhattan-clip.json`), and Priority 3 (log heuristics), performing zero disk I/O.
pub fn merge_bot_telemetry(
    log_tel: Option<BotTelemetry>,
    json_tel: Option<BotTelemetryFile>,
    replay_sidecar: Option<InProgressSidecar>,
) -> Option<BotTelemetry> {
    if json_tel.is_none() && replay_sidecar.is_none() {
        return log_tel;
    }

    let mut merged = log_tel.unwrap_or(BotTelemetry {
        position: None,
        dimension: None,
        objective: None,
        phase: None,
        progress: None,
        target: None,
        job_id: None,
        project_name: None,
        source: TelemetrySource::LogHeuristic,
        updated_at_ms: None,
    });

    if let Some(sc) = replay_sidecar {
        merged.source = TelemetrySource::ReplaySidecar;
        if !sc.dimension.is_empty() {
            merged.dimension = Some(sc.dimension);
        }
        if !sc.job_id.is_empty() {
            merged.job_id = Some(sc.job_id);
        }
        if !sc.project_name.is_empty() {
            let proj = sc.project_name.clone();
            merged.project_name = Some(proj.clone());
            if merged.objective.is_none() {
                merged.objective = Some(format!("Recording: {proj}"));
            }
        }
    }

    if let Some(jf) = json_tel {
        merged.source = TelemetrySource::JsonSidecar;
        if jf.position.is_some() {
            merged.position = jf.position;
        }
        if jf.dimension.is_some() {
            merged.dimension = jf.dimension;
        }
        if jf.objective.is_some() {
            merged.objective = jf.objective;
        }
        if jf.phase.is_some() {
            merged.phase = jf.phase;
        }
        if jf.progress.is_some() {
            merged.progress = jf.progress.map(|p| p.clamp(0.0, 1.0));
        }
        if jf.target.is_some() {
            merged.target = jf.target;
        }
        if jf.job_id.is_some() {
            merged.job_id = jf.job_id;
        }
        if jf.project_name.is_some() {
            merged.project_name = jf.project_name;
        }
        if jf.updated_at_ms.is_some() {
            merged.updated_at_ms = jf.updated_at_ms;
        }
    }

    Some(merged)
}

/// Resolve full Bot Wall telemetry using Priority 1 (`mub-telemetry.json`), Priority 2
/// (`.inprogress.manhattan-clip.json`), and Priority 3 (log heuristics).
pub fn resolve_bot_telemetry(
    paths: &AppPaths,
    profile_id: &str,
    logs: &VecDeque<String>,
) -> (LogSummary, Option<BotTelemetry>) {
    let (summary, log_tel) = extract_log_telemetry(logs);
    let json_tel = read_telemetry_file(paths, profile_id, 60);
    let replay_sidecar = read_inprogress_replay_sidecar(paths, profile_id);
    let merged = merge_bot_telemetry(log_tel, json_tel, replay_sidecar);
    (summary, merged)
}

fn parse_dimension_from_line(lower: &str) -> Option<String> {
    if lower.contains("minecraft:the_nether") || lower.contains("the_nether") {
        Some("minecraft:the_nether".to_string())
    } else if lower.contains("minecraft:the_end") || lower.contains("the_end") {
        Some("minecraft:the_end".to_string())
    } else if lower.contains("minecraft:overworld") {
        Some("minecraft:overworld".to_string())
    } else {
        None
    }
}

fn parse_objective_from_line(msg: &str) -> Option<(String, Option<f32>)> {
    let lower = msg.to_ascii_lowercase();
    let prefixes = [
        "[manhattan]",
        "[vitruvius]",
        "[heavymatica]",
        "[baritone]",
        "objective:",
        "task:",
        "goal:",
    ];
    let matched_prefix = prefixes.iter().any(|p| lower.contains(p))
        || lower.starts_with("building ")
        || lower.starts_with("working on ")
        || lower.starts_with("moving to ")
        || lower.starts_with("pathing to ");

    if !matched_prefix {
        return None;
    }

    let mut clean = msg.trim();
    for tag in [
        "[Manhattan]",
        "[manhattan]",
        "[Vitruvius]",
        "[vitruvius]",
        "[Heavymatica]",
        "[heavymatica]",
        "[Baritone]",
        "[baritone]",
        "Objective:",
        "objective:",
        "Task:",
        "task:",
        "Goal:",
        "goal:",
    ] {
        if let Some((_, rest)) = clean.split_once(tag) {
            clean = rest.trim();
            break;
        }
    }
    if clean.is_empty() {
        return None;
    }
    let progress = parse_progress_from_text(clean);
    Some((clean.to_string(), progress))
}

fn parse_progress_from_text(text: &str) -> Option<f32> {
    for tok in text.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';'));
        if let Some(pct) = trimmed.strip_suffix('%')
            && let Ok(v) = pct.parse::<f32>()
        {
            return Some((v / 100.0).clamp(0.0, 1.0));
        }
        if let Some((a, b)) = trimmed.split_once('/')
            && let (Ok(num), Ok(den)) = (a.parse::<f32>(), b.parse::<f32>())
            && den > 0.0
            && num >= 0.0
            && num <= den
        {
            return Some((num / den).clamp(0.0, 1.0));
        }
    }
    None
}

fn parse_coords_from_line(msg: &str) -> Option<BotPosition> {
    // Pattern 1: x=123.4, y=64, z=-45.6 (with optional commas or spaces)
    if let (Some(x), Some(y), Some(z)) = (
        extract_axis_number(msg, "x="),
        extract_axis_number(msg, "y="),
        extract_axis_number(msg, "z="),
    ) {
        return Some(BotPosition {
            x,
            y,
            z,
            yaw: extract_axis_number(msg, "yaw=").map(|v| v as f32),
        });
    }

    // Pattern 2: pos=(123, 64, -45) or @ (123.5, 64.0, -45.2) or @ 123, 64, -45
    let lower = msg.to_ascii_lowercase();
    for marker in ["pos=", "pos:", "position:", "@ "] {
        if let Some(idx) = lower.find(marker) {
            let tail = msg[idx + marker.len()..].trim_start();
            if let Some(pos) = parse_triple_numbers(tail) {
                return Some(pos);
            }
        }
    }
    None
}

fn extract_axis_number(msg: &str, axis_eq: &str) -> Option<f64> {
    let lower = msg.to_ascii_lowercase();
    let idx = lower.find(axis_eq)?;
    let rest = &msg[idx + axis_eq.len()..];
    let num_str: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.'))
        .collect();
    num_str.parse::<f64>().ok()
}

fn parse_triple_numbers(tail: &str) -> Option<BotPosition> {
    let inner = tail
        .trim_start_matches(['(', '['])
        .split([')', ']', ';'])
        .next()?;
    let nums: Vec<f64> = inner
        .split([',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(3)
        .filter_map(|s| s.parse::<f64>().ok())
        .collect();
    if nums.len() == 3 {
        Some(BotPosition {
            x: nums[0],
            y: nums[1],
            z: nums[2],
            yaw: None,
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_sidecar_and_log_heuristics() {
        let dir = std::env::temp_dir().join(format!("mub-tel-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        let pid = "bot-1";
        std::fs::create_dir_all(paths.instance_dir(pid)).unwrap();

        let mut logs = VecDeque::new();
        logs.push_back(
            "[12:00:01] [Render thread/INFO]: Connecting to play.example.com, 25565".into(),
        );
        logs.push_back("[12:00:04] [Render thread/INFO]: Joined the game".into());
        logs.push_back("[12:00:10] [Worker/INFO]: [Manhattan] Building Bridge 12/24 at pos=(120.5, 64, -80.25)".into());

        let (summary, tel) = resolve_bot_telemetry(&paths, pid, &logs);
        assert_eq!(summary.activity, Some(BotActivity::InGame));
        assert_eq!(
            summary.connected_server.as_deref(),
            Some("play.example.com")
        );
        let tel = tel.expect("log heuristic telemetry");
        assert_eq!(tel.source, TelemetrySource::LogHeuristic);
        assert_eq!(
            tel.objective.as_deref(),
            Some("Building Bridge 12/24 at pos=(120.5, 64, -80.25)")
        );
        assert!((tel.progress.unwrap() - 0.5).abs() < 0.01);
        let p = tel.position.unwrap();
        assert!((p.x - 120.5).abs() < 0.01 && (p.z + 80.25).abs() < 0.01);

        // Priority 1: mub-telemetry.json overrides log heuristics
        let jf = BotTelemetryFile {
            schema_version: 1,
            updated_at_ms: None,
            dimension: Some("minecraft:the_nether".into()),
            position: Some(BotPosition {
                x: 10.0,
                y: 70.0,
                z: -20.0,
                yaw: Some(180.0),
            }),
            objective: Some("Placing Tower Layer 3/10".into()),
            phase: Some("placing".into()),
            progress: Some(0.3),
            target: Some([15.0, 70.0, -20.0]),
            job_id: Some("job-99".into()),
            project_name: Some("NetherHub".into()),
        };
        crate::fs_util::atomic_write_json(&telemetry_file_path(&paths, pid), &jf).unwrap();

        let (_, tel2) = resolve_bot_telemetry(&paths, pid, &logs);
        let tel2 = tel2.unwrap();
        assert_eq!(tel2.source, TelemetrySource::JsonSidecar);
        assert_eq!(tel2.dimension.as_deref(), Some("minecraft:the_nether"));
        assert_eq!(tel2.objective.as_deref(), Some("Placing Tower Layer 3/10"));
        assert_eq!(tel2.position.unwrap().x, 10.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_sidecar_scan_and_merge_priority_respects_order() {
        let dir = std::env::temp_dir().join(format!("mub-batch-tel-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        let sess_dir = paths.replays_raw_dir().join("sess-1");
        std::fs::create_dir_all(&sess_dir).unwrap();

        let sc_old = InProgressSidecar {
            schema_version: 1,
            job_id: "job-old".into(),
            project_name: "OldProj".into(),
            session_id: "sess-1".into(),
            slot_id: "slot-0".into(),
            segment_seq: 1,
            bot_name: "BotA".into(),
            bot_uuid: "00000000-0000-0000-0000-000000000001".into(),
            profile_id: Some("bot-a".into()),
            world: None,
            dimension: "minecraft:overworld".into(),
            mc_version: "1.21.4".into(),
            start_utc_ms: 1000,
            start_reason: "manual".into(),
            pid: 1,
            flashback_temp_dir: None,
        };
        let mut sc_new = sc_old.clone();
        sc_new.project_name = "NewProj".into();
        sc_new.job_id = "job-new".into();
        sc_new.segment_seq = 2;

        std::fs::write(
            sess_dir.join(format!("clip_old{INPROGRESS_SIDECAR_SUFFIX}")),
            serde_json::to_string(&sc_old).unwrap(),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(25));
        std::fs::write(
            sess_dir.join(format!("clip_new{INPROGRESS_SIDECAR_SUFFIX}")),
            serde_json::to_string(&sc_new).unwrap(),
        )
        .unwrap();

        let map = read_all_inprogress_replay_sidecars(&paths);
        assert_eq!(map.len(), 1);
        assert_eq!(map["bot-a"].project_name, "NewProj");

        let jf = BotTelemetryFile {
            schema_version: 1,
            objective: Some("Direct JSON Objective".into()),
            ..Default::default()
        };
        let merged = merge_bot_telemetry(None, Some(jf), map.get("bot-a").cloned()).unwrap();
        assert_eq!(merged.source, TelemetrySource::JsonSidecar);
        assert_eq!(merged.objective.as_deref(), Some("Direct JSON Objective"));
        assert_eq!(merged.project_name.as_deref(), Some("NewProj"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
