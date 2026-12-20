use std::time::{Duration, Instant};

use eframe::egui;
use mub_core::{AppPaths, fs_util::atomic_write_json};
use serde::{Deserialize, Serialize};

const DEFAULT_SIZE: [f32; 2] = [1280.0, 820.0];
const WRITE_DEBOUNCE: Duration = Duration::from_millis(300);
const STARTUP_APPLY_FRAMES: u8 = 4;

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    size: Option<[f32; 2]>,
    pos: Option<[f32; 2]>,
    maximized: bool,
    fullscreen: bool,
    #[serde(skip)]
    startup_apply_frames: u8,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    last_change: Option<Instant>,
}

fn valid_size(size: [f32; 2]) -> bool {
    size.iter()
        .all(|n| n.is_finite() && *n >= 400.0 && *n <= 10_000.0)
}

fn valid_pos(pos: [f32; 2]) -> bool {
    pos.iter()
        .all(|n| n.is_finite() && *n >= -3_840.0 && *n <= 7_680.0)
}

impl WindowState {
    pub fn load(paths: &AppPaths) -> Self {
        let mut state: Self = std::fs::read(paths.root.join("window.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if state.maximized || state.fullscreen {
            state.startup_apply_frames = STARTUP_APPLY_FRAMES;
        }
        state
    }

    pub fn viewport(self) -> egui::ViewportBuilder {
        let mut builder = egui::ViewportBuilder::default()
            .with_maximized(self.maximized)
            .with_fullscreen(self.fullscreen);

        let size = self.size.filter(|s| valid_size(*s));
        if !self.maximized && !self.fullscreen {
            builder = builder.with_inner_size(size.unwrap_or(DEFAULT_SIZE));
            if let Some(pos) = self.pos.filter(|p| valid_pos(*p)) {
                builder = builder.with_position(pos);
            }
        } else if let Some(size) = size {
            builder = builder.with_inner_size(size);
        }
        builder
    }

    pub fn capture(&mut self, ctx: &egui::Context, paths: &AppPaths) {
        let zoom = ctx.zoom_factor();
        let (close_requested, next_maximized, next_fullscreen, next_size, next_pos) =
            ctx.input(|input| {
                let viewport = input.viewport();
                let close_requested = viewport.close_requested();
                let maximized = viewport.maximized;
                let fullscreen = viewport.fullscreen;
                let minimized = viewport.minimized.unwrap_or(false);
                let mut size = None;
                let mut pos = None;
                if !maximized.unwrap_or(self.maximized)
                    && !fullscreen.unwrap_or(self.fullscreen)
                    && !minimized
                {
                    if let Some(rect) = viewport.inner_rect.filter(|r| r.is_positive()) {
                        let physical_points = rect.size() * zoom;
                        let candidate = [physical_points.x.round(), physical_points.y.round()];
                        if valid_size(candidate) {
                            size = Some(candidate);
                        }
                    }
                    if let Some(rect) = viewport.outer_rect.filter(|r| r.is_positive()) {
                        let physical_pos = rect.min.to_vec2() * zoom;
                        let candidate = [physical_pos.x.round(), physical_pos.y.round()];
                        if valid_pos(candidate) {
                            pos = Some(candidate);
                        }
                    }
                }
                (close_requested, maximized, fullscreen, size, pos)
            });

        // Give Windows/winit a few frames to apply initial maximized/fullscreen state
        // before allowing capture() to overwrite the saved flags.
        if self.startup_apply_frames > 0 {
            let max_ok = !self.maximized || next_maximized == Some(true);
            let fs_ok = !self.fullscreen || next_fullscreen == Some(true);
            if max_ok && fs_ok {
                self.startup_apply_frames = 0;
            } else {
                if self.maximized && next_maximized != Some(true) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                }
                if self.fullscreen && next_fullscreen != Some(true) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
                }
                self.startup_apply_frames = self.startup_apply_frames.saturating_sub(1);
                return;
            }
        }

        let mut changed = false;
        if let Some(m) = next_maximized
            && m != self.maximized
        {
            self.maximized = m;
            changed = true;
        }
        if let Some(f) = next_fullscreen
            && f != self.fullscreen
        {
            self.fullscreen = f;
            changed = true;
        }
        if let Some(s) = next_size
            && Some(s) != self.size
        {
            self.size = Some(s);
            changed = true;
        }
        if let Some(p) = next_pos
            && Some(p) != self.pos
        {
            self.pos = Some(p);
            changed = true;
        }

        if changed {
            self.dirty = true;
            self.last_change = Some(Instant::now());
        }

        if self.dirty
            && (close_requested
                || self
                    .last_change
                    .is_some_and(|t| t.elapsed() >= WRITE_DEBOUNCE))
        {
            self.flush(paths);
        }
    }

    pub fn flush(&mut self, paths: &AppPaths) {
        if !self.dirty {
            return;
        }
        if atomic_write_json(&paths.root.join("window.json"), self).is_ok() {
            self.dirty = false;
            self.last_change = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backwards_compatible_deserialize() {
        let json = r#"{"size":[1400.0,900.0],"maximized":true}"#;
        let state: WindowState = serde_json::from_str(json).unwrap();
        assert_eq!(state.size, Some([1400.0, 900.0]));
        assert_eq!(state.pos, None);
        assert!(state.maximized);
        assert!(!state.fullscreen);
    }

    #[test]
    fn validates_size_and_pos_bounds() {
        assert!(valid_size([1280.0, 820.0]));
        assert!(!valid_size([100.0, 100.0]));
        assert!(!valid_size([f32::NAN, 800.0]));
        assert!(valid_pos([-1920.0, 0.0]));
        assert!(valid_pos([100.0, 200.0]));
        assert!(!valid_pos([99999.0, 0.0]));
    }
}
