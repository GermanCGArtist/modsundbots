use eframe::egui::{self, RichText};
use mub_core::{Profile, ProfileKind};

use super::{InstanceAction, InstanceDetailState};
use crate::app::{AppCtx, ToastTone};
use crate::widgets::theme::{self, ButtonTone};
use crate::widgets::version_picker::{LoaderChoice, LoaderPickerState, McPickerState};

impl InstanceDetailState {
    pub(super) fn ui_settings_tab(
        &mut self,
        ui: &mut egui::Ui,
        app: &mut AppCtx<'_>,
        profile: &Profile,
        is_active: bool,
        actions: &mut Vec<InstanceAction>,
    ) {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let accounts = app.accounts;
        let detected_javas = app.detected_javas;
        let version_cache = &mut *app.version_cache;
        let Some(draft) = self.draft.as_mut() else {
            return;
        };

        version_cache.ensure_mc_loaded(rt, ctx);
        version_cache.ensure_loader_loaded(rt, ctx, &draft.mc_version, draft.loader_choice);

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.columns(2, |cols| {
                // Left column: Identity & Runtime
                cols[0].vertical(|ui| {
                    theme::section_header(ui, palette, "IDENTITY & RUNTIME", palette.focus);
                    ui.horizontal_wrapped(|ui| {
                        if let Some(Err(error)) = crate::widgets::profile_image::controls(ui, app.paths, profile) {
                            actions.push(InstanceAction::Toast(ToastTone::Danger, format!("Could not change profile picture: {error}")));
                        }
                    });
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("PROFILE NAME")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.name)
                            .font(egui::FontId::monospace(12.0))
                            .desired_width(ui.available_width()),
                    );
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("KIND")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.horizontal(|ui| {
                                if theme::term_button(
                                    ui,
                                    palette,
                                    "PLAYER",
                                    if draft.kind == ProfileKind::Player {
                                        ButtonTone::Player
                                    } else {
                                        ButtonTone::Subtle
                                    },
                                )
                                .clicked()
                                {
                                    draft.kind = ProfileKind::Player;
                                }
                                if theme::term_button(
                                    ui,
                                    palette,
                                    "BOT",
                                    if draft.kind == ProfileKind::Bot {
                                        ButtonTone::Bot
                                    } else {
                                        ButtonTone::Subtle
                                    },
                                )
                                .clicked()
                                {
                                    draft.kind = ProfileKind::Bot;
                                }
                            });
                        });
                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("GROUP TAG")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.group)
                                    .hint_text("e.g. BOT-SWARM")
                                    .font(egui::FontId::monospace(12.0))
                                    .desired_width(140.0),
                            );
                        });
                    });
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("MINECRAFT VERSION (LIVE MOJANG)")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if version_cache.render_mc_picker(
                        ui,
                        palette,
                        rt,
                        McPickerState {
                            id_salt: "inst_set_mc",
                            mc_version: &mut draft.mc_version,
                            show_snapshots: &mut draft.show_snapshots,
                            search: &mut draft.mc_search,
                        },
                    ) {
                        draft.loader_version.clear();
                        version_cache.ensure_loader_loaded(
                            rt,
                            ctx,
                            &draft.mc_version,
                            draft.loader_choice,
                        );
                    }
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("MOD LOADER (LIVE VERSIONS)")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    version_cache.render_loader_picker(
                        ui,
                        palette,
                        rt,
                        LoaderPickerState {
                            id_salt: "inst_set_loader",
                            mc_version: &draft.mc_version,
                            choice: &mut draft.loader_choice,
                            loader_version: &mut draft.loader_version,
                            allow_forge_preserve: true,
                        },
                    );
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("ASSIGNED ACCOUNT")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    let acc_label = draft
                        .account_id
                        .as_deref()
                        .and_then(|id| accounts.get(id))
                        .map(|a| format!("{} ({})", a.username, a.role))
                        .unwrap_or_else(|| "<None>".to_string());
                    egui::ComboBox::from_id_salt("inst_set_acc")
                        .selected_text(acc_label)
                        .width(ui.available_width().min(280.0))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut draft.account_id, None, "<None>");
                            for a in &accounts.accounts {
                                ui.selectable_value(
                                    &mut draft.account_id,
                                    Some(a.id.clone()),
                                    format!("{} ({})", a.username, a.role),
                                );
                            }
                        });
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("QUICK-CONNECT SERVER")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.quick_connect)
                            .hint_text("host:port")
                            .font(egui::FontId::monospace(12.0))
                            .desired_width(ui.available_width()),
                    );
                });

                // Right column: JVM & Window
                cols[1].vertical(|ui| {
                    theme::section_header(ui, palette, "JVM & WINDOW", palette.meta);
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("MEMORY (MIN / MAX MB)")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::DragValue::new(&mut draft.memory_min_mb)
                                .range(128..=16384)
                                .speed(64),
                        );
                        ui.label(RichText::new("..").monospace().color(palette.ink_muted));
                        ui.add(
                            egui::DragValue::new(&mut draft.memory_max_mb)
                                .range(256..=32768)
                                .speed(128),
                        );
                    });
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("JAVA OVERRIDE")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    let java_combo_label = if draft.java_override.trim().is_empty() {
                        "Auto (Resolve per MC version)".to_string()
                    } else {
                        draft.java_override.clone()
                    };
                    egui::ComboBox::from_id_salt("inst_set_java")
                        .selected_text(java_combo_label)
                        .width(ui.available_width().min(340.0))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut draft.java_override,
                                String::new(),
                                "Auto (Resolve per MC version)",
                            );
                            for j in detected_javas {
                                let p_str = j.path.to_string_lossy().into_owned();
                                ui.selectable_value(
                                    &mut draft.java_override,
                                    p_str.clone(),
                                    format!("Java {} ({} {})", j.major, j.vendor, j.version),
                                );
                            }
                        });
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.java_override)
                            .hint_text("Leave empty for Auto, or paste custom java path")
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(ui.available_width()),
                    );
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("EXTRA JVM FLAGS")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.jvm_args_text)
                            .hint_text("-XX:+UseZGC -XX:+ZGenerational")
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(ui.available_width()),
                    );
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("WINDOW RESOLUTION (W × H)")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.horizontal(|ui| {
                        theme::term_toggle(
                            ui,
                            palette,
                            &mut draft.use_resolution,
                            "CUSTOM",
                            palette.focus,
                        );
                        if draft.use_resolution {
                            ui.add(
                                egui::DragValue::new(&mut draft.res_width)
                                    .range(320..=7680)
                                    .speed(10),
                            );
                            ui.label(RichText::new("×").monospace().color(palette.ink_muted));
                            ui.add(
                                egui::DragValue::new(&mut draft.res_height)
                                    .range(240..=4320)
                                    .speed(10),
                            );
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        theme::term_toggle(
                            ui,
                            palette,
                            &mut draft.hide_window,
                            "HIDE WINDOW (watch on WALL)",
                            palette.bot,
                        )
                        .on_hover_text(
                            "The game window never shows on the desktop or taskbar; see it on the WALL tab and click it to play. Default: on for bots.",
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        theme::term_toggle(
                            ui,
                            palette,
                            &mut draft.auto_restart,
                            "AUTO-RESTART (invalid session / crash)",
                            palette.warn,
                        )
                        .on_hover_text(
                            "Automatically stop, refresh the Microsoft auth token, and relaunch if Minecraft logs an Invalid session / restart error or exits with a non-zero crash code.",
                        );
                    });
                });
            });

            ui.add_space(12.0);
            theme::term_divider(ui, palette);

            let loader_valid = draft.loader_choice == LoaderChoice::Vanilla
                || !draft.loader_version.trim().is_empty();
            let can_save = !draft.name.trim().is_empty() && loader_valid;

            ui.horizontal(|ui| {
                if self.confirm_delete {
                    ui.label(
                        RichText::new("Confirm delete?")
                            .monospace()
                            .strong()
                            .color(palette.danger),
                    );
                    theme::term_toggle(
                        ui,
                        palette,
                        &mut self.delete_disk_files,
                        "Also delete instance folder on disk",
                        palette.danger,
                    );
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        self.confirm_delete = false;
                    }
                    if theme::term_button(ui, palette, "CONFIRM DELETE", ButtonTone::Danger)
                        .clicked()
                    {
                        self.confirm_delete = false;
                        actions.push(InstanceAction::ProfileDeleted {
                            id: profile.id.clone(),
                            delete_files: self.delete_disk_files,
                        });
                    }
                } else {
                    if ui
                        .add_enabled_ui(!is_active, |ui| {
                            theme::term_button(ui, palette, "DELETE INSTANCE", ButtonTone::Danger)
                        })
                        .inner
                        .clicked()
                    {
                        self.confirm_delete = true;
                    }
                    if is_active {
                        ui.label(
                            RichText::new("Stop instance before deleting.")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled_ui(can_save, |ui| {
                            theme::term_button(ui, palette, "SAVE CHANGES", ButtonTone::Cta)
                        })
                        .inner
                        .clicked()
                    {
                        let mut updated = profile.clone();
                        updated.name = draft.name.trim().to_string();
                        updated.kind = draft.kind;
                        updated.group = {
                            let g = draft.group.trim();
                            if g.is_empty() {
                                None
                            } else {
                                Some(g.to_string())
                            }
                        };
                        updated.mc_version = draft.mc_version.trim().to_string();
                        updated.mod_loader =
                            draft.loader_choice.to_mod_loader(&draft.loader_version);
                        updated.account_id = draft.account_id.clone();
                        updated.memory_min_mb = draft.memory_min_mb.min(draft.memory_max_mb);
                        updated.memory_max_mb = draft.memory_max_mb.max(draft.memory_min_mb);
                        updated.java_path = {
                            let j = draft.java_override.trim();
                            if j.is_empty() {
                                None
                            } else {
                                Some(j.to_string())
                            }
                        };
                        updated.jvm_args = draft
                            .jvm_args_text
                            .split_whitespace()
                            .map(ToString::to_string)
                            .collect();
                        updated.resolution = if draft.use_resolution {
                            Some((draft.res_width, draft.res_height))
                        } else {
                            None
                        };
                        // Store only a deviation from the kind's default, so changing the kind later
                        // still picks the right default.
                        let kind_default = matches!(draft.kind, ProfileKind::Bot);
                        updated.hide_window =
                            (draft.hide_window != kind_default).then_some(draft.hide_window);
                        updated.auto_restart = draft.auto_restart;
                        updated.quick_connect = {
                            let qc = draft.quick_connect.trim();
                            if qc.is_empty() {
                                None
                            } else {
                                Some(qc.to_string())
                            }
                        };
                        actions.push(InstanceAction::ProfileUpdated(updated));
                        actions.push(InstanceAction::Toast(
                            ToastTone::Focus,
                            format!("Saved settings for '{}'", draft.name.trim()),
                        ));
                    }
                    if !loader_valid {
                        ui.label(
                            RichText::new("Select a loader version before saving.")
                                .monospace()
                                .size(11.0)
                                .color(palette.warn),
                        );
                    }
                });
            });
        });
    }
}
