use eframe::egui::{self, RichText};
use mub_core::{
    CacheKind, CurseForgeClient, app_version, detect_java_installations, format_bytes,
    open_in_file_manager, spawn_updated_relaunch_at,
};

use crate::app::{BgEvent, CfKeyStatus, MubApp, ToastTone};
use crate::widgets::theme::{self, ButtonTone, Palette};

impl MubApp {
    pub fn ui_config(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        ui.label(
            RichText::new("CONFIGURATION")
                .monospace()
                .size(16.0)
                .strong()
                .color(palette.ink),
        );
        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            self.render_app_updates_card(ui, ctx, palette);
            ui.add_space(8.0);
            egui::CollapsingHeader::new("Appearance").show(ui, |ui| {
                self.ui_appearance(ui, ctx, palette);
            });
            egui::CollapsingHeader::new("Integrations").show(ui, |ui| {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            theme::section_header(ui, palette, "CURSEFORGE API v1", palette.cf);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    match self.cf_key_status {
                                        CfKeyStatus::Valid => {
                                            theme::term_badge(
                                                ui,
                                                "CONNECTED",
                                                palette.mr,
                                                palette.mr_bg,
                                            );
                                        }
                                        CfKeyStatus::Testing => {
                                            theme::term_badge(
                                                ui,
                                                "TESTING...",
                                                palette.focus,
                                                palette.focus_bg,
                                            );
                                        }
                                        CfKeyStatus::Invalid => {
                                            theme::term_badge(
                                                ui,
                                                "INVALID KEY",
                                                palette.danger,
                                                palette.danger_bg,
                                            );
                                        }
                                        CfKeyStatus::Untested => {
                                            theme::term_badge(
                                                ui,
                                                "KEY SET",
                                                palette.cf,
                                                palette.cf_bg,
                                            );
                                        }
                                        CfKeyStatus::Unset => {
                                            theme::term_badge(
                                                ui,
                                                "NOT SET",
                                                palette.warn,
                                                palette.warn_bg,
                                            );
                                        }
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("API KEY (x-api-key or env MUB_CURSEFORGE_API_KEY)")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.settings.curseforge_api_key)
                                    .password(!self.show_cf_key)
                                    .hint_text("paste CurseForge API v1 key...")
                                    .font(egui::FontId::monospace(12.0))
                                    .desired_width((ui.available_width() - 140.0).max(100.0)),
                            );
                            if resp.changed() {
                                self.cf_key_status =
                                    if self.settings.effective_curseforge_api_key().is_some() {
                                        CfKeyStatus::Untested
                                    } else {
                                        CfKeyStatus::Unset
                                    };
                                self.mods_view.invalidate_catalog();
                            }

                            let eye_lbl = if self.show_cf_key { "HIDE" } else { "SHOW" };
                            if theme::term_button(ui, palette, eye_lbl, ButtonTone::Secondary)
                                .clicked()
                            {
                                self.show_cf_key = !self.show_cf_key;
                            }

                            let testing = self.cf_key_status == CfKeyStatus::Testing;
                            if ui
                                .add_enabled_ui(!testing, |ui| {
                                    theme::term_button(ui, palette, "TEST", ButtonTone::CurseForge)
                                })
                                .inner
                                .clicked()
                            {
                                if let Some(key) = self.settings.effective_curseforge_api_key() {
                                    self.cf_key_status = CfKeyStatus::Testing;
                                    let tx = self.tx.clone();
                                    let ctx = ctx.clone();
                                    self.rt.spawn(async move {
                                        let client = CurseForgeClient::new(key);
                                        let res = client
                                            .test_api_key()
                                            .await
                                            .map_err(|e| e.to_string());
                                        let _ = tx.send(BgEvent::CfKeyTested(res));
                                        ctx.request_repaint();
                                    });
                                } else {
                                    self.cf_key_status = CfKeyStatus::Unset;
                                    self.push_toast(
                                        ToastTone::Warn,
                                        "Enter a CurseForge API key or set MUB_CURSEFORGE_API_KEY first.",
                                    );
                                }
                            }
                        });
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "Unlocks CurseForge mod/modpack/shader search, Murmur2 fingerprint update checks, and CF .zip pack import.",
                            )
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                        );
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Get key:")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.hyperlink_to(
                                RichText::new("https://console.curseforge.com/")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.player),
                                "https://console.curseforge.com/",
                            );
                        });

                        ui.add_space(10.0);
                        theme::term_divider(ui, palette);
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            theme::section_header(
                                ui,
                                palette,
                                "GITHUB API TOKEN (RELEASES & MODS)",
                                palette.meta,
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if self.settings.effective_github_update_token().is_some() {
                                        theme::term_badge(
                                            ui,
                                            "TOKEN SET",
                                            palette.mr,
                                            palette.mr_bg,
                                        );
                                    } else {
                                        theme::term_badge(
                                            ui,
                                            "ANON RATE",
                                            palette.ink_muted,
                                            palette.surface,
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("PAT (or env MUB_GITHUB_TOKEN / GH_TOKEN)")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_space(3.0);
                        ui.horizontal(|ui| {
                            let gh_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.settings.github_update_token)
                                    .password(!self.show_gh_token)
                                    .hint_text("ghp_... or github_pat_... (avoids 60 req/hr cap)")
                                    .font(egui::FontId::monospace(12.0))
                                    .desired_width((ui.available_width() - 80.0).max(120.0)),
                            );
                            if gh_resp.changed() {
                                self.mods_view.invalidate_catalog();
                            }
                            let eye_lbl = if self.show_gh_token { "HIDE" } else { "SHOW" };
                            if theme::term_button(ui, palette, eye_lbl, ButtonTone::Secondary)
                                .clicked()
                            {
                                self.show_gh_token = !self.show_gh_token;
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Raises GitHub API rate limit to 5,000 req/hr for Baritone/GitHub mod updates & app self-updates.",
                            )
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                        );
                    });
                    ui.add_space(10.0);
                    self.render_mcp_config_card(ui, palette);
            });
            egui::CollapsingHeader::new("Java and swarm").show(ui, |ui| {
                    theme::term_surface(ui, palette, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            theme::section_header(
                                ui,
                                palette,
                                "JAVA & SWARM ENGINE",
                                palette.meta,
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let lbl = if self.detecting_javas {
                                        "[↻] SCANNING..."
                                    } else {
                                        "[↻] AUTO-DETECT"
                                    };
                                    if ui
                                        .add_enabled_ui(!self.detecting_javas, |ui| {
                                            theme::term_button(
                                                ui,
                                                palette,
                                                lbl,
                                                ButtonTone::Player,
                                            )
                                        })
                                        .inner
                                        .clicked()
                                    {
                                        self.detecting_javas = true;
                                        let tx = self.tx.clone();
                                        let ctx = ctx.clone();
                                        self.rt.spawn(async move {
                                            let javas =
                                                tokio::task::spawn_blocking(detect_java_installations)
                                                    .await
                                                    .unwrap_or_default();
                                            let _ = tx.send(BgEvent::JavasDetected(javas));
                                            ctx.request_repaint();
                                        });
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // Shared Data Directory + [DIR] OPEN
                        ui.label(
                            RichText::new("SHARED DATA DIRECTORY")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            let path_w = (ui.available_width() - 108.0).max(100.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(path_w, 20.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(self.paths.root().display().to_string())
                                                .monospace()
                                                .size(11.5)
                                                .color(palette.meta),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if theme::term_button(
                                        ui,
                                        palette,
                                        "[DIR] OPEN",
                                        ButtonTone::Secondary,
                                    )
                                    .clicked()
                                    {
                                        let _ = open_in_file_manager(self.paths.root());
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        if !self.detected_javas.is_empty() {
                            let mut seen = std::collections::HashSet::new();
                            let unique_javas: Vec<_> = self
                                .detected_javas
                                .iter()
                                .filter(|j| {
                                    let key = (
                                        j.major,
                                        j.vendor.to_ascii_lowercase(),
                                        j.version.to_ascii_lowercase(),
                                    );
                                    seen.insert(key)
                                })
                                .collect();
                            ui.label(
                                RichText::new(format!(
                                    "DETECTED RUNTIMES ({}) — CLICK TO APPLY AS DEFAULT",
                                    unique_javas.len()
                                ))
                                .monospace()
                                .size(10.5)
                                .color(palette.ink_muted),
                            );
                            let mut picked_java: Option<(String, u32, String)> = None;
                            egui::ScrollArea::vertical()
                                .id_salt("config_detected_javas")
                                .max_height(152.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    for j in unique_javas {
                                        let j_path = j.path.to_string_lossy().into_owned();
                                        let is_cur = self.settings.default_java_path == j_path;
                                        theme::term_row(ui, palette, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                let lbl_w =
                                                    (ui.available_width() - 90.0).max(100.0);
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(lbl_w, 20.0),
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(format!(
                                                                    "JAVA {} · {} {}",
                                                                    j.major, j.vendor, j.version
                                                                ))
                                                                .monospace()
                                                                .size(11.0)
                                                                .strong()
                                                                .color(palette.ink),
                                                            )
                                                            .truncate(),
                                                        );
                                                    },
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        if theme::term_button(
                                                            ui,
                                                            palette,
                                                            if is_cur { "ACTIVE" } else { "USE" },
                                                            if is_cur {
                                                                ButtonTone::Focus
                                                            } else {
                                                                ButtonTone::Secondary
                                                            },
                                                        )
                                                        .clicked()
                                                        {
                                                            picked_java = Some((
                                                                j_path.clone(),
                                                                j.major,
                                                                j.version.clone(),
                                                            ));
                                                        }
                                                    },
                                                );
                                            });
                                        });
                                        ui.add_space(2.0);
                                    }
                                });
                            if let Some((path, major, ver)) = picked_java {
                                self.settings.default_java_path = path;
                                self.push_toast(
                                    ToastTone::Player,
                                    format!("Default Java -> Java {major} ({ver})"),
                                );
                            }
                            ui.add_space(4.0);
                        }

                        ui.label(
                            RichText::new("DEFAULT JAVA PATH")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings.default_java_path)
                                .font(egui::FontId::monospace(11.5))
                                .desired_width(ui.available_width()),
                        );
                        ui.add_space(6.0);

                        ui.label(
                            RichText::new("MSA CLIENT ID")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings.msa_client_id)
                                .font(egui::FontId::monospace(11.5))
                                .desired_width(ui.available_width()),
                        );
                        ui.add_space(6.0);

                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("BATCH STAGGER (MS)")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                                ui.add(
                                    egui::DragValue::new(&mut self.settings.batch_launch_stagger_ms)
                                        .speed(50),
                                );
                            });
                            ui.add_space(16.0);
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new("MAX CONCURRENT DL")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                );
                                ui.add(
                                    egui::DragValue::new(
                                        &mut self.settings.max_concurrent_downloads,
                                    )
                                    .range(1..=64),
                                );
                            });
                        });
                        ui.add_space(6.0);
                        theme::term_toggle(
                            ui,
                            palette,
                            &mut self.settings.check_updates_on_startup,
                            "Check for app updates on startup",
                            palette.focus,
                        );

                        ui.add_space(10.0);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::term_button(ui, palette, "SAVE CONFIG", ButtonTone::Cta)
                                .clicked()
                            {
                                self.settings.theme_palette = self.theme_preset.id().to_string();
                                match self.try_save_settings() {
                                    Ok(()) => {
                                        self.mods_view.invalidate_catalog();
                                        self.push_toast(
                                            ToastTone::Focus,
                                            "Configuration saved to settings.json",
                                        );
                                    }
                                    Err(e) => {
                                        self.push_toast(
                                            ToastTone::Danger,
                                            format!("Failed to save settings: {e}"),
                                        );
                                    }
                                }
                            }
                        });
                    });
            });
            egui::CollapsingHeader::new("Storage & cache").show(ui, |ui| {
                self.render_storage_cache_card(ui, ctx, palette);
            });
            egui::CollapsingHeader::new("External packages").show(ui, |ui| {
                self.render_external_packages_card(ui, ctx, palette);
            });
        });
    }

    fn render_mcp_config_card(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        let exe_path = std::env::current_exe()
            .ok()
            .and_then(|p| {
                p.parent()
                    .map(|d| d.join(if cfg!(windows) { "mub.exe" } else { "mub" }))
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "mub".to_string());

        let escaped = exe_path.replace('\\', "\\\\");
        let snippet = format!(
            "{{\n  \"mcpServers\": {{\n    \"modsundbots\": {{\n      \"command\": \"{escaped}\",\n      \"args\": [\"mcp\"]\n    }}\n  }}\n}}"
        );

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            theme::section_header(ui, palette, "MCP SERVER (LLM AUTOMATION)", palette.focus);
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Control ModsUndBots from Claude, Cursor, Antigravity, or any MCP client (`mub mcp` over stdio). Changes sync live into the GUI.",
                )
                .monospace()
                .size(11.0)
                .color(palette.ink_muted),
            );
            ui.add_space(6.0);
            theme::term_raised(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(&snippet)
                        .monospace()
                        .size(11.0)
                        .color(palette.ink),
                );
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if theme::term_button(ui, palette, "COPY MCP CONFIG JSON", ButtonTone::Focus)
                    .clicked()
                {
                    ui.ctx().copy_text(snippet);
                    self.push_toast(
                        ToastTone::Focus,
                        "Copied MCP server config JSON to clipboard",
                    );
                }
            });
        });
    }

    fn render_storage_cache_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
    ) {
        if self.cache_report.is_none() && !self.scanning_cache && !self.clearing_cache {
            self.trigger_cache_scan(ctx);
        }

        let instances_active = self.statuses.values().any(|s| s.state.is_active());
        let archive_busy = self.archive.job_running || self.archive.has_active_map_work();
        let busy = self.scanning_cache || self.clearing_cache;

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(ui, palette, "STORAGE & CACHE", palette.meta);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let scan_lbl = if self.scanning_cache {
                        "[↻] SCANNING..."
                    } else {
                        "[↻] SCAN"
                    };
                    if ui
                        .add_enabled_ui(!busy, |ui| {
                            theme::term_button(ui, palette, scan_lbl, ButtonTone::Secondary)
                        })
                        .inner
                        .clicked()
                    {
                        self.trigger_cache_scan(ctx);
                    }
                    if let Some(report) = &self.cache_report {
                        theme::term_badge(
                            ui,
                            &format_bytes(report.total_bytes),
                            palette.ink,
                            palette.surface,
                        );
                    }
                });
            });
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Never touches profiles, saves, mods, replays, rebuilt worlds, accounts, or downloaded game/Java/tool files.",
                )
                .monospace()
                .size(10.5)
                .color(palette.ink_muted),
            );
            ui.add_space(8.0);

            let mut selected_bytes = 0u64;
            let mut selected_files = 0u64;
            let mut has_opt_in_selected = false;
            let mut selected_count = 0usize;

            for kind in CacheKind::ALL {
                let usage = self.cache_report.as_ref().and_then(|r| r.get(kind));
                let bytes = usage.map_or(0, |u| u.bytes);
                let files = usage.map_or(0, |u| u.files);
                let blocked_reason = if kind == CacheKind::InstanceNatives && instances_active {
                    Some("instances active")
                } else if kind.is_archive_data() && archive_busy {
                    Some("archive/map job active")
                } else {
                    None
                };

                let mut checked = self.cache_selected.contains(&kind);
                if checked {
                    selected_count += 1;
                    if blocked_reason.is_none() {
                        selected_bytes = selected_bytes.saturating_add(bytes);
                        selected_files = selected_files.saturating_add(files);
                    }
                    if !kind.default_selected() {
                        has_opt_in_selected = true;
                    }
                }

                theme::term_row(ui, palette, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let resp = ui.add_enabled(!busy, egui::Checkbox::new(&mut checked, ""));
                        if resp.changed() {
                            self.confirm_clear_cache = false;
                            if checked {
                                self.cache_selected.insert(kind);
                            } else {
                                self.cache_selected.remove(&kind);
                            }
                        }

                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(kind.label())
                                    .monospace()
                                    .size(11.5)
                                    .strong()
                                    .color(palette.ink),
                            );
                            ui.label(
                                RichText::new(kind.description())
                                    .monospace()
                                    .size(10.5)
                                    .color(palette.ink_muted),
                            );
                            if let Some(reason) = blocked_reason {
                                ui.label(
                                    RichText::new(format!("Skipped while {reason}"))
                                        .monospace()
                                        .size(10.0)
                                        .color(palette.warn),
                                );
                            } else if let Some(warn) = kind.warning() {
                                ui.label(
                                    RichText::new(warn)
                                        .monospace()
                                        .size(10.0)
                                        .color(palette.warn),
                                );
                            }
                        });

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let size_text = if self.cache_report.is_some() {
                                format_bytes(bytes)
                            } else {
                                "…".to_string()
                            };
                            ui.vertical(|ui| {
                                ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                                    ui.label(
                                        RichText::new(size_text)
                                            .monospace()
                                            .size(11.5)
                                            .strong()
                                            .color(if bytes > 0 {
                                                palette.ink
                                            } else {
                                                palette.ink_muted
                                            }),
                                    );
                                    if self.cache_report.is_some() {
                                        ui.label(
                                            RichText::new(format!("{files} file(s)"))
                                                .monospace()
                                                .size(10.0)
                                                .color(palette.ink_muted),
                                        );
                                    }
                                });
                            });
                        });
                    });
                });
                ui.add_space(2.0);
            }

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if self.confirm_clear_cache {
                    ui.label(
                        RichText::new(format!(
                            "Clear {} selected item(s) ({})? Opt-in items may be slow to rebuild or lose resumable downloads.",
                            selected_count,
                            format_bytes(selected_bytes)
                        ))
                        .monospace()
                        .size(10.5)
                        .color(palette.warn),
                    );
                    if ui
                        .add_enabled_ui(!busy, |ui| {
                            theme::term_button(ui, palette, "CONFIRM CLEAR", ButtonTone::Danger)
                        })
                        .inner
                        .clicked()
                    {
                        self.trigger_clear_cache(ctx);
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        self.confirm_clear_cache = false;
                    }
                } else {
                    let clear_lbl = if self.clearing_cache {
                        "CLEARING...".to_string()
                    } else if self.cache_report.is_some() {
                        format!("CLEAR SELECTED ({})", format_bytes(selected_bytes))
                    } else {
                        "CLEAR SELECTED".to_string()
                    };
                    let can_clear = !busy
                        && selected_count > 0
                        && (self.cache_report.is_none() || selected_files > 0);
                    if ui
                        .add_enabled_ui(can_clear, |ui| {
                            theme::term_button(ui, palette, &clear_lbl, ButtonTone::Danger)
                        })
                        .inner
                        .clicked()
                    {
                        if has_opt_in_selected && selected_files > 0 {
                            self.confirm_clear_cache = true;
                        } else {
                            self.trigger_clear_cache(ctx);
                        }
                    }

                    if ui
                        .add_enabled_ui(!busy, |ui| {
                            theme::term_button(ui, palette, "SELECT DEFAULTS", ButtonTone::Secondary)
                        })
                        .inner
                        .clicked()
                    {
                        self.confirm_clear_cache = false;
                        self.cache_selected = CacheKind::ALL
                            .into_iter()
                            .filter(|k| k.default_selected())
                            .collect();
                    }
                }
            });
        });
    }

    fn render_external_packages_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
    ) {
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            theme::section_header(ui, palette, "EXTERNAL PACKAGES", palette.focus);
            let path = mub_core::viewer::executable_path();
            let installed = path.as_ref().is_ok_and(|path| path.is_file());
            ui.horizontal_wrapped(|ui| {
                ui.strong("Manhattan viewer");
                if installed {
                    ui.label("Installed");
                } else {
                    let busy = self.installing_manhattan_viewer;
                    let label = if busy { "Installing…" } else { "Install" };
                    if ui
                        .add_enabled(
                            path.is_ok() && !busy && !self.installing_app_update,
                            egui::Button::new(label),
                        )
                        .clicked()
                    {
                        self.trigger_manhattan_viewer_install(ctx);
                    }
                }
            });
            ui.label("Opens a live bot view from Show instance.");
            if let Some(error) = &self.manhattan_viewer_install_error {
                ui.colored_label(palette.warn, error);
            } else if let Err(error) = path {
                ui.colored_label(
                    palette.warn,
                    format!("Could not locate the launcher folder. {error}"),
                );
            }
        });
    }

    fn render_app_updates_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
    ) {
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(ui, palette, "APP UPDATES (GITHUB RELEASES)", palette.focus);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    theme::term_badge(
                        ui,
                        &format!("v{}", app_version()),
                        palette.ink,
                        palette.surface,
                    );
                    if let Some(installed) = &self.app_update_installed {
                        theme::term_badge(
                            ui,
                            &format!("INSTALLED v{}", installed.new_version),
                            palette.focus,
                            palette.focus_bg,
                        );
                    } else if let Some(check) = &self.app_update_check {
                        if check.update_available {
                            theme::term_badge(
                                ui,
                                &format!("AVAILABLE {}", check.tag_name),
                                palette.warn,
                                palette.warn_bg,
                            );
                        } else {
                            theme::term_badge(ui, "UP TO DATE", palette.focus, palette.focus_bg);
                        }
                    }
                });
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let busy = self.checking_app_update
                    || self.installing_app_update
                    || self.installing_manhattan_viewer;
                let check_lbl = if self.checking_app_update {
                    "[↻] CHECKING..."
                } else {
                    "[↻] CHECK FOR UPDATES"
                };
                if ui
                    .add_enabled_ui(!busy, |ui| {
                        theme::term_button(ui, palette, check_lbl, ButtonTone::Secondary)
                    })
                    .inner
                    .clicked()
                {
                    self.trigger_app_update_check(ctx, false);
                }

                if let Some(check) = &self.app_update_check
                    && check.update_available
                    && self.app_update_installed.is_none()
                {
                    let install_lbl = if self.installing_app_update {
                        "INSTALLING..."
                    } else {
                        "DOWNLOAD & INSTALL"
                    };
                    if ui
                        .add_enabled_ui(!busy && check.asset_name.is_some(), |ui| {
                            theme::term_button(ui, palette, install_lbl, ButtonTone::Cta)
                        })
                        .inner
                        .clicked()
                    {
                        self.trigger_app_update_install(ctx);
                    }
                }

                if self.app_update_installed.is_some()
                    && theme::term_button(ui, palette, "RESTART NOW", ButtonTone::Focus).clicked()
                {
                    self.request_updated_restart();
                }
            });

            if let Some(err) = &self.app_update_error {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(err)
                        .monospace()
                        .size(11.0)
                        .color(palette.danger),
                );
            } else if let Some(check) = &self.app_update_check {
                ui.add_space(6.0);
                let asset_info = check
                    .asset_name
                    .as_deref()
                    .unwrap_or("no matching binary for this OS/arch");
                ui.label(
                    RichText::new(format!(
                        "Latest: {}  ·  Asset: {asset_info}",
                        check.tag_name
                    ))
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_muted),
                );
                if !check.release_notes.trim().is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(check.release_notes.trim())
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_dim),
                    );
                }
            }
        });
    }

    pub fn ui_fleet_update_button(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
    ) {
        let available = self
            .app_update_check
            .as_ref()
            .filter(|check| check.update_available);
        let busy = self.checking_app_update
            || self.installing_app_update
            || self.installing_manhattan_viewer;
        let (label, tooltip, tone) = if self.installing_app_update {
            (
                "Updating…",
                "Installing the launcher update".to_owned(),
                ButtonTone::Secondary,
            )
        } else if self.checking_app_update {
            (
                "Checking…",
                "Checking GitHub for launcher updates".to_owned(),
                ButtonTone::Secondary,
            )
        } else if let Some(installed) = &self.app_update_installed {
            (
                "Restart",
                format!("Restart to apply v{}", installed.new_version),
                ButtonTone::Focus,
            )
        } else if let Some(check) = available {
            let action = if check.asset_name.is_some() {
                "Download and install"
            } else {
                "Check again for an installer for"
            };
            (
                "Update",
                format!("{action} {}", check.tag_name),
                ButtonTone::Cta,
            )
        } else {
            (
                "Update",
                "Check for launcher updates".to_owned(),
                ButtonTone::Secondary,
            )
        };

        if ui
            .add_enabled_ui(!busy, |ui| theme::term_button(ui, palette, label, tone))
            .inner
            .on_hover_text(tooltip)
            .clicked()
        {
            if self.app_update_installed.is_some() {
                self.request_updated_restart();
            } else if available.is_some_and(|check| check.asset_name.is_some()) {
                self.trigger_app_update_install(ctx);
            } else {
                self.trigger_app_update_check(ctx, false);
            }
        }
    }

    fn request_updated_restart(&mut self) {
        let Some(installed) = &self.app_update_installed else {
            return;
        };
        if !self.active_action_descriptions().is_empty() {
            self.show_restart_confirm = true;
        } else {
            self.window_state.flush(&self.paths);
            match spawn_updated_relaunch_at(&installed.relaunch_path) {
                Ok(()) => std::process::exit(0),
                Err(e) => self.push_toast(ToastTone::Danger, format!("Relaunch failed: {e}")),
            }
        }
    }

    pub fn render_restart_confirm_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        if !self.show_restart_confirm {
            return;
        }
        let Some(installed) = self.app_update_installed.clone() else {
            self.show_restart_confirm = false;
            return;
        };
        let active = self.active_action_descriptions();
        let mut close_modal = false;
        let mut do_restart = false;

        egui::Window::new("Confirm Restart")
            .id(egui::Id::new("mub_restart_confirm_modal"))
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .stroke(egui::Stroke::new(1.5_f32, palette.warn))
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                ui.set_width(440.0);
                theme::section_header(
                    ui,
                    palette,
                    "ACTIVE ACTIONS MAY BE CANCELLED",
                    palette.warn,
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "Restarting now to apply v{} will interrupt or cancel the following running action(s):",
                        installed.new_version
                    ))
                    .monospace()
                    .size(11.5)
                    .color(palette.ink),
                );
                ui.add_space(8.0);
                theme::term_raised(ui, palette, |ui| {
                    ui.set_width(ui.available_width());
                    if active.is_empty() {
                        ui.label(
                            RichText::new("No active actions remain.")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                    } else {
                        for item in &active {
                            ui.label(
                                RichText::new(format!("• {item}"))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.warn),
                            );
                        }
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Note: SFTP downloads keep partial .mub_part files and resume when restarted with the same target.",
                    )
                    .monospace()
                    .size(10.5)
                    .color(palette.ink_muted),
                );
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "RESTART ANYWAY", ButtonTone::Danger)
                        .clicked()
                    {
                        do_restart = true;
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        close_modal = true;
                    }
                });
            });

        if close_modal {
            self.show_restart_confirm = false;
        }
        if do_restart {
            self.show_restart_confirm = false;
            self.window_state.flush(&self.paths);
            match spawn_updated_relaunch_at(&installed.relaunch_path) {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    self.push_toast(ToastTone::Danger, format!("Relaunch failed: {e}"));
                }
            }
        }
    }
}
