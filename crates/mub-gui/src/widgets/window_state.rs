use eframe::egui;
use mub_core::{AppPaths, fs_util::atomic_write_json};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    size: Option<[f32; 2]>,
    maximized: bool,
}

impl WindowState {
    pub fn load(paths: &AppPaths) -> Self {
        std::fs::read(paths.root.join("window.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn viewport(self) -> egui::ViewportBuilder {
        let size = self
            .size
            .filter(|size| size.iter().all(|n| n.is_finite() && *n > 0.0));
        egui::ViewportBuilder::default()
            .with_inner_size(size.unwrap_or([1280.0, 820.0]))
            .with_maximized(self.maximized)
    }

    pub fn capture(&mut self, ctx: &egui::Context, paths: &AppPaths) {
        let zoom = ctx.zoom_factor();
        let next = ctx.input(|input| {
            let viewport = input.viewport();
            let maximized = viewport.maximized.unwrap_or(self.maximized);
            let mut size = self.size;
            if !maximized
                && !viewport.minimized.unwrap_or(false)
                && !viewport.fullscreen.unwrap_or(false)
                && let Some(rect) = viewport.inner_rect.filter(|rect| rect.is_positive())
            {
                let physical_points = rect.size() * zoom;
                size = Some([physical_points.x.round(), physical_points.y.round()]);
            }
            Self { size, maximized }
        });
        if next != *self && atomic_write_json(&paths.root.join("window.json"), &next).is_ok() {
            *self = next;
        }
    }
}
