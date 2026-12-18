use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use chrono::Local;
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Id, Margin, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Vec2,
};
use mub_core::{
    LauncherSettings, ProfileKind, ProfileStore, ReplayClip, ReplaySession, ReplaySessionStatus,
    SpliceOptions,
};

use super::paint::{
    TargetChoice, bot_color, clip_duration_ms, fmt_bytes, fmt_duration_ms, fmt_time_window,
    paint_spatial_map, paint_timeline_strip, reason_color, status_badge_style,
};
use super::{ReplaysAction, ReplaysViewState};
use crate::widgets::theme::{self, ButtonTone, Palette};

impl ReplaysViewState {
    pub(super) fn ui_right_stage(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        targets: &[TargetChoice],
        actions: &mut Vec<ReplaysAction>,
    ) {
        let Some(session) = self
            .selected_session_id
            .as_deref()
            .and_then(|id| self.scan.sessions.iter().find(|s| s.session_id == id))
            .cloned()
        else {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(16.0);
                theme::section_header(ui, palette, "NO REPLAY SESSION SELECTED", palette.focus);
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Enable 'Record Flashback Replay' when submitting a Fleet job in Manhattan (or run '/fleet record <jobId> on').\n\
                         Bots running via ModsUndBots automatically save 10-minute clips and sidecars into replays/raw/ for splicing here.",
                    )
                    .monospace()
                    .size(11.5)
                    .color(palette.ink_dim),
                );
                ui.add_space(10.0);
            });
            return;
        };

        let ordered_ids = self
            .clip_orders
            .entry(session.session_id.clone())
            .or_insert_with(|| session.clips.iter().map(|c| c.clip_id.clone()).collect())
            .clone();
        let clip_map: HashMap<&str, &ReplayClip> = session
            .clips
            .iter()
            .map(|c| (c.clip_id.as_str(), c))
            .collect();
        let ordered_clips: Vec<ReplayClip> = ordered_ids
            .iter()
            .filter_map(|id| clip_map.get(id.as_str()).copied().cloned())
            .collect();

        if !ordered_clips.is_empty() && self.selected_clip_idx >= ordered_clips.len() {
            self.selected_clip_idx = 0;
        }
        let excluded_set = self
            .excluded_clips
            .entry(session.session_id.clone())
            .or_default()
            .clone();

        let included_clips: Vec<&ReplayClip> = ordered_clips
            .iter()
            .filter(|c| c.zip_exists && !excluded_set.contains(&c.clip_id))
            .collect();
        let inc_dur_ms: i64 = included_clips.iter().map(|c| clip_duration_ms(c)).sum();
        let inc_raw_bytes: u64 = included_clips.iter().map(|c| c.file_size_bytes).sum();

        // A. Session Header Card
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} · {} raw",
                            fmt_duration_ms(inc_dur_ms),
                            fmt_bytes(inc_raw_bytes)
                        ))
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_dim),
                    );
                    for bot in &session.bots {
                        let bc = bot_color(bot, palette);
                        theme::term_badge_bordered(ui, bot, bc, palette.bg, palette.border);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let title = if session.project_name.is_empty() {
                            session.session_id.as_str()
                        } else {
                            session.project_name.as_str()
                        };
                        let (st_lbl, st_fg, st_bg) = status_badge_style(session.status, palette);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            theme::term_badge(ui, st_lbl, st_fg, st_bg);
                            if !session.job_id.is_empty() {
                                theme::term_badge_bordered(
                                    ui,
                                    &session.job_id,
                                    palette.ink_dim,
                                    palette.bg,
                                    palette.border,
                                );
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(title)
                                                .monospace()
                                                .size(14.5)
                                                .strong()
                                                .color(palette.ink),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                        });
                    });
                },
            );
            ui.add_space(2.0);
            let gap_summary = if session.gaps.is_empty() {
                "0 gaps".to_string()
            } else {
                let total_gap_s: i64 = session.gaps.iter().map(|g| g.duration_ms / 1000).sum();
                format!("{} gap(s) ({total_gap_s}s total)", session.gaps.len())
            };
            ui.label(
                RichText::new(format!(
                    "{} · MC {} · {} · session {}",
                    if session.dimension.is_empty() {
                        "minecraft:overworld"
                    } else {
                        &session.dimension
                    },
                    if session.mc_version.is_empty() {
                        "?"
                    } else {
                        &session.mc_version
                    },
                    gap_summary,
                    session.session_id
                ))
                .monospace()
                .size(10.5)
                .color(palette.ink_muted),
            );
        });

        ui.add_space(8.0);

        // B. Top Preview Deck: Screenshot (icon.png) + 2D Spatial Coverage Map
        let active_clip = ordered_clips.get(self.selected_clip_idx).cloned();
        let deck_w = ui.available_width();
        let half_w = ((deck_w - 8.0) * 0.5).max(200.0);

        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(half_w, 250.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            theme::section_header(
                                ui,
                                palette,
                                "CLIP SCREENSHOT PREVIEW",
                                palette.ink_muted,
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if !ordered_clips.is_empty() {
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "NEXT ▶",
                                            ButtonTone::Subtle,
                                        )
                                        .clicked()
                                        {
                                            self.selected_clip_idx =
                                                (self.selected_clip_idx + 1) % ordered_clips.len();
                                        }
                                        ui.label(
                                            RichText::new(format!(
                                                "{}/{}",
                                                self.selected_clip_idx + 1,
                                                ordered_clips.len()
                                            ))
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.ink_dim),
                                        );
                                        if theme::term_button(
                                            ui,
                                            palette,
                                            "◀ PREV",
                                            ButtonTone::Subtle,
                                        )
                                        .clicked()
                                        {
                                            self.selected_clip_idx =
                                                (self.selected_clip_idx + ordered_clips.len() - 1)
                                                    % ordered_clips.len();
                                        }
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);

                        if let Some(clip) = &active_clip {
                            if clip.zip_exists && !self.icon_textures.contains_key(&clip.zip_path) {
                                self.icon_loader.request(&clip.zip_path, ui.ctx());
                            }
                            let preview_w = ui.available_width();
                            let preview_h = 162.0;
                            let (rect, _) = ui.allocate_exact_size(
                                Vec2::new(preview_w, preview_h),
                                Sense::hover(),
                            );
                            let p = ui.painter();
                            p.rect_filled(rect, CornerRadius::ZERO, palette.bg);
                            match self.icon_textures.get(&clip.zip_path) {
                                Some(Some(tex)) => {
                                    let img_sz = tex.size_vec2();
                                    let scale = (rect.width() / img_sz.x.max(1.0))
                                        .min(rect.height() / img_sz.y.max(1.0));
                                    let draw_sz = img_sz * scale;
                                    let draw_rect = Rect::from_center_size(rect.center(), draw_sz);
                                    p.image(
                                        tex.id(),
                                        draw_rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                }
                                None if clip.zip_exists => {
                                    p.text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        "Loading clip preview...",
                                        FontId::monospace(11.0),
                                        palette.ink_dim,
                                    );
                                }
                                _ => {
                                    let msg = if !clip.zip_exists {
                                        "Clip archive missing on disk"
                                    } else {
                                        "No preview available for this clip"
                                    };
                                    p.text(
                                        rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        msg,
                                        FontId::monospace(11.0),
                                        palette.ink_muted,
                                    );
                                }
                            }
                            p.rect_stroke(
                                rect,
                                CornerRadius::ZERO,
                                Stroke::new(1.0_f32, palette.border_hi),
                                StrokeKind::Inside,
                            );

                            ui.add_space(4.0);
                            let xyz = clip
                                .sidecar
                                .path_samples
                                .last()
                                .map(|pt| format!("XYZ {}, {}, {}", pt.x, pt.y, pt.z))
                                .unwrap_or_else(|| "XYZ —".into());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "#{:02} {} · {} · {} ticks",
                                        clip.sidecar.segment_seq,
                                        clip.sidecar.bot_name,
                                        xyz,
                                        clip.sidecar.duration_ticks
                                    ))
                                    .monospace()
                                    .size(10.5)
                                    .color(palette.ink_dim),
                                );
                            });
                        } else {
                            ui.label(
                                RichText::new("No finished clips yet (recording in progress).")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                        }
                    });
                },
            );

            ui.add_space(8.0);

            ui.allocate_ui_with_layout(
                Vec2::new(half_w, 250.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            theme::section_header(
                                ui,
                                palette,
                                "2D SPATIAL BOT TRAILS",
                                palette.ink_muted,
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    for bot in session.bots.iter().take(4) {
                                        ui.label(
                                            RichText::new(format!("● {bot}"))
                                                .monospace()
                                                .size(10.0)
                                                .color(bot_color(bot, palette)),
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        paint_spatial_map(
                            ui,
                            palette,
                            &ordered_clips,
                            &excluded_set,
                            self.selected_clip_idx,
                            ui.available_width(),
                            184.0,
                        );
                    });
                },
            );
        });

        ui.add_space(8.0);

        // C. Multi-Bot Timeline Strip
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    "MULTI-BOT TIMELINE (CLICK: INSPECT · RIGHT-CLICK: TOGGLE)",
                    palette.ink_muted,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    for (col, lbl) in [
                        (palette.mr, "Done"),
                        (palette.danger, "Kick/Gap"),
                        (palette.bot, "Handoff"),
                        (palette.player, "10m Rot"),
                    ] {
                        ui.label(
                            RichText::new(format!("■ {lbl}"))
                                .monospace()
                                .size(10.0)
                                .color(col),
                        );
                    }
                });
            });
            ui.add_space(6.0);
            if let Some((clicked, toggled)) = paint_timeline_strip(
                ui,
                palette,
                &session,
                &ordered_clips,
                &excluded_set,
                self.selected_clip_idx,
            ) {
                if let Some(idx) = clicked {
                    self.selected_clip_idx = idx;
                }
                if let Some(clip_id) = toggled {
                    let set = self
                        .excluded_clips
                        .entry(session.session_id.clone())
                        .or_default();
                    if !set.remove(&clip_id) {
                        set.insert(clip_id);
                    }
                }
            }
        });

        ui.add_space(8.0);

        // D. Curated Clip Table
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    &format!(
                        "CLIPS ({}/{} SELECTED FOR SPLICE)",
                        included_clips.len(),
                        ordered_clips.len()
                    ),
                    palette.ink_muted,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "INVERT", ButtonTone::Subtle).clicked() {
                        let set = self
                            .excluded_clips
                            .entry(session.session_id.clone())
                            .or_default();
                        for c in &ordered_clips {
                            if !set.remove(&c.clip_id) {
                                set.insert(c.clip_id.clone());
                            }
                        }
                    }
                    if theme::term_button(ui, palette, "SELECT ALL", ButtonTone::Subtle).clicked() {
                        self.excluded_clips.remove(&session.session_id);
                    }
                });
            });
            ui.add_space(6.0);

            let mut swap_req: Option<(usize, usize)> = None;
            for (idx, clip) in ordered_clips.iter().enumerate() {
                let is_selected = idx == self.selected_clip_idx;
                let mut included = clip.zip_exists && !excluded_set.contains(&clip.clip_id);
                let row_bg = if is_selected {
                    palette.raised
                } else {
                    palette.bg
                };
                let row_border = if is_selected {
                    palette.focus
                } else {
                    palette.border
                };

                let resp = theme::term_box(ui, row_bg, row_border, Margin::symmetric(8, 5), |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if theme::term_toggle(ui, palette, &mut included, "", palette.focus)
                            .changed()
                        {
                            let set = self
                                .excluded_clips
                                .entry(session.session_id.clone())
                                .or_default();
                            if included {
                                set.remove(&clip.clip_id);
                            } else {
                                set.insert(clip.clip_id.clone());
                            }
                        }
                        if ui
                            .add_enabled(
                                idx > 0,
                                egui::Button::new(RichText::new("▲").monospace().size(10.0)),
                            )
                            .clicked()
                        {
                            swap_req = Some((idx, idx - 1));
                        }
                        if ui
                            .add_enabled(
                                idx + 1 < ordered_clips.len(),
                                egui::Button::new(RichText::new("▼").monospace().size(10.0)),
                            )
                            .clicked()
                        {
                            swap_req = Some((idx, idx + 1));
                        }

                        ui.label(
                            RichText::new(format!("#{:02}", clip.sidecar.segment_seq))
                                .monospace()
                                .size(11.5)
                                .strong()
                                .color(palette.ink),
                        );
                        let bc = bot_color(&clip.sidecar.bot_name, palette);
                        theme::term_badge_bordered(
                            ui,
                            &clip.sidecar.bot_name,
                            bc,
                            palette.surface,
                            palette.border,
                        );

                        ui.label(
                            RichText::new(fmt_time_window(
                                clip.sidecar.start_utc_ms,
                                clip.sidecar.end_utc_ms,
                            ))
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_dim),
                        );
                        ui.label(
                            RichText::new(fmt_duration_ms(clip_duration_ms(clip)))
                                .monospace()
                                .size(11.0)
                                .color(palette.ink),
                        );

                        let reason = if !clip.sidecar.end_reason.is_empty() {
                            clip.sidecar.end_reason.to_ascii_uppercase()
                        } else if !clip.sidecar.start_reason.is_empty() {
                            clip.sidecar.start_reason.to_ascii_uppercase()
                        } else {
                            "SEGMENT".into()
                        };
                        let r_col = reason_color(&reason, palette);
                        theme::term_badge_bordered(ui, &reason, r_col, palette.surface, r_col);

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (st_txt, st_col) = if !clip.zip_exists {
                                ("MISSING", palette.danger)
                            } else if clip.is_recovered {
                                ("RECOVERED", palette.warn)
                            } else {
                                ("OK", palette.mr)
                            };
                            ui.label(
                                RichText::new(st_txt)
                                    .monospace()
                                    .size(10.5)
                                    .strong()
                                    .color(st_col),
                            );
                            ui.label(
                                RichText::new(fmt_bytes(clip.file_size_bytes))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_dim),
                            );
                        });
                    });
                })
                .response
                .interact(Sense::click());
                if resp.clicked() {
                    self.selected_clip_idx = idx;
                }
                ui.add_space(3.0);
            }

            if let Some((a, b)) = swap_req
                && let Some(ord) = self.clip_orders.get_mut(&session.session_id)
                && a < ord.len()
                && b < ord.len()
            {
                ord.swap(a, b);
                self.selected_clip_idx = b;
            }
        });

        ui.add_space(8.0);

        // E. Bottom Splice & Cleanup Dock
        if self.output_name_for_session != session.session_id {
            let base = if session.project_name.is_empty() {
                session.session_id.clone()
            } else {
                session.project_name.replace(' ', "_")
            };
            self.output_name = format!("{}_{}", base, Local::now().format("%Y-%m-%d"));
            self.output_name_for_session = session.session_id.clone();
        }

        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("OUTPUT:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.output_name)
                        .desired_width(220.0)
                        .font(FontId::monospace(11.5)),
                );

                ui.label(
                    RichText::new("SEND TO:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                let current_lbl = if self.selected_target_key.is_empty() {
                    "MUB Library Only".to_string()
                } else {
                    targets
                        .iter()
                        .find(|t| t.query == self.selected_target_key)
                        .map(|t| t.label.clone())
                        .unwrap_or_else(|| self.selected_target_key.clone())
                };
                egui::ComboBox::from_id_salt("replay_target_combo")
                    .selected_text(current_lbl)
                    .width(230.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.selected_target_key,
                            String::new(),
                            "MUB Library Only (replays/spliced/)",
                        );
                        for t in targets {
                            ui.selectable_value(
                                &mut self.selected_target_key,
                                t.query.clone(),
                                &t.label,
                            );
                        }
                    });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let already_listed = self
                        .splice_running
                        .iter()
                        .chain(self.splice_queue.iter())
                        .any(|j| j.session.session_id == session.session_id);
                    let can_splice = !included_clips.is_empty() && !already_listed;
                    let btn_lbl = if already_listed {
                        "IN SPLICE QUEUE".to_string()
                    } else if self.splicing {
                        format!("+ QUEUE {} CLIPS", included_clips.len())
                    } else {
                        format!("▶ SPLICE {} CLIPS", included_clips.len())
                    };
                    if ui
                        .add_enabled_ui(can_splice, |ui| {
                            theme::term_button(ui, palette, &btn_lbl, ButtonTone::Cta)
                        })
                        .inner
                        .clicked()
                    {
                        let dropped: Vec<String> = ordered_clips
                            .iter()
                            .filter(|c| !c.zip_exists || excluded_set.contains(&c.clip_id))
                            .map(|c| c.clip_id.clone())
                            .collect();
                        let opts = SpliceOptions {
                            output_name: if self.output_name.trim().is_empty() {
                                session.session_id.clone()
                            } else {
                                self.output_name.trim().to_string()
                            },
                            deduplicate_chunks: self.deduplicate_chunks,
                            insert_handoff_markers: self.insert_markers,
                            drop_clip_ids: dropped,
                            threads: 0,
                        };
                        let target_query = if self.selected_target_key.is_empty() {
                            None
                        } else {
                            Some(self.selected_target_key.clone())
                        };
                        actions.push(ReplaysAction::SpliceSession {
                            session: session.clone(),
                            ordered_clip_ids: ordered_ids.clone(),
                            options: opts,
                            target_query,
                        });
                    }
                });
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                theme::term_toggle(
                    ui,
                    palette,
                    &mut self.insert_markers,
                    "Auto-insert handoff markers",
                    palette.focus,
                );
                theme::term_toggle(
                    ui,
                    palette,
                    &mut self.deduplicate_chunks,
                    "Deduplicate chunk caches (SHA-1)",
                    palette.mr,
                );
                if self.deduplicate_chunks && inc_raw_bytes > 0 {
                    let est = (inc_raw_bytes as f64 * 0.45) as u64;
                    theme::term_badge(
                        ui,
                        &format!("{} -> ~{} est.", fmt_bytes(inc_raw_bytes), fmt_bytes(est)),
                        palette.mr,
                        palette.mr_bg,
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let is_live = session.status == ReplaySessionStatus::Live;
                    if ui
                        .add_enabled_ui(!is_live && !self.splicing, |ui| {
                            theme::term_button(ui, palette, "DELETE RAW", ButtonTone::Danger)
                        })
                        .inner
                        .clicked()
                    {
                        self.confirm_delete_raw = Some(session.clone());
                    }
                    if ui
                        .add_enabled_ui(!is_live && !self.splicing, |ui| {
                            theme::term_button(ui, palette, "ARCHIVE RAW", ButtonTone::Secondary)
                        })
                        .inner
                        .clicked()
                    {
                        actions.push(ReplaysAction::ArchiveRaw(session.clone()));
                    }
                });
            });
        });
    }

    pub(super) fn ui_splice_queue(
        &mut self,
        ui: &mut egui::Ui,
        palette: &Palette,
        actions: &mut Vec<ReplaysAction>,
    ) {
        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("SPLICE QUEUE")
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(palette.ink),
                );
                let waiting = self.splice_queue.len();
                theme::term_badge(
                    ui,
                    &format!("{} running · {waiting} waiting", usize::from(self.splicing)),
                    palette.focus,
                    palette.focus_bg,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if waiting > 0
                        && theme::term_button(ui, palette, "CLEAR QUEUE", ButtonTone::Subtle)
                            .clicked()
                    {
                        actions.push(ReplaysAction::ClearSpliceQueue);
                    }
                });
            });

            if self.splicing {
                ui.add_space(4.0);
                let name = self
                    .splice_running
                    .as_ref()
                    .map(|j| j.options.output_name.clone())
                    .unwrap_or_default();
                let (frac, msg) = if let Some(prog) = &self.splice_progress {
                    let f = if prog.fraction > 0.0 {
                        prog.fraction.clamp(0.02, 0.99)
                    } else if prog.total_clips > 0 {
                        (prog.current_clip as f32 / prog.total_clips as f32).clamp(0.05, 0.99)
                    } else {
                        0.05
                    };
                    (f, format!("[{}] {}", prog.phase, prog.message))
                } else {
                    (0.02, "Preparing multithreaded splice...".to_string())
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("▶ {name}  {:>3.0}%", frac * 100.0))
                            .monospace()
                            .size(11.0)
                            .strong()
                            .color(palette.focus),
                    );
                    ui.label(
                        RichText::new(msg)
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_dim),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "CANCEL", ButtonTone::Danger).clicked() {
                            if let Some(flag) = &self.splice_cancel {
                                flag.store(true, Ordering::Relaxed);
                            }
                            actions.push(ReplaysAction::CancelSplice);
                        }
                    });
                });
                theme::term_progress_bar(ui, palette, frac, ui.available_width());
            }

            for (pos, job) in self.splice_queue.iter().enumerate() {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{:>2}. {}  ·  {} clips",
                            pos + 1,
                            job.options.output_name,
                            job.clip_count()
                        ))
                        .monospace()
                        .size(11.0)
                        .color(palette.ink),
                    );
                    if let Some(t) = &job.target_query {
                        ui.label(
                            RichText::new(format!("-> {t}"))
                                .monospace()
                                .size(10.5)
                                .color(palette.ink_muted),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "✕", ButtonTone::Subtle)
                            .on_hover_text("Remove from queue")
                            .clicked()
                        {
                            actions.push(ReplaysAction::RemoveQueuedSplice(job.job_id));
                        }
                        if pos > 0
                            && theme::term_button(ui, palette, "▲ NEXT", ButtonTone::Subtle)
                                .on_hover_text("Run this one next")
                                .clicked()
                        {
                            actions.push(ReplaysAction::PrioritizeQueuedSplice(job.job_id));
                        }
                    });
                });
            }
        });
    }

    pub(super) fn ui_targets_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        profiles: &ProfileStore,
        settings: &LauncherSettings,
        actions: &mut Vec<ReplaysAction>,
    ) {
        let mut open = self.show_targets_modal;
        egui::Window::new("FLASHBACK OUTPUT TARGETS")
            .id(Id::new("mub_replay_targets_modal"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(540.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(
                        "Spliced replays are stored in replays/spliced/ and hardlinked (instant, 0 extra space on the same drive) or copied into the chosen profile.",
                    )
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_dim),
                );
                ui.add_space(8.0);
                theme::section_header(ui, palette, "MUB PLAYER PROFILES (AUTO)", palette.player);
                ui.add_space(4.0);
                let players: Vec<_> = profiles
                    .profiles
                    .iter()
                    .filter(|p| p.kind == ProfileKind::Player)
                    .collect();
                if players.is_empty() {
                    ui.label(
                        RichText::new("No Player profiles yet.")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                } else {
                    for p in players {
                        ui.horizontal(|ui| {
                            theme::term_badge(ui, "PLAYER", palette.player, palette.player_bg);
                            ui.label(
                                RichText::new(&p.name)
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.ink),
                            );
                        });
                    }
                }

                ui.add_space(8.0);
                theme::section_header(
                    ui,
                    palette,
                    "EXTERNAL FLASHBACK FOLDERS (MODRINTH / CUSTOM)",
                    palette.mr,
                );
                ui.add_space(4.0);
                if settings.replay_external_targets.is_empty() {
                    ui.label(
                        RichText::new("None configured. Click DETECT MODRINTH PROFILES below.")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                } else {
                    for t in &settings.replay_external_targets {
                        theme::term_box(
                            ui,
                            palette.surface,
                            palette.border,
                            Margin::symmetric(8, 5),
                            |ui| {
                                ui.horizontal(|ui| {
                                    theme::term_badge(
                                        ui,
                                        &t.source.to_ascii_uppercase(),
                                        palette.mr,
                                        palette.mr_bg,
                                    );
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(&t.name)
                                                .monospace()
                                                .size(11.5)
                                                .strong()
                                                .color(palette.ink),
                                        );
                                        ui.label(
                                            RichText::new(t.path.display().to_string())
                                                .monospace()
                                                .size(10.0)
                                                .color(palette.ink_muted),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if theme::term_button(
                                                ui,
                                                palette,
                                                "REMOVE",
                                                ButtonTone::Danger,
                                            )
                                            .clicked()
                                            {
                                                actions.push(
                                                    ReplaysAction::RemoveExternalTarget(
                                                        t.id.clone(),
                                                    ),
                                                );
                                            }
                                        },
                                    );
                                });
                            },
                        );
                        ui.add_space(3.0);
                    }
                }

                ui.add_space(8.0);
                theme::term_divider(ui, palette);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_target_name)
                            .hint_text("Label (e.g. RenderProfile)")
                            .desired_width(140.0)
                            .font(FontId::monospace(11.0)),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_target_path)
                            .hint_text("Path to .../flashback/replays")
                            .desired_width(240.0)
                            .font(FontId::monospace(11.0)),
                    );
                    if theme::term_button(ui, palette, "+ ADD", ButtonTone::Focus).clicked()
                        && !self.new_target_path.trim().is_empty()
                    {
                        let name = if self.new_target_name.trim().is_empty() {
                            "Custom Target".to_string()
                        } else {
                            self.new_target_name.trim().to_string()
                        };
                        actions.push(ReplaysAction::AddExternalTarget {
                            name,
                            path: PathBuf::from(self.new_target_path.trim()),
                        });
                        self.new_target_name.clear();
                        self.new_target_path.clear();
                    }
                });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if theme::term_button(
                        ui,
                        palette,
                        "DETECT MODRINTH PROFILES",
                        ButtonTone::Modrinth,
                    )
                    .clicked()
                    {
                        actions.push(ReplaysAction::DetectModrinthTargets);
                    }
                });
            });
        self.show_targets_modal = open;
    }

    pub(super) fn ui_confirm_delete_raw_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        session: &ReplaySession,
        actions: &mut Vec<ReplaysAction>,
    ) {
        let mut keep_open = true;
        egui::Window::new("DELETE RAW CLIPS?")
            .id(Id::new("mub_replay_delete_raw_modal"))
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Permanently delete {} raw clip(s) ({}) for '{}'?",
                        session.clips.len(),
                        fmt_bytes(session.total_raw_bytes),
                        if session.project_name.is_empty() {
                            &session.session_id
                        } else {
                            &session.project_name
                        }
                    ))
                    .monospace()
                    .size(11.5)
                    .color(palette.ink),
                );
                if session.spliced_records.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("! Warning: this session has NOT been spliced yet.")
                            .monospace()
                            .size(11.0)
                            .color(palette.warn),
                    );
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, "CONFIRM DELETE", ButtonTone::Danger)
                        .clicked()
                    {
                        actions.push(ReplaysAction::DeleteRaw(session.clone()));
                        keep_open = false;
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        keep_open = false;
                    }
                });
            });
        if !keep_open {
            self.confirm_delete_raw = None;
        }
    }
}
