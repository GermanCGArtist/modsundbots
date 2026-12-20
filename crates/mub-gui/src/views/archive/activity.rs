use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Margin, RichText};

use crate::widgets::theme::{self, ButtonTone, Palette};

use super::ArchiveViewState;

impl ArchiveViewState {
    fn render_labeled_bar(
        ui: &mut egui::Ui,
        palette: &Palette,
        left_label: &str,
        right_stat: &str,
        frac: f32,
        fill_col: Color32,
    ) {
        let label = format!("{left_label} · {right_stat}");
        ui.add(
            egui::Label::new(
                RichText::new(&label)
                    .monospace()
                    .size(11.0)
                    .color(palette.ink),
            )
            .truncate(),
        )
        .on_hover_text(label);
        let w = ui.available_width().max(80.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 8.0), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            let p = ui.painter();
            p.rect_filled(rect, egui::CornerRadius::ZERO, palette.bg);
            let clamped = frac.clamp(0.0, 1.0);
            if clamped > 0.0 {
                let fill_rect = egui::Rect::from_min_size(
                    rect.min,
                    egui::vec2((rect.width() * clamped).max(2.0), rect.height()),
                );
                p.rect_filled(fill_rect, egui::CornerRadius::ZERO, fill_col);
            }
            p.rect_stroke(
                rect,
                egui::CornerRadius::ZERO,
                egui::Stroke::new(1.0_f32, palette.border_hi),
                egui::StrokeKind::Inside,
            );
        }
    }

    pub fn ui_active_job_banner(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        theme::term_box(
            ui,
            palette.raised,
            if self.job_paused {
                palette.warn
            } else {
                palette.focus
            },
            Margin::same(10),
            |ui| {
                ui.set_width(ui.available_width());
                let title = self
                    .map_build
                    .as_ref()
                    .map_or_else(|| self.job_label.clone(), |b| b.title());
                ui.add(
                    egui::Label::new(RichText::new(&title).monospace().color(palette.ink))
                        .truncate(),
                )
                .on_hover_text(title);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(ref flag) = self.cancel_flag
                            && theme::term_button(ui, palette, "STOP", ButtonTone::Danger).clicked()
                        {
                            flag.store(true, Ordering::Relaxed);
                            if let Some(ref pf) = self.pause_flag {
                                pf.store(false, Ordering::Relaxed);
                            }
                            self.job_paused = false;
                            self.push_log("Stop requested (finishing current safe step)...");
                        }
                        if self.pause_flag.is_some() {
                            let (lbl, tone) = if self.job_paused {
                                ("RESUME", ButtonTone::Cta)
                            } else {
                                ("PAUSE", ButtonTone::Warn)
                            };
                            if theme::term_button(ui, palette, lbl, tone).clicked()
                                && let Some(ref pf) = self.pause_flag
                            {
                                let next = !self.job_paused;
                                pf.store(next, Ordering::Relaxed);
                                self.job_paused = next;
                                self.push_log(if next {
                                    "Job PAUSED by user."
                                } else {
                                    "Job RESUMED by user."
                                });
                            }
                        }
                    });
                });

                ui.add_space(6.0);
                let overall_pct = (self.job_progress * 100.0).round() as u32;
                let overall_stat = if let Some(build) = &self.map_build {
                    build.overall_text(Instant::now(), self.job_paused)
                } else if self.job_total_items > 0 {
                    format!(
                        "{}/{} items · {overall_pct}%",
                        self.job_done_items, self.job_total_items
                    )
                } else {
                    format!("{overall_pct}%")
                };
                Self::render_labeled_bar(
                    ui,
                    palette,
                    "OVERALL",
                    &overall_stat,
                    self.job_progress,
                    if self.job_paused {
                        palette.warn
                    } else {
                        palette.focus
                    },
                );

                if let Some((ref label, pct, ref detail)) = self.restic_active {
                    ui.add_space(5.0);
                    let pct_i = (pct * 100.0).round() as u32;
                    Self::render_labeled_bar(
                        ui,
                        palette,
                        label,
                        &format!("{pct_i}% · {detail}"),
                        pct,
                        palette.mr,
                    );
                }

                if let Some(build) = &self.map_build {
                    if let Some((label, pct, detail)) = build.day_bar() {
                        ui.add_space(5.0);
                        Self::render_labeled_bar(ui, palette, &label, &detail, pct, palette.mr);
                    }
                    ui.add_space(6.0);
                    // Keeps the time left current between steps.
                    ui.ctx().request_repaint_after(Duration::from_secs(1));
                }

                for (day, (pct, detail)) in &self.unzip_active {
                    ui.add_space(4.0);
                    let pct_i = (pct * 100.0).round() as u32;
                    Self::render_labeled_bar(
                        ui,
                        palette,
                        &format!("UNZIP {day}"),
                        &format!("{pct_i}% · {detail}"),
                        *pct,
                        palette.player,
                    );
                }
            },
        );
    }
}
