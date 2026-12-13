use eframe::egui::{self, Margin, RichText};
use mub_core::InstanceState;

use crate::app::{MubApp, ToastTone};
use crate::views::instance_detail::{
    LogLevelFilter, log_line_color, matches_log_filter, render_blinking_cursor,
};
use crate::widgets::theme::{self, ButtonTone, Palette};

impl MubApp {
    pub fn ui_console(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        if self
            .console_profile_id
            .as_deref()
            .and_then(|id| self.profiles.get(id))
            .is_none()
        {
            self.console_profile_id = self.profiles.profiles.first().map(|p| p.id.clone());
        }

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("LIVE CONSOLE")
                    .monospace()
                    .size(16.0)
                    .strong()
                    .color(palette.ink),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(pid) = self.console_profile_id.clone()
                    && theme::term_button(ui, palette, "DIAGNOSTICS", ButtonTone::Focus)
                        .on_hover_text("Copy system, Java, mod list & recent log bundle")
                        .clicked()
                {
                    self.copy_profile_diagnostics(ui.ctx(), &pid);
                }
                if let Some(pid) = &self.console_profile_id
                    && let Some(st) = self.statuses.get(pid)
                    && theme::term_button(ui, palette, "COPY", ButtonTone::Secondary).clicked()
                {
                    let joined = st.logs.iter().cloned().collect::<Vec<_>>().join("\n");
                    ui.ctx().copy_text(joined);
                    self.push_toast(
                        ToastTone::Focus,
                        format!("Copied {} log lines to clipboard", st.logs.len()),
                    );
                }
                if let Some(pid) = self.console_profile_id.clone()
                    && theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked()
                {
                    let mgr = self.manager.clone();
                    self.rt.spawn(async move {
                        mgr.clear_logs(&pid).await;
                    });
                }

                for (lvl, lbl, tone) in [
                    (LogLevelFilter::Err, "ERR", ButtonTone::Danger),
                    (LogLevelFilter::Warn, "WARN", ButtonTone::Warn),
                    (LogLevelFilter::Info, "INFO", ButtonTone::Player),
                    (LogLevelFilter::All, "ALL", ButtonTone::Focus),
                ] {
                    let active = self.console_filter == lvl;
                    if theme::term_button(
                        ui,
                        palette,
                        lbl,
                        if active { tone } else { ButtonTone::Subtle },
                    )
                    .clicked()
                    {
                        self.console_filter = lvl;
                    }
                }

                theme::term_search_bar(
                    ui,
                    palette,
                    &mut self.console_search,
                    "/",
                    "filter...",
                    150.0,
                );

                let sel_label = self
                    .console_profile_id
                    .as_deref()
                    .and_then(|id| self.profiles.get(id))
                    .map(|p| {
                        let running = matches!(
                            self.statuses.get(&p.id).map(|s| &s.state),
                            Some(InstanceState::Running)
                        );
                        format!("{} {}", if running { "●" } else { "○" }, p.name)
                    })
                    .unwrap_or_else(|| "<Select instance>".to_string());

                egui::ComboBox::from_id_salt("console_instance_select")
                    .width(170.0)
                    .selected_text(sel_label)
                    .show_ui(ui, |ui| {
                        for p in &self.profiles.profiles {
                            let running = matches!(
                                self.statuses.get(&p.id).map(|s| &s.state),
                                Some(InstanceState::Running)
                            );
                            ui.selectable_value(
                                &mut self.console_profile_id,
                                Some(p.id.clone()),
                                format!("{} {}", if running { "●" } else { "○" }, p.name),
                            );
                        }
                    });
            });
        });
        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        let selected_status = self
            .console_profile_id
            .as_deref()
            .and_then(|id| self.statuses.get(id));
        let is_running = selected_status
            .map(|s| matches!(s.state, InstanceState::Running))
            .unwrap_or(false);
        let title = selected_status
            .map(|s| format!("{} ({})", s.profile_name, s.account_name))
            .unwrap_or_else(|| {
                self.console_profile_id
                    .as_deref()
                    .and_then(|id| self.profiles.get(id))
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "No instance selected".to_string())
            });
        let q = self.console_search.trim().to_lowercase();

        theme::term_box(ui, palette.bg, palette.border_hi, Margin::same(0), |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(ui.available_height());

            theme::term_box(
                ui,
                palette.panel,
                palette.border,
                Margin::symmetric(12, 6),
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("● STREAMING stdout/stderr — {title}"))
                                .monospace()
                                .size(11.5)
                                .color(if is_running {
                                    palette.mr
                                } else {
                                    palette.ink_muted
                                }),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let count = selected_status.map(|s| s.logs.len()).unwrap_or(0);
                            ui.label(
                                RichText::new(format!("{count} / 2000 LINES · AUTO-SCROLL ON"))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                        });
                    });
                },
            );

            egui::Frame::NONE
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_height(ui.available_height());

                    if let Some(st) = selected_status {
                        egui::ScrollArea::vertical()
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &st.logs {
                                    if !matches_log_filter(line, self.console_filter, &q) {
                                        continue;
                                    }
                                    let col = log_line_color(line, palette);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(line).monospace().size(12.0).color(col),
                                        )
                                        .wrap(),
                                    );
                                }
                                render_blinking_cursor(ui, palette);
                            });
                    } else {
                        ui.label(
                            RichText::new(
                                "Select and launch an instance to stream stdout/stderr here.",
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
