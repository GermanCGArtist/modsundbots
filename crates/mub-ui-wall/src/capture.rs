use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, TextureHandle};
use mub_core::window::{self, Frame};
use mub_core::{
    AppPaths, BotTelemetryFile, read_all_inprogress_replay_sidecars, read_telemetry_file,
};
use mub_replay::InProgressSidecar;

pub const THUMB_W: u32 = 320;
pub const CAPTURE_EVERY: Duration = Duration::from_millis(1000);
const REPLAY_SIDECAR_POLL_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct WindowTelemetry {
    pub hidden: Option<bool>,
    pub hung: bool,
    pub window_title: Option<String>,
    pub memory_mb: Option<u64>,
    pub cpu_pct: Option<f32>,
}

#[derive(Debug, Clone, Default)]
pub struct DiskTelemetry {
    pub json_tel: Option<BotTelemetryFile>,
    pub replay_sidecar: Option<InProgressSidecar>,
}

#[derive(Default)]
pub struct SharedCapture {
    /// `(profile_id, pid)` of the instances to capture.
    pub targets: Vec<(String, u32)>,
    /// Active profile IDs whose disk telemetry (`mub-telemetry.json` & replay sidecars) should be polled.
    pub telemetry_ids: Vec<String>,
    /// Latest frame & OS window telemetry per profile.
    pub frames: HashMap<String, Captured>,
    /// Latest disk telemetry per profile read on the background thread.
    pub disk_telemetry: HashMap<String, DiskTelemetry>,
    /// Monotonic revision bumped whenever `disk_telemetry` is refreshed.
    pub disk_telemetry_rev: u64,
    /// The capture thread only works while the Wall is visible.
    pub visible_until: Option<Instant>,
}

pub struct Captured {
    pub frame: Option<Frame>,
    pub telemetry: WindowTelemetry,
    pub at: Instant,
}

pub struct Thumb {
    pub tex: TextureHandle,
    pub at: Instant,
}

pub fn capture_loop(
    shared: Arc<Mutex<SharedCapture>>,
    paths: AppPaths,
    ctx: egui::Context,
    stop: Arc<AtomicBool>,
) {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0);
    let mut prev_cpu: HashMap<String, (u32, u64, Instant)> = HashMap::new();
    let mut cached_replays: HashMap<String, InProgressSidecar> = HashMap::new();
    let mut last_replay_poll: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        for _ in 0..5 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        let (targets, telemetry_ids) = {
            let sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            match sh.visible_until {
                Some(t) if Instant::now() < t => (sh.targets.clone(), sh.telemetry_ids.clone()),
                _ => continue,
            }
        };

        // Poll disk telemetry (single-pass replay sidecar scan + per-active mub-telemetry.json) off UI thread.
        let mut new_disk_tel: HashMap<String, DiskTelemetry> =
            HashMap::with_capacity(telemetry_ids.len());
        if !telemetry_ids.is_empty() {
            let need_replay_scan =
                last_replay_poll.is_none_or(|t| t.elapsed() >= REPLAY_SIDECAR_POLL_EVERY);
            if need_replay_scan {
                cached_replays = read_all_inprogress_replay_sidecars(&paths);
                last_replay_poll = Some(Instant::now());
            }
            for id in &telemetry_ids {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let json_tel = read_telemetry_file(&paths, id, 60);
                let replay_sidecar = cached_replays.get(id).cloned();
                if json_tel.is_some() || replay_sidecar.is_some() {
                    new_disk_tel.insert(
                        id.clone(),
                        DiskTelemetry {
                            json_tel,
                            replay_sidecar,
                        },
                    );
                }
            }
        } else {
            cached_replays.clear();
            last_replay_poll = None;
        }

        let mut got = Vec::with_capacity(targets.len());
        if targets.is_empty() {
            prev_cpu.clear();
        } else {
            let active_ids: HashSet<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
            prev_cpu.retain(|id, _| active_ids.contains(id.as_str()));

            for (id, pid) in targets {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let now = Instant::now();
                let (frame, hidden, hung, window_title) = match window::main_window(pid) {
                    Some(h) => (
                        window::capture(h, THUMB_W),
                        Some(window::is_hidden(h)),
                        window::is_hung(h),
                        window::window_title(h),
                    ),
                    None => (None, None, false, None),
                };
                let memory_mb = window::process_memory_bytes(pid).map(|b| b / (1024 * 1024));
                let cpu_pct = window::process_cpu_time_100ns(pid).and_then(|cpu_now| {
                    let res = prev_cpu.get(&id).and_then(|&(old_pid, old_cpu, old_at)| {
                        if old_pid != pid {
                            return None;
                        }
                        let dt = now.duration_since(old_at).as_secs_f64();
                        if dt <= 0.05 {
                            return None;
                        }
                        let dcpu_secs = cpu_now.saturating_sub(old_cpu) as f64 / 10_000_000.0;
                        Some(((dcpu_secs / (dt * cores)) * 100.0).clamp(0.0, 100.0) as f32)
                    });
                    prev_cpu.insert(id.clone(), (pid, cpu_now, now));
                    res
                });
                got.push((
                    id,
                    frame,
                    WindowTelemetry {
                        hidden,
                        hung,
                        window_title,
                        memory_mb,
                        cpu_pct,
                    },
                ));
            }
        }

        {
            let mut sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            for (id, frame, telemetry) in got {
                let entry = sh.frames.entry(id).or_insert(Captured {
                    frame: None,
                    telemetry: telemetry.clone(),
                    at: now,
                });
                entry.telemetry = telemetry;
                if frame.is_some() {
                    entry.frame = frame;
                    entry.at = now;
                }
            }
            if !telemetry_ids.is_empty() || !sh.disk_telemetry.is_empty() {
                sh.disk_telemetry = new_disk_tel;
                sh.disk_telemetry_rev = sh.disk_telemetry_rev.wrapping_add(1);
            }
        }
        ctx.request_repaint();
    }
}
