use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use mub_core::{
    BotTelemetry, InstanceStatus, LogSummary, extract_log_telemetry, merge_bot_telemetry,
};

use super::capture::DiskTelemetry;

#[derive(Clone)]
pub struct CachedTileTelemetry {
    log_len: usize,
    last_line_hash: Option<u64>,
    summary: LogSummary,
    log_tel: Option<BotTelemetry>,
    disk_rev: u64,
    merged_tel: Option<BotTelemetry>,
}

/// Zero-I/O cache on the GUI thread: only re-parses logs when a bot's log buffer changes and
/// only re-merges when logs change or background disk telemetry advances `disk_rev`.
#[derive(Default)]
pub struct WallTelemetryCache {
    entries: HashMap<String, CachedTileTelemetry>,
    #[cfg(test)]
    pub log_recompute_count: usize,
    #[cfg(test)]
    pub merge_count: usize,
}

impl WallTelemetryCache {
    pub fn update(&mut self, status: &InstanceStatus, disk: Option<&DiskTelemetry>, disk_rev: u64) {
        let cur_len = status.logs.len();
        let cur_hash = status.logs.back().map(|s| {
            let mut h = DefaultHasher::new();
            s.hash(&mut h);
            h.finish()
        });

        let (logs_changed, rev_changed) = match self.entries.get(&status.profile_id) {
            Some(c) => (
                c.log_len != cur_len || c.last_line_hash != cur_hash,
                c.disk_rev != disk_rev,
            ),
            None => (true, true),
        };

        if !logs_changed && !rev_changed {
            return;
        }

        if logs_changed {
            let (summary, log_tel) = extract_log_telemetry(&status.logs);
            let merged_tel = merge_bot_telemetry(
                log_tel.clone(),
                disk.and_then(|d| d.json_tel.clone()),
                disk.and_then(|d| d.replay_sidecar.clone()),
            );
            self.entries.insert(
                status.profile_id.clone(),
                CachedTileTelemetry {
                    log_len: cur_len,
                    last_line_hash: cur_hash,
                    summary,
                    log_tel,
                    disk_rev,
                    merged_tel,
                },
            );
            #[cfg(test)]
            {
                self.log_recompute_count += 1;
                self.merge_count += 1;
            }
        } else if let Some(entry) = self.entries.get_mut(&status.profile_id) {
            entry.merged_tel = merge_bot_telemetry(
                entry.log_tel.clone(),
                disk.and_then(|d| d.json_tel.clone()),
                disk.and_then(|d| d.replay_sidecar.clone()),
            );
            entry.disk_rev = disk_rev;
            #[cfg(test)]
            {
                self.merge_count += 1;
            }
        }
    }

    pub fn get(&self, profile_id: &str) -> Option<(&LogSummary, Option<&BotTelemetry>)> {
        self.entries
            .get(profile_id)
            .map(|e| (&e.summary, e.merged_tel.as_ref()))
    }

    pub fn retain_ids(&mut self, active: &std::collections::HashSet<&str>) {
        self.entries.retain(|k, _| active.contains(k.as_str()));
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use mub_core::{BotPosition, BotTelemetryFile, InstanceState, TelemetrySource};
    use std::collections::VecDeque;

    #[test]
    fn wall_telemetry_cache_skips_redundant_parses_and_separates_disk_merges() {
        let mut cache = WallTelemetryCache::default();

        let mut logs = VecDeque::new();
        logs.push_back("[12:00:00] [Render thread/INFO]: Joined the game".to_string());
        let mut status = InstanceStatus {
            profile_id: "bot-1".into(),
            profile_name: "Bot1".into(),
            account_name: "Acc1".into(),
            pid: Some(1234),
            state: InstanceState::Running,
            progress: None,
            started_at: Utc::now(),
            ended_at: None,
            logs,
            hide_window: true,
            adopted: false,
        };

        cache.update(&status, None, 0);
        cache.update(&status, None, 0);
        assert_eq!(cache.log_recompute_count, 1);
        assert_eq!(cache.merge_count, 1);

        status.logs.push_back(
            "[12:00:05] [Manhattan/INFO]: Building layer 3 (42%) at x=10 y=64 z=-20".into(),
        );
        cache.update(&status, None, 0);
        let (_, tel) = cache.get("bot-1").unwrap();
        let has_pos = tel.and_then(|t| t.position).is_some();
        assert_eq!(cache.log_recompute_count, 2);
        assert_eq!(cache.merge_count, 2);
        assert!(has_pos);

        // Disk telemetry refresh triggers a merge without re-scanning logs
        let disk = DiskTelemetry {
            json_tel: Some(BotTelemetryFile {
                schema_version: 1,
                objective: Some("Tower 90%".into()),
                position: Some(BotPosition {
                    x: 42.0,
                    y: 80.0,
                    z: -12.0,
                    yaw: Some(90.0),
                }),
                ..Default::default()
            }),
            replay_sidecar: None,
        };
        cache.update(&status, Some(&disk), 1);
        let (_, tel2) = cache.get("bot-1").unwrap();
        let tel2 = tel2.unwrap();
        assert_eq!(cache.log_recompute_count, 2);
        assert_eq!(cache.merge_count, 3);
        assert_eq!(tel2.source, TelemetrySource::JsonSidecar);
        assert_eq!(tel2.position.unwrap().x, 42.0);
    }
}
