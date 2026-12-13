use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Pos2, RichText, Sense, Stroke, StrokeKind,
    Vec2,
};
use mub_core::BotPosition;

use crate::widgets::theme::{self, ButtonTone, Palette};

#[derive(Debug, Clone)]
pub struct FleetMapMarker {
    pub profile_id: String,
    pub name: String,
    pub account: String,
    pub pos: BotPosition,
    pub dimension: Option<String>,
    pub objective: Option<String>,
    pub progress: Option<f32>,
    pub has_issue: bool,
    pub is_bot: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DimFilter {
    #[default]
    All,
    Overworld,
    Nether,
    End,
}

impl DimFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "ALL DIMS",
            Self::Overworld => "OVERWORLD",
            Self::Nether => "NETHER",
            Self::End => "THE END",
        }
    }

    fn matches(self, dim: Option<&str>) -> bool {
        if self == Self::All {
            return true;
        }
        let Some(d) = dim.map(|s| s.to_ascii_lowercase()) else {
            return self == Self::Overworld;
        };
        match self {
            Self::All => true,
            Self::Overworld => {
                d.contains("overworld") || (!d.contains("nether") && !d.contains("end"))
            }
            Self::Nether => d.contains("nether"),
            Self::End => d.contains("end"),
        }
    }
}

pub struct FleetMapState {
    pub center_x: f64,
    pub center_z: f64,
    pub blocks_per_px: f64,
    pub dim_filter: DimFilter,
    initialized: bool,
}

impl Default for FleetMapState {
    fn default() -> Self {
        Self {
            center_x: 0.0,
            center_z: 0.0,
            blocks_per_px: 2.0,
            dim_filter: DimFilter::All,
            initialized: false,
        }
    }
}

impl FleetMapState {
    pub fn fit_markers(&mut self, markers: &[&FleetMapMarker], canvas_size: Vec2) {
        if markers.is_empty() {
            self.center_x = 0.0;
            self.center_z = 0.0;
            self.blocks_per_px = 2.0;
            return;
        }
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_z = f64::INFINITY;
        let mut max_z = f64::NEG_INFINITY;
        for m in markers {
            min_x = min_x.min(m.pos.x);
            max_x = max_x.max(m.pos.x);
            min_z = min_z.min(m.pos.z);
            max_z = max_z.max(m.pos.z);
        }
        self.center_x = (min_x + max_x) * 0.5;
        self.center_z = (min_z + max_z) * 0.5;
        let span_x = (max_x - min_x).max(64.0) * 1.35;
        let span_z = (max_z - min_z).max(64.0) * 1.35;
        let w = (canvas_size.x as f64).max(160.0);
        let h = (canvas_size.y as f64).max(160.0);
        self.blocks_per_px = (span_x / w).max(span_z / h).clamp(0.1, 256.0);
        self.initialized = true;
    }

    /// Render the interactive 2D Live Fleet Map canvas. Returns `Some(profile_id)` when a bot marker is clicked.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        markers: &[FleetMapMarker],
    ) -> Option<String> {
        let mut clicked_profile: Option<String> = None;

        let visible: Vec<&FleetMapMarker> = markers
            .iter()
            .filter(|m| self.dim_filter.matches(m.dimension.as_deref()))
            .collect();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("LIVE 2D FLEET MAP")
                    .monospace()
                    .size(12.0)
                    .strong()
                    .color(palette.focus),
            );
            ui.label(
                RichText::new(format!("{} positioned", visible.len()))
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_dim),
            );
            ui.add_space(6.0);
            for df in [
                DimFilter::All,
                DimFilter::Overworld,
                DimFilter::Nether,
                DimFilter::End,
            ] {
                let active = self.dim_filter == df;
                if theme::term_button(
                    ui,
                    palette,
                    df.label(),
                    if active {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Subtle
                    },
                )
                .clicked()
                {
                    self.dim_filter = df;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "FIT ALL", ButtonTone::Secondary).clicked() {
                    self.fit_markers(&visible, Vec2::new(600.0, 260.0));
                }
            });
        });
        ui.add_space(4.0);

        let desired_size = Vec2::new(ui.available_width().max(240.0), 250.0);
        let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click_and_drag());

        if !self.initialized && !visible.is_empty() {
            self.fit_markers(&visible, rect.size());
        }

        // Drag to pan
        if response.dragged() {
            let delta = response.drag_delta();
            self.center_x -= delta.x as f64 * self.blocks_per_px;
            self.center_z -= delta.y as f64 * self.blocks_per_px;
        }
        // Scroll to zoom around cursor
        if response.hovered() {
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll.abs() > 0.1 {
                let factor = if scroll > 0.0 { 0.85 } else { 1.18 };
                self.blocks_per_px = (self.blocks_per_px * factor).clamp(0.08, 512.0);
            }
        }

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, palette.bg);
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, palette.border_hi),
            StrokeKind::Inside,
        );

        let center_px = rect.center();
        let world_to_screen = |wx: f64, wz: f64| -> Pos2 {
            let sx = center_px.x + ((wx - self.center_x) / self.blocks_per_px) as f32;
            let sy = center_px.y + ((wz - self.center_z) / self.blocks_per_px) as f32;
            Pos2::new(sx, sy)
        };

        // Adaptive coordinate grid
        let mut grid_step = 16.0_f64;
        while grid_step / self.blocks_per_px < 48.0 {
            grid_step *= 4.0;
        }
        let min_wx = self.center_x - (rect.width() as f64 * 0.5) * self.blocks_per_px;
        let max_wx = self.center_x + (rect.width() as f64 * 0.5) * self.blocks_per_px;
        let min_wz = self.center_z - (rect.height() as f64 * 0.5) * self.blocks_per_px;
        let max_wz = self.center_z + (rect.height() as f64 * 0.5) * self.blocks_per_px;

        let grid_col = Color32::from_rgba_unmultiplied(
            palette.border.r(),
            palette.border.g(),
            palette.border.b(),
            120,
        );
        let mut gx = (min_wx / grid_step).floor() * grid_step;
        while gx <= max_wx {
            let sx = world_to_screen(gx, self.center_z).x;
            painter.line_segment(
                [Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())],
                Stroke::new(1.0_f32, grid_col),
            );
            painter.text(
                Pos2::new(sx + 3.0, rect.top() + 3.0),
                Align2::LEFT_TOP,
                format!("{gx:.0}"),
                FontId::monospace(9.5),
                palette.ink_muted,
            );
            gx += grid_step;
        }
        let mut gz = (min_wz / grid_step).floor() * grid_step;
        while gz <= max_wz {
            let sy = world_to_screen(self.center_x, gz).y;
            painter.line_segment(
                [Pos2::new(rect.left(), sy), Pos2::new(rect.right(), sy)],
                Stroke::new(1.0_f32, grid_col),
            );
            painter.text(
                Pos2::new(rect.left() + 4.0, sy + 2.0),
                Align2::LEFT_TOP,
                format!("{gz:.0}"),
                FontId::monospace(9.5),
                palette.ink_muted,
            );
            gz += grid_step;
        }

        // Origin (0, 0) crosshair
        let origin = world_to_screen(0.0, 0.0);
        if rect.contains(origin) {
            painter.line_segment(
                [
                    Pos2::new(origin.x - 6.0, origin.y),
                    Pos2::new(origin.x + 6.0, origin.y),
                ],
                Stroke::new(1.2_f32, palette.ink_dim),
            );
            painter.line_segment(
                [
                    Pos2::new(origin.x, origin.y - 6.0),
                    Pos2::new(origin.x, origin.y + 6.0),
                ],
                Stroke::new(1.2_f32, palette.ink_dim),
            );
        }

        if visible.is_empty() {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "No live bot coordinates reported yet.\nWaiting for mub-telemetry.json, replay sidecars, or coordinate log lines.",
                FontId::monospace(11.0),
                palette.ink_muted,
            );
            return None;
        }

        let hover_pos = response.hover_pos();
        let mut hovered_marker: Option<&FleetMapMarker> = None;

        for &m in &visible {
            let p = world_to_screen(m.pos.x, m.pos.z);
            if !rect.expand(18.0).contains(p) {
                continue;
            }
            let dot_col = if m.has_issue {
                palette.danger
            } else if m.is_bot {
                palette.bot
            } else {
                palette.player
            };

            // Heading line if yaw is reported (Minecraft yaw 0 = +Z South, 90 = -X West)
            if let Some(yaw_deg) = m.pos.yaw {
                let rad = yaw_deg.to_radians();
                let dx = -rad.sin() * 14.0;
                let dz = rad.cos() * 14.0;
                painter.line_segment(
                    [p, Pos2::new(p.x + dx, p.y + dz)],
                    Stroke::new(1.8_f32, dot_col),
                );
            }

            let is_hov = hover_pos.is_some_and(|hp| hp.distance(p) <= 10.0);
            let r = if is_hov { 7.0 } else { 5.5 };
            painter.circle_filled(p, r, dot_col);
            painter.circle_stroke(p, r + 1.5, Stroke::new(1.0_f32, palette.bg));

            let short_label = match &m.objective {
                Some(obj) => {
                    let trimmed: String = obj.chars().take(18).collect();
                    format!("{} · {}", m.name, trimmed)
                }
                None => m.name.clone(),
            };
            painter.text(
                Pos2::new(p.x + 8.0, p.y - 6.0),
                Align2::LEFT_CENTER,
                short_label,
                FontId::monospace(10.0),
                palette.ink,
            );

            if is_hov {
                hovered_marker = Some(m);
            }
            if is_hov && response.clicked() {
                clicked_profile = Some(m.profile_id.clone());
            }
        }

        if let Some(m) = hovered_marker {
            egui::show_tooltip_at_pointer(
                ui.ctx(),
                ui.layer_id(),
                egui::Id::new("fleet_map_tip"),
                |ui| {
                    theme::term_box(
                        ui,
                        palette.raised,
                        palette.border_hi,
                        Margin::same(8),
                        |ui| {
                            ui.label(
                                RichText::new(format!("{} ({})", m.name, m.account))
                                    .monospace()
                                    .size(11.5)
                                    .strong()
                                    .color(palette.ink),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "XYZ: {:.1}, {:.1}, {:.1}{}",
                                    m.pos.x,
                                    m.pos.y,
                                    m.pos.z,
                                    m.dimension
                                        .as_deref()
                                        .map(|d| format!(" · {d}"))
                                        .unwrap_or_default()
                                ))
                                .monospace()
                                .size(10.5)
                                .color(palette.focus),
                            );
                            if let Some(obj) = &m.objective {
                                let pct = m
                                    .progress
                                    .map(|p| format!(" ({:.0}%)", (p * 100.0).clamp(0.0, 100.0)))
                                    .unwrap_or_default();
                                ui.label(
                                    RichText::new(format!("Objective: {obj}{pct}"))
                                        .monospace()
                                        .size(10.5)
                                        .color(palette.ink_dim),
                                );
                            }
                            ui.label(
                                RichText::new("Click marker to jump / show")
                                    .monospace()
                                    .size(9.5)
                                    .color(palette.ink_muted),
                            );
                        },
                    );
                },
            );
        }

        clicked_profile
    }
}
