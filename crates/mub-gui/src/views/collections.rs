use eframe::egui::{self, RichText};
use mub_core::{BotCollection, InstanceState, Profile, ProfileKind};

use crate::app::{ActiveView, MubApp, ToastTone};
use crate::widgets::theme::{self, ButtonTone, Palette};

impl MubApp {
    pub fn ui_collections(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("▸ BOT COLLECTIONS")
                            .monospace()
                            .size(16.0)
                            .strong()
                            .color(palette.bot),
                    );
                });
                ui.label(
                    RichText::new(
                        "Group bot instances into named collections with one-click 'Start All', 'Stop All', and batch mod updates.",
                    )
                    .monospace()
                    .size(11.5)
                    .color(palette.ink_muted),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "[+] NEW COLLECTION", ButtonTone::Cta).clicked()
                {
                    self.show_new_collection = !self.show_new_collection;
                }
            });
        });

        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        if self.show_new_collection {
            theme::term_raised(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    theme::section_header(ui, palette, "CREATE BOT COLLECTION", palette.bot);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "CLOSE", ButtonTone::Subtle).clicked() {
                            self.show_new_collection = false;
                        }
                    });
                });
                ui.add_space(6.0);
                egui::Grid::new("new_col_grid")
                    .num_columns(2)
                    .spacing([14.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("COLLECTION NAME")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_col_name)
                                .hint_text("e.g. FarmSquad")
                                .desired_width(280.0),
                        );
                        ui.end_row();

                        ui.label(
                            RichText::new("DESCRIPTION")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_col_desc)
                                .hint_text("Optional notes...")
                                .desired_width(360.0),
                        );
                        ui.end_row();

                        ui.label(
                            RichText::new("STAGGER DELAY (MS)")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_col_stagger)
                                .hint_text(format!(
                                    "default ({} ms)",
                                    self.settings.batch_launch_stagger_ms
                                ))
                                .desired_width(180.0),
                        );
                        ui.end_row();

                        ui.label(
                            RichText::new("INITIAL MEMBERS")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.checkbox(
                            &mut self.new_col_include_all_bots,
                            RichText::new("Auto-add all existing Bot profiles")
                                .monospace()
                                .size(11.5)
                                .color(palette.ink),
                        );
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, "CREATE COLLECTION", ButtonTone::Bot)
                        .clicked()
                    {
                        let name = self.new_col_name.trim().to_string();
                        if name.is_empty() {
                            self.push_toast(ToastTone::Danger, "Collection name cannot be empty");
                        } else if self.collections.find_by_name(&name).is_some() {
                            self.push_toast(
                                ToastTone::Danger,
                                format!("Collection '{name}' already exists"),
                            );
                        } else {
                            let mut col = BotCollection::new(&name);
                            col.description = self.new_col_desc.trim().to_string();
                            if let Ok(ms) = self.new_col_stagger.trim().parse::<u64>() {
                                col.stagger_ms = Some(ms);
                            }
                            if self.new_col_include_all_bots {
                                for p in &self.profiles.profiles {
                                    if p.kind == ProfileKind::Bot {
                                        col.add_profile(&p.id);
                                    }
                                }
                            }
                            self.collections.upsert(col);
                            self.save_collections();
                            self.new_col_name.clear();
                            self.new_col_desc.clear();
                            self.new_col_stagger.clear();
                            self.show_new_collection = false;
                            self.push_toast(ToastTone::Bot, format!("Created collection '{name}'"));
                        }
                    }
                });
            });
            ui.add_space(8.0);
        }

        if self.collections.collections.is_empty() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(28.0);
                    ui.label(
                        RichText::new("NO BOT COLLECTIONS YET")
                            .monospace()
                            .size(14.0)
                            .strong()
                            .color(palette.ink),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Click '[+] NEW COLLECTION' above (or ask an LLM via MCP) to group bots for one-click 'Start All'.",
                        )
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                    );
                    ui.add_space(28.0);
                });
            });
            return;
        }

        let mut start_col_id: Option<String> = None;
        let mut stop_col_id: Option<String> = None;
        let mut update_col_ids: Option<Vec<String>> = None;
        let mut delete_col_id: Option<String> = None;
        let mut launch_single: Option<Profile> = None;
        let mut stop_single: Option<String> = None;
        let mut open_logs: Option<String> = None;
        let mut toggle_member: Option<(String, String, bool)> = None;
        let mut add_all_bots_to: Option<String> = None;
        let mut save_edit_id: Option<String> = None;

        let cols_snapshot = self.collections.collections.clone();

        egui::ScrollArea::vertical().show(ui, |ui| {
            for col in &cols_snapshot {
                let running_in_col = col
                    .profile_ids
                    .iter()
                    .filter(|pid| {
                        self.statuses
                            .get(*pid)
                            .is_some_and(|s| s.state.is_active())
                    })
                    .count();
                let is_editing = self.editing_collection_id.as_deref() == Some(col.id.as_str());
                let stagger_eff = col.stagger_ms.unwrap_or(self.settings.batch_launch_stagger_ms);

                theme::term_surface(ui, palette, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&col.name)
                                        .monospace()
                                        .size(14.5)
                                        .strong()
                                        .color(palette.ink),
                                );
                                theme::term_badge(
                                    ui,
                                    &format!("{} BOTS", col.profile_ids.len()),
                                    palette.bot,
                                    palette.bot_bg,
                                );
                                if running_in_col > 0 {
                                    theme::term_badge(
                                        ui,
                                        &format!("{running_in_col} RUNNING"),
                                        palette.mr,
                                        palette.mr_bg,
                                    );
                                }
                                let launch_mode_label = if stagger_eff == 0 {
                                    "parallel".to_string()
                                } else {
                                    format!("stagger: {stagger_eff}ms")
                                };
                                ui.label(
                                    RichText::new(launch_mode_label)
                                        .monospace()
                                        .size(10.5)
                                        .color(palette.ink_muted),
                                );
                            });
                            if !col.description.trim().is_empty() {
                                ui.label(
                                    RichText::new(&col.description)
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                            }
                        });

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::term_button(ui, palette, "[×] DELETE", ButtonTone::Danger)
                                .clicked()
                            {
                                delete_col_id = Some(col.id.clone());
                            }
                            if theme::term_button(
                                ui,
                                palette,
                                if is_editing { "DONE" } else { "[✎] EDIT" },
                                if is_editing {
                                    ButtonTone::Focus
                                } else {
                                    ButtonTone::Secondary
                                },
                            )
                            .clicked()
                            {
                                if is_editing {
                                    self.editing_collection_id = None;
                                } else {
                                    self.editing_collection_id = Some(col.id.clone());
                                    self.edit_col_name = col.name.clone();
                                    self.edit_col_desc = col.description.clone();
                                    self.edit_col_stagger = col
                                        .stagger_ms
                                        .map(|v| v.to_string())
                                        .unwrap_or_default();
                                }
                            }
                            if ui
                                .add_enabled_ui(
                                    !self.fleet_updating && !col.profile_ids.is_empty(),
                                    |ui| {
                                        theme::term_button(
                                            ui,
                                            palette,
                                            if self.fleet_updating {
                                                "[↑] UPDATING..."
                                            } else {
                                                "[↑] UPDATE MODS"
                                            },
                                            ButtonTone::Warn,
                                        )
                                    },
                                )
                                .inner
                                .on_hover_text(
                                    "Update mods for all stopped bots in this collection (deduplicated)",
                                )
                                .clicked()
                            {
                                update_col_ids = Some(col.profile_ids.clone());
                            }
                            if running_in_col > 0
                                && theme::term_button(
                                    ui,
                                    palette,
                                    "[■] STOP ALL",
                                    ButtonTone::Danger,
                                )
                                .clicked()
                            {
                                stop_col_id = Some(col.id.clone());
                            }
                            if theme::term_button(ui, palette, "[▶▶] START ALL", ButtonTone::Bot)
                                .clicked()
                            {
                                start_col_id = Some(col.id.clone());
                            }
                        });
                    });

                    if is_editing {
                        ui.add_space(8.0);
                        theme::term_raised(ui, palette, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("NAME:")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.edit_col_name)
                                        .desired_width(160.0),
                                );
                                ui.label(
                                    RichText::new("DESC:")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.edit_col_desc)
                                        .desired_width(200.0),
                                );
                                ui.label(
                                    RichText::new("STAGGER MS:")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.edit_col_stagger)
                                        .hint_text("default")
                                        .desired_width(70.0),
                                );
                                if theme::term_button(ui, palette, "SAVE", ButtonTone::Cta)
                                    .clicked()
                                {
                                    save_edit_id = Some(col.id.clone());
                                }
                                if theme::term_button(
                                    ui,
                                    palette,
                                    "+ ALL BOTS",
                                    ButtonTone::Bot,
                                )
                                .clicked()
                                {
                                    add_all_bots_to = Some(col.id.clone());
                                }
                            });

                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("MEMBERS (CLICK TO TOGGLE):")
                                    .monospace()
                                    .size(10.5)
                                    .color(palette.ink_muted),
                            );
                            ui.horizontal_wrapped(|ui| {
                                for p in &self.profiles.profiles {
                                    let included = col.profile_ids.iter().any(|id| id == &p.id);
                                    let acc = p
                                        .account_id
                                        .as_deref()
                                        .and_then(|id| self.accounts.get(id))
                                        .map(|a| a.username.as_str())
                                        .unwrap_or("UNASSIGNED");
                                    let lbl = if included {
                                        format!("[✓] {} ({acc})", p.name)
                                    } else {
                                        format!("[ ] {} ({acc})", p.name)
                                    };
                                    let tone = if included {
                                        ButtonTone::Bot
                                    } else {
                                        ButtonTone::Subtle
                                    };
                                    if theme::term_button(ui, palette, &lbl, tone).clicked() {
                                        toggle_member =
                                            Some((col.id.clone(), p.id.clone(), !included));
                                    }
                                }
                            });
                        });
                    }

                    if !col.profile_ids.is_empty() {
                        ui.add_space(6.0);
                        for pid in &col.profile_ids {
                            let Some(p) = self.profiles.get(pid) else {
                                continue;
                            };
                            let acc = p
                                .account_id
                                .as_deref()
                                .and_then(|id| self.accounts.get(id))
                                .map(|a| a.username.as_str())
                                .unwrap_or("UNASSIGNED");
                            let st = self.statuses.get(&p.id);
                            let active = st.is_some_and(|s| s.state.is_active());
                            let state_str = match st.map(|s| &s.state) {
                                Some(InstanceState::Preparing) => "PREPARING",
                                Some(InstanceState::Running) => "RUNNING",
                                Some(InstanceState::Restarting { .. }) => "RESTARTING",
                                Some(InstanceState::Failed { .. }) => "FAILED",
                                _ => "IDLE",
                            };

                            theme::term_row(ui, palette, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&p.name)
                                            .monospace()
                                            .size(12.0)
                                            .strong()
                                            .color(palette.ink),
                                    );
                                    ui.label(
                                        RichText::new(format!("· {acc}"))
                                            .monospace()
                                            .size(11.0)
                                            .color(if acc == "UNASSIGNED" {
                                                palette.danger
                                            } else {
                                                palette.player
                                            }),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "· {} · {}",
                                            p.mc_version, p.mod_loader
                                        ))
                                        .monospace()
                                        .size(10.5)
                                        .color(palette.ink_muted),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if theme::term_button(
                                                ui,
                                                palette,
                                                "LOGS",
                                                ButtonTone::Subtle,
                                            )
                                            .clicked()
                                            {
                                                open_logs = Some(p.id.clone());
                                            }
                                            if active {
                                                if theme::term_button(
                                                    ui,
                                                    palette,
                                                    "[■] STOP",
                                                    ButtonTone::Danger,
                                                )
                                                .clicked()
                                                {
                                                    stop_single = Some(p.id.clone());
                                                }
                                            } else if theme::term_button(
                                                ui,
                                                palette,
                                                "[▶] START",
                                                ButtonTone::Focus,
                                            )
                                            .clicked()
                                            {
                                                launch_single = Some(p.clone());
                                            }
                                            ui.label(
                                                RichText::new(state_str)
                                                    .monospace()
                                                    .size(10.5)
                                                    .color(if active {
                                                        palette.mr
                                                    } else {
                                                        palette.ink_muted
                                                    }),
                                            );
                                        },
                                    );
                                });
                            });
                            ui.add_space(2.0);
                        }
                    }
                });
                ui.add_space(8.0);
            }
        });

        if let Some(cid) = start_col_id {
            self.launch_collection(&cid);
        }
        if let Some(cid) = stop_col_id {
            self.stop_collection(&cid);
        }
        if let Some(ids) = update_col_ids {
            self.trigger_fleet_mod_update(ctx, ids);
        }
        if let Some(cid) = delete_col_id {
            self.collections.remove(&cid);
            self.save_collections();
            if self.editing_collection_id.as_deref() == Some(cid.as_str()) {
                self.editing_collection_id = None;
            }
        }
        if let Some(p) = launch_single {
            self.launch_profiles(vec![p]);
        }
        if let Some(pid) = stop_single {
            self.stop_profile(pid);
        }
        if let Some(pid) = open_logs {
            self.console_profile_id = Some(pid);
            self.active_view = ActiveView::Console;
        }
        if let Some((cid, pid, add)) = toggle_member {
            if let Some(c) = self.collections.get_mut(&cid) {
                if add {
                    c.add_profile(pid);
                } else {
                    c.remove_profile(&pid);
                }
            }
            self.save_collections();
        }
        if let Some(cid) = add_all_bots_to {
            if let Some(c) = self.collections.get_mut(&cid) {
                for p in &self.profiles.profiles {
                    if p.kind == ProfileKind::Bot {
                        c.add_profile(&p.id);
                    }
                }
            }
            self.save_collections();
        }
        if let Some(cid) = save_edit_id {
            if let Some(c) = self.collections.get_mut(&cid) {
                let n = self.edit_col_name.trim();
                if !n.is_empty() {
                    c.name = n.to_string();
                }
                c.description = self.edit_col_desc.trim().to_string();
                c.stagger_ms = self.edit_col_stagger.trim().parse::<u64>().ok();
            }
            self.save_collections();
            self.push_toast(ToastTone::Focus, "Collection updated");
        }
    }
}
