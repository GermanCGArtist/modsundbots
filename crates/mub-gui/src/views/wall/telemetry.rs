use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use mub_core::{AppPaths, BotTelemetry, InstanceStatus, LogSummary, resolve_bot_telemetry};

const TELEMETRY_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct CachedTileTelemetry {
    log_len: usize,
    last_line_hash: Option<u64>,
    polled_at: Instant,
    pub summary: LogSummary,
    pub telemetry: Option<BotTelemetry>,
}

/// Per-profile cache avoiding full log rescans and sidecar disk reads on every GUI frame.
#[derive(Default)]
pub struct WallTelemetryCache {
    entries: HashMap<String, CachedTileTelemetry>,
    #[cfg(test)]
    pub recompute_count: usize,
}

impl WallTelemetryCache {
    pub fn get_or_update(
        &mut self,
        paths: &AppPaths,
        status: &InstanceStatus,
    ) -> (&LogSummary, Option<&BotTelemetry>) {
        let now = Instant::now();
        let cur_len = status.logs.len();
        let cur_hash = status.logs.back().map(|s| {
            let mut h = DefaultHasher::new();
            s.hash(&mut h);
            h.finish()
        });

        let needs_refresh = match self.entries.get(&status.profile_id) {
            Some(c) => {
                c.log_len != cur_len
                    || c.last_line_hash != cur_hash
                    || now.duration_since(c.polled_at) >= TELEMETRY_POLL_INTERVAL
            }
            None => true,
        };

        if needs_refresh {
            let (summary, telemetry) =
                resolve_bot_telemetry(paths, &status.profile_id, &status.logs);
            self.entries.insert(
                status.profile_id.clone(),
                CachedTileTelemetry {
                    log_len: cur_len,
                    last_line_hash: cur_hash,
                    polled_at: now,
                    summary,
                    telemetry,
                },
            );
            #[cfg(test)]
            {
                self.recompute_count += 1;
            }
        }

        let entry = &self.entries[&status.profile_id];
        (&entry.summary, entry.telemetry.as_ref())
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
    use mub_core::InstanceState;
    use std::collections::VecDeque;

    #[test]
    fn wall_telemetry_cache_hits_when_unchanged_and_invalidates_on_new_log() {
        let dir = std::env::temp_dir().join(format!("mub_wall_tel_{}", std::process::id()));
        let paths = AppPaths::from_root(&dir);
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

        let _ = cache.get_or_update(&paths, &status);
        let _ = cache.get_or_update(&paths, &status);
        assert_eq!(cache.recompute_count, 1);

        status.logs.push_back(
            "[12:00:05] [Manhattan/INFO]: Building layer 3 (42%) at x=10 y=64 z=-20".into(),
        );
        let (_, tel) = cache.get_or_update(&paths, &status);
        let has_pos = tel.and_then(|t| t.position).is_some();
        assert_eq!(cache.recompute_count, 2);
        assert!(has_pos);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
