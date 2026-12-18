use eframe::egui::{self, Margin, RichText, Sense};
use mub_core::{ReplaySession, ReplaySessionStatus};

use super::paint::{TargetChoice, bot_color, fmt_bytes, fmt_duration_ms, status_badge_style};
use super::{ReplaysAction, ReplaysLeftTab, ReplaysViewState, SessionFilter};
use crate::widgets::theme::{self, ButtonTone, Palette};

impl ReplaysViewState {
    pub(super) fn ui_left_pane(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        targets: &[TargetChoice],
        pane_inner_h: f32,
        actions: &mut Vec<ReplaysAction>,
    ) {
        let top_y = ui.cursor().top();
        ui.horizontal(|ui| {
            let proj_lbl = format!("PROJECTS ({})", self.scan.sessions.len());
            if theme::term_tab(
                ui,
                palette,
                &proj_lbl,
                self.left_tab == ReplaysLeftTab::Sessions,
            )
            .clicked()
            {
                self.left_tab = ReplaysLeftTab::Sessions;
            }
            if theme::term_tab(
                ui,
                palette,
                "SPLICED",
                self.left_tab == ReplaysLeftTab::Spliced,
            )
            .clicked()
            {
                self.left_tab = ReplaysLeftTab::Spliced;
            }
            let rec_lbl = format!("RECOVER({})", self.scan.orphaned_temps.len());
            if theme::term_tab(
                ui,
                palette,
                &rec_lbl,
                self.left_tab == ReplaysLeftTab::Recover,
            )
            .clicked()
            {
                self.left_tab = ReplaysLeftTab::Recover;
            }
        });
        ui.add_space(6.0);

        match self.left_tab {
            ReplaysLeftTab::Sessions => {
                let w = ui.available_width();
                let (_, _, _) =
                    theme::term_search_bar(ui, palette, &mut self.search, "/", "job, bot...", w);
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    for (f, lbl) in [
                        (SessionFilter::All, "ALL"),
                        (SessionFilter::Live, "LIVE"),
                        (SessionFilter::Ready, "READY"),
                        (SessionFilter::Spliced, "SPLICED"),
                    ] {
                        let active = self.filter == f;
                        let tone = if active {
                            ButtonTone::Focus
                        } else {
                            ButtonTone::Subtle
                        };
                        if theme::term_button(ui, palette, lbl, tone).clicked() {
                            self.filter = f;
                        }
                    }
                });
                ui.add_space(6.0);

                let q = self.search.trim().to_ascii_lowercase();
                let sessions: Vec<ReplaySession> = self
                    .scan
                    .sessions
                    .iter()
                    .filter(|s| {
                        let status_ok = match self.filter {
                            SessionFilter::All => true,
                            SessionFilter::Live => s.status == ReplaySessionStatus::Live,
                            SessionFilter::Ready => {
                                matches!(
                                    s.status,
                                    ReplaySessionStatus::Ready | ReplaySessionStatus::Partial
                                )
                            }
                            SessionFilter::Spliced => s.status == ReplaySessionStatus::Spliced,
                        };
                        if !status_ok {
                            return false;
                        }
                        if q.is_empty() {
                            return true;
                        }
                        s.project_name.to_ascii_lowercase().contains(&q)
                            || s.job_id.to_ascii_lowercase().contains(&q)
                            || s.session_id.to_ascii_lowercase().contains(&q)
                            || s.bots.iter().any(|b| b.to_ascii_lowercase().contains(&q))
                    })
                    .cloned()
                    .collect();

                let used_h = (ui.cursor().top() - top_y).max(0.0);
                let list_h = (pane_inner_h - used_h).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("replays_sessions_list")
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if sessions.is_empty() {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("No replay sessions found.")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.ink_muted),
                            );
                            return;
                        }
                        for s in &sessions {
                            let selected =
                                self.selected_session_id.as_deref() == Some(s.session_id.as_str());
                            let bg = if selected {
                                palette.raised
                            } else {
                                palette.surface
                            };
                            let border = if selected {
                                palette.focus
                            } else {
                                palette.border
                            };
                            let resp = theme::term_box(ui, bg, border, Margin::same(8), |ui| {
                                ui.set_width(ui.available_width());
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width(), 20.0),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let (lbl, fg, bbg) = status_badge_style(s.status, palette);
                                        theme::term_badge(ui, lbl, fg, bbg);
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                let title = if s.project_name.is_empty() {
                                                    s.session_id.as_str()
                                                } else {
                                                    s.project_name.as_str()
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(title)
                                                            .monospace()
                                                            .size(12.0)
                                                            .strong()
                                                            .color(palette.ink),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    },
                                );
                                ui.add_space(2.0);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(ui.available_width(), 16.0),
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} · {}",
                                                fmt_duration_ms(s.total_duration_ms),
                                                fmt_bytes(s.total_raw_bytes)
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_dim),
                                        );
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "{} · {} clips",
                                                            if s.job_id.is_empty() {
                                                                "local"
                                                            } else {
                                                                &s.job_id
                                                            },
                                                            s.clips.len()
                                                        ))
                                                        .monospace()
                                                        .size(10.5)
                                                        .color(palette.ink_dim),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    },
                                );
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    for bot in s.bots.iter().take(4) {
                                        let bc = bot_color(bot, palette);
                                        theme::term_badge_bordered(
                                            ui,
                                            bot,
                                            bc,
                                            palette.bg,
                                            palette.border,
                                        );
                                    }
                                    if !s.gaps.is_empty() {
                                        theme::term_badge(
                                            ui,
                                            &format!("!{} gap", s.gaps.len()),
                                            palette.warn,
                                            palette.warn_bg,
                                        );
                                    }
                                });
                            })
                            .response
                            .interact(Sense::click());
                            if resp.clicked() {
                                self.selected_session_id = Some(s.session_id.clone());
                                self.selected_clip_idx = 0;
                            }
                            ui.add_space(5.0);
                        }
                    });
            }
            ReplaysLeftTab::Spliced => {
                let records = self.scan.spliced_records.clone();
                let used_h = (ui.cursor().top() - top_y).max(0.0);
                let list_h = (pane_inner_h - used_h).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("replays_spliced_list")
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if records.is_empty() {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("No spliced replays yet.")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.ink_muted),
                            );
                            return;
                        }
                        for rec in &records {
                            theme::term_box(
                                ui,
                                palette.surface,
                                palette.border,
                                Margin::same(8),
                                |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&rec.name)
                                                .monospace()
                                                .size(11.5)
                                                .strong()
                                                .color(palette.ink),
                                        )
                                        .truncate(),
                                    );
                                    ui.add_space(2.0);
                                    ui.horizontal(|ui| {
                                        let dur_ms = (rec.total_ticks as i64) * 50;
                                        ui.label(
                                            RichText::new(format!(
                                                "{} · {}",
                                                fmt_duration_ms(dur_ms),
                                                fmt_bytes(rec.output_bytes)
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_dim),
                                        );
                                        if rec.total_chunk_packets > 0
                                            && rec.unique_chunk_packets < rec.total_chunk_packets
                                        {
                                            let saved_pct = ((rec.total_chunk_packets
                                                - rec.unique_chunk_packets)
                                                * 100)
                                                / rec.total_chunk_packets;
                                            theme::term_badge(
                                                ui,
                                                &format!("-{saved_pct}%"),
                                                palette.mr,
                                                palette.mr_bg,
                                            );
                                        }
                                    });
                                    if let Some(last_dest) = rec.exported_targets.last() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!(
                                                    "Sent: {}",
                                                    last_dest
                                                        .parent()
                                                        .and_then(|p| p.parent())
                                                        .and_then(|p| p.parent())
                                                        .and_then(|p| p.file_name())
                                                        .map(|n| n.to_string_lossy().to_string())
                                                        .unwrap_or_else(|| {
                                                            last_dest.display().to_string()
                                                        })
                                                ))
                                                .monospace()
                                                .size(10.0)
                                                .color(palette.ink_muted),
                                            )
                                            .truncate(),
                                        );
                                    }
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        let default_t = targets
                                            .first()
                                            .map(|t| t.query.clone())
                                            .unwrap_or_default();
                                        let chosen = self
                                            .send_target_for_spliced
                                            .entry(rec.id.clone())
                                            .or_insert(default_t);
                                        if !targets.is_empty()
                                            && theme::term_button(
                                                ui,
                                                palette,
                                                "SEND",
                                                ButtonTone::Focus,
                                            )
                                            .clicked()
                                        {
                                            actions.push(ReplaysAction::SendSpliced {
                                                spliced_path: rec.output_path.clone(),
                                                target_query: chosen.clone(),
                                            });
                                        }
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "OPEN",
                                            ButtonTone::Secondary,
                                        )
                                        .clicked()
                                            && let Some(parent) = rec.output_path.parent()
                                        {
                                            actions.push(ReplaysAction::OpenPath(
                                                parent.to_path_buf(),
                                            ));
                                        }
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "DEL",
                                            ButtonTone::Danger,
                                        )
                                        .clicked()
                                        {
                                            actions.push(ReplaysAction::DeleteSpliced(rec.clone()));
                                        }
                                    });
                                },
                            );
                            ui.add_space(5.0);
                        }
                    });
            }
            ReplaysLeftTab::Recover => {
                let orphans = self.scan.orphaned_temps.clone();
                let used_h = (ui.cursor().top() - top_y).max(0.0);
                let list_h = (pane_inner_h - used_h).max(120.0);
                egui::ScrollArea::vertical()
                    .id_salt("replays_recover_list")
                    .max_height(list_h)
                    .min_scrolled_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if orphans.is_empty() {
                            ui.add_space(16.0);
                            ui.label(
                                RichText::new("✓ No orphaned temp recordings found.")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.mr),
                            );
                            return;
                        }
                        for o in &orphans {
                            theme::term_box(
                                ui,
                                palette.surface,
                                palette.warn,
                                Margin::same(8),
                                |ui| {
                                    ui.set_width(ui.available_width());
                                    let inst =
                                        o.profile_name.as_deref().unwrap_or(o.profile_id.as_str());
                                    ui.label(
                                        RichText::new(format!("CRASHED TEMP · {inst}"))
                                            .monospace()
                                            .size(11.5)
                                            .strong()
                                            .color(palette.warn),
                                    );
                                    if let Some(ip) = &o.in_progress {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} ({} · seg #{:02})",
                                                ip.project_name, ip.job_id, ip.segment_seq
                                            ))
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink),
                                        );
                                    }
                                    ui.label(
                                        RichText::new(format!(
                                            "Dead PID {} · {}/{} chunks · {}",
                                            o.flashback_pid
                                                .map(|p| p.to_string())
                                                .unwrap_or_else(|| "?".into()),
                                            o.existing_chunk_count,
                                            o.chunk_count,
                                            fmt_bytes(o.size_bytes)
                                        ))
                                        .monospace()
                                        .size(10.0)
                                        .color(palette.ink_muted),
                                    );
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "RECOVER TO CLIP",
                                            ButtonTone::Warn,
                                        )
                                        .clicked()
                                        {
                                            actions.push(ReplaysAction::RecoverOrphan(o.clone()));
                                        }
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "DISCARD",
                                            ButtonTone::Danger,
                                        )
                                        .clicked()
                                        {
                                            actions.push(ReplaysAction::DiscardOrphan(o.clone()));
                                        }
                                    });
                                },
                            );
                            ui.add_space(6.0);
                        }
                    });
            }
        }
    }
}
