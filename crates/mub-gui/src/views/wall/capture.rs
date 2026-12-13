use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, TextureHandle};
use mub_core::window::{self, Frame};

pub const THUMB_W: u32 = 320;
pub const CAPTURE_EVERY: Duration = Duration::from_millis(1000);

#[derive(Debug, Clone, Default)]
pub struct WindowTelemetry {
    pub hidden: Option<bool>,
    pub hung: bool,
    pub window_title: Option<String>,
    pub memory_mb: Option<u64>,
    pub cpu_pct: Option<f32>,
}

#[derive(Default)]
pub struct SharedCapture {
    /// `(profile_id, pid)` of the instances to capture.
    pub targets: Vec<(String, u32)>,
    /// Latest frame & OS window telemetry per profile.
    pub frames: HashMap<String, Captured>,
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

pub fn capture_loop(shared: Arc<Mutex<SharedCapture>>, ctx: egui::Context, stop: Arc<AtomicBool>) {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
        .max(1.0);
    let mut prev_cpu: HashMap<String, (u32, u64, Instant)> = HashMap::new();

    while !stop.load(Ordering::Relaxed) {
        for _ in 0..5 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        let targets = {
            let sh = shared.lock().unwrap_or_else(|e| e.into_inner());
            match sh.visible_until {
                Some(t) if Instant::now() < t => sh.targets.clone(),
                _ => continue,
            }
        };
        if targets.is_empty() {
            prev_cpu.clear();
            continue;
        }
        let active_ids: HashSet<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
        prev_cpu.retain(|id, _| active_ids.contains(id.as_str()));

        let mut got = Vec::with_capacity(targets.len());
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
        }
        ctx.request_repaint();
    }
}
