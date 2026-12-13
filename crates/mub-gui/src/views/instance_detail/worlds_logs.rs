use eframe::egui::{self, Color32, Margin, RichText};
use mub_core::{InstanceManager, InstanceState, InstanceStatus, Profile, open_in_file_manager};

use super::{InstanceAction, InstanceDetailState, LogLevelFilter};
use crate::app::{AppCtx, ToastTone};
use crate::widgets::theme::{self, ButtonTone, Palette};

impl InstanceDetailState {
    pub(super) fn ui_worlds_tab(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        profile: &Profile,
        actions: &mut Vec<InstanceAction>,
    ) {
        let palette = app.palette;
        let paths = app.paths;
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            theme::section_header(ui, palette, "QUICK DIRECTORIES", palette.meta);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let dirs = [
                    ("mods/", paths.mods_dir(&profile.id)),
                    ("config/", paths.config_dir(&profile.id)),
                    ("resourcepacks/", paths.resourcepacks_dir(&profile.id)),
                    ("shaderpacks/", paths.shaderpacks_dir(&profile.id)),
                    ("saves/", paths.saves_dir(&profile.id)),
                    ("screenshots/", paths.screenshots_dir(&profile.id)),
                    ("logs/", paths.logs_dir(&profile.id)),
                ];
                for (label, dir) in dirs {
                    if theme::term_button(
                        ui,
                        palette,
                        &format!("[DIR] {label}"),
                        ButtonTone::Secondary,
                    )
                    .clicked()
                    {
                        match open_in_file_manager(&dir) {
                            Ok(()) => actions.push(InstanceAction::Toast(
                                ToastTone::Meta,
                                format!("Opened {}", dir.display()),
                            )),
                            Err(e) => actions.push(InstanceAction::Toast(
                                ToastTone::Danger,
                                format!("Open folder failed: {e}"),
                            )),
                        }
                    }
                }
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                theme::section_header(ui, palette, "SAVED WORLDS", palette.meta);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "↻ REFRESH", ButtonTone::Subtle).clicked()
                    {
                        self.worlds_dirty = true;
                    }
                });
            });
            ui.add_space(6.0);

            let worlds = self.ensure_worlds_loaded(paths, &profile.id).to_vec();
            if worlds.is_empty() {
                ui.label(
                    RichText::new("No saved worlds found in saves/.")
                        .monospace()
                        .size(12.0)
                        .color(palette.ink_muted),
                );
            } else {
                for w in worlds {
                    theme::term_row(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&w.folder_name)
                                    .monospace()
                                    .strong()
                                    .size(12.5)
                                    .color(palette.ink),
                            );
                            ui.label(
                                RichText::new(format!("· {} datapack(s)", w.datapack_count))
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.ink_muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if theme::term_button(
                                        ui,
                                        palette,
                                        "DATAPACKS",
                                        ButtonTone::Secondary,
                                    )
                                    .clicked()
                                    {
                                        if let Err(e) = open_in_file_manager(&w.datapacks_dir) {
                                            actions.push(InstanceAction::Toast(
                                                ToastTone::Danger,
                                                format!("Failed: {e}"),
                                            ));
                                        } else {
                                            actions.push(InstanceAction::Toast(
                                                ToastTone::Meta,
                                                format!("Opened {}", w.datapacks_dir.display()),
                                            ));
                                        }
                                    }
                                },
                            );
                        });
                    });
                    ui.add_space(4.0);
                }
            }
        });
    }

    pub(super) fn ui_logs_tab(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        profile: &Profile,
        status: Option<&InstanceStatus>,
        manager: &InstanceManager,
        actions: &mut Vec<InstanceAction>,
    ) {
        let palette = app.palette;
        let rt = app.rt;
        ui.horizontal(|ui| {
            for (lvl, lbl, tone) in [
                (LogLevelFilter::All, "ALL", ButtonTone::Focus),
                (LogLevelFilter::Info, "INFO", ButtonTone::Player),
                (LogLevelFilter::Warn, "WARN", ButtonTone::Warn),
                (LogLevelFilter::Err, "ERR", ButtonTone::Danger),
            ] {
                let active = self.log_filter == lvl;
                if theme::term_button(
                    ui,
                    palette,
                    lbl,
                    if active { tone } else { ButtonTone::Subtle },
                )
                .clicked()
                {
                    self.log_filter = lvl;
                }
            }

            theme::term_search_bar(
                ui,
                palette,
                &mut self.log_search,
                "/",
                "filter logs...",
                190.0,
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                    let mgr = manager.clone();
                    let pid = profile.id.clone();
                    rt.spawn(async move {
                        mgr.clear_logs(&pid).await;
                    });
                }
                if let Some(st) = status
                    && theme::term_button(ui, palette, "COPY", ButtonTone::Secondary).clicked()
                {
                    let joined = st.logs.iter().cloned().collect::<Vec<_>>().join("\n");
                    ui.ctx().copy_text(joined);
                    actions.push(InstanceAction::Toast(
                        ToastTone::Focus,
                        format!("Copied {} log lines", st.logs.len()),
                    ));
                }
                if theme::term_button(ui, palette, "DIAGNOSTICS", ButtonTone::Focus)
                    .on_hover_text("Copy system + Java + mods + tail log bundle for debugging")
                    .clicked()
                {
                    actions.push(InstanceAction::CopyDiagnostics(profile.id.clone()));
                }
            });
        });

        ui.add_space(6.0);

        let is_running = status
            .map(|s| {
                matches!(
                    s.state,
                    InstanceState::Running | InstanceState::Restarting { .. }
                )
            })
            .unwrap_or(false);
        let q = self.log_search.trim().to_lowercase();

        theme::term_box(ui, palette.bg, palette.border_hi, Margin::same(0), |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(320.0);

            // Header bar
            theme::term_box(
                ui,
                palette.panel,
                palette.border,
                Margin::symmetric(12, 6),
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("● {} — stdout/stderr", profile.name))
                                .monospace()
                                .size(11.5)
                                .color(if is_running {
                                    palette.mr
                                } else {
                                    palette.ink_muted
                                }),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let count = status.map(|s| s.logs.len()).unwrap_or(0);
                            ui.label(
                                RichText::new(format!("{count} / 2000 LINES"))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                        });
                    });
                },
            );

            egui::Frame::NONE
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(280.0);
                    if let Some(st) = status {
                        egui::ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &st.logs {
                                    if !matches_log_filter(line, self.log_filter, &q) {
                                        continue;
                                    }
                                    let col = log_line_color(line, palette);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(line).monospace().size(11.5).color(col),
                                        )
                                        .wrap(),
                                    );
                                }
                                render_blinking_cursor(ui, palette);
                            });
                    } else {
                        ui.label(
                            RichText::new(
                                "No process output yet. Launch this instance to stream logs.",
                            )
                            .monospace()
                            .size(12.0)
                            .color(palette.ink_muted),
                        );
                        render_blinking_cursor(ui, palette);
                    }
                });
        });
    }
}

pub fn matches_log_filter(line: &str, filter: LogLevelFilter, query_lower: &str) -> bool {
    if !query_lower.is_empty() && !line.to_lowercase().contains(query_lower) {
        return false;
    }
    match filter {
        LogLevelFilter::All => true,
        LogLevelFilter::Err => {
            line.contains("ERROR") || line.contains("Exception") || line.contains("FATAL")
        }
        LogLevelFilter::Warn => line.contains("WARN"),
        LogLevelFilter::Info => line.contains("INFO") || line.starts_with("[MUB]"),
    }
}

pub fn log_line_color(line: &str, palette: &Palette) -> Color32 {
    if line.contains("ERROR") || line.contains("Exception") || line.contains("FATAL") {
        palette.danger
    } else if line.contains("WARN") {
        palette.warn
    } else if line.starts_with("[MUB]") {
        palette.focus
    } else {
        palette.ink_dim
    }
}

pub fn render_blinking_cursor(ui: &mut egui::Ui, palette: &Palette) {
    let time = ui.input(|i| i.time);
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(550));
    let on = ((time * 1.8) as u64).is_multiple_of(2);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(">")
                .monospace()
                .size(12.0)
                .strong()
                .color(palette.focus),
        );
        if on {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(7.0, 13.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, palette.focus);
        }
    });
}
