use std::time::Duration;

use eframe::egui::{self, Align2, Color32, CornerRadius, Id, Margin, Order, RichText, Stroke};
use mub_core::{InstanceState, Profile, ProfileKind};

use crate::widgets::theme::{self, ButtonTone, NavIcon, Palette};

use super::{ActiveView, AppCtx, MubApp};

impl eframe::App for MubApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.viewers.poll(&self.manhattan_mgr) {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        if let Some(message) = self.viewers.errors.last() {
            let mut open = true;
            egui::Window::new("Manhattan viewer")
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(message);
                });
            if !open {
                self.viewers.errors.pop();
            }
        }
        self.drain_events(ctx);
        self.sync_external_stores_if_changed(ctx);
        if (self.active_view == ActiveView::Replays || self.settings.replay_auto_splice)
            && !self.replays.scanning
            && self.last_replay_scan.elapsed() >= Duration::from_secs(10)
        {
            self.trigger_replay_scan(ctx);
        }
        self.prune_expired_toasts(ctx);
        self.handle_dropped_files(ctx);

        // Adaptive idle wake-up for external store mtime sync without burning 100% idle CPU.
        if self.manhattan_mgr.running_count() > 0 {
            let interval = if matches!(self.active_view, ActiveView::Manhattan | ActiveView::Wall) {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(1000)
            };
            ctx.request_repaint_after(interval);
        } else if !self.has_active_background_work() {
            ctx.request_repaint_after(Duration::from_millis(2500));
        }

        // Global shortcuts: Ctrl+K Command Palette, Esc close
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::K)) {
            self.show_cmd_palette = !self.show_cmd_palette;
            self.cmd_query.clear();
        } else if self.show_cmd_palette && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_cmd_palette = false;
        }

        let palette = Palette::for_preset(self.theme_preset);
        theme::paint_dot_grid_backdrop(ctx, &palette);

        let (
            running_count,
            players_run,
            players_tot,
            bots_run,
            bots_tot,
            p_ram_mb,
            b_ram_mb,
            upd_tot,
        ) = self.fleet_stats();
        let total_mem_gb = (p_ram_mb + b_ram_mb) as f32 / 1024.0;

        // 1. Top Command Header
        egui::TopBottomPanel::top("mub_top_header")
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .inner_margin(Margin::symmetric(12, 7)),
            )
            .show_separator_line(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    theme::paint_pixel_emblem(ui, &palette, 20.0);
                    ui.label(
                        RichText::new("MODSUNDBOTS")
                            .monospace()
                            .size(13.0)
                            .strong()
                            .color(palette.ink),
                    );
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .monospace()
                            .size(12.0)
                            .strong()
                            .color(palette.focus),
                    );
                    ui.label(RichText::new("|").monospace().color(palette.border_hi));
                    ui.label(
                        RichText::new(self.current_breadcrumb())
                            .monospace()
                            .size(12.0)
                            .color(palette.meta),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("UPD:{upd_tot}"))
                                .monospace()
                                .size(11.5)
                                .strong()
                                .color(if upd_tot > 0 {
                                    palette.warn
                                } else {
                                    palette.ink_muted
                                }),
                        );
                        ui.label(
                            RichText::new(format!("MEM:{total_mem_gb:.1}G"))
                                .monospace()
                                .size(11.5)
                                .color(palette.player),
                        );
                        ui.label(
                            RichText::new(format!("● RUN:{running_count}"))
                                .monospace()
                                .size(11.5)
                                .strong()
                                .color(if running_count > 0 {
                                    palette.mr
                                } else {
                                    palette.ink_muted
                                }),
                        );
                        if theme::term_button(ui, &palette, "CTRL+K CMD", ButtonTone::Secondary)
                            .clicked()
                        {
                            self.show_cmd_palette = !self.show_cmd_palette;
                            self.cmd_query.clear();
                        }
                    });
                });
            });

        // 2. Bottom Tmux Status Bar
        egui::TopBottomPanel::bottom("mub_bottom_status")
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show_separator_line(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    theme::term_badge(ui, "MUB", palette.on_focus, palette.focus);

                    let target_prof = self
                        .target_profile_id
                        .as_deref()
                        .and_then(|id| self.profiles.get(id))
                        .or_else(|| self.profiles.profiles.first());
                    let target_text = if let Some(tp) = target_prof {
                        format!(
                            "TARGET: {} [{} · {}]",
                            tp.name, tp.mc_version, tp.mod_loader
                        )
                    } else {
                        "TARGET: <none>".to_string()
                    };
                    let target_col = if target_prof.is_some() {
                        palette.ink_dim
                    } else {
                        palette.ink_muted
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(target_text)
                                .monospace()
                                .size(11.5)
                                .color(target_col),
                        )
                        .truncate(),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(self.theme_preset.name())
                                .monospace()
                                .size(11.5)
                                .color(palette.meta),
                        );
                        if self.settings.effective_curseforge_api_key().is_some() {
                            ui.label(
                                RichText::new("CF:OK")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.cf),
                            );
                        } else {
                            ui.label(
                                RichText::new("CF:KEY?")
                                    .monospace()
                                    .size(11.5)
                                    .color(palette.warn),
                            );
                        }
                        ui.label(
                            RichText::new("MR:OK")
                                .monospace()
                                .size(11.5)
                                .color(palette.mr),
                        );

                        ui.separator();
                        if let Some((frac, msg)) = &self.task_progress {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(msg)
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_dim),
                                )
                                .truncate(),
                            );
                            ui.label(
                                RichText::new(format!("{:.0}%", (frac.clamp(0.0, 1.0)) * 100.0))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.focus),
                            );
                            theme::term_progress_bar(ui, &palette, *frac, 88.0);
                            ui.label(
                                RichText::new("TASK:")
                                    .monospace()
                                    .size(11.0)
                                    .strong()
                                    .color(palette.focus),
                            );
                        } else if let Some(toast) = self.toasts.back() {
                            let tid = toast.id;
                            let col = toast.tone.color(&palette);
                            let msg = toast.message.clone();
                            if theme::term_button(ui, &palette, "×", ButtonTone::Subtle).clicked()
                            {
                                self.toasts.retain(|t| t.id != tid);
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("» {msg}"))
                                        .monospace()
                                        .size(11.5)
                                        .color(col),
                                )
                                .truncate(),
                            );
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("READY · DROP .MRPACK / .ZIP / .JAR")
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                )
                                .truncate(),
                            );
                        }
                    });
                });
            });

        // 3. Left Terminal Rail (220px)
        egui::SidePanel::left("mub_left_rail")
            .resizable(false)
            .exact_width(220.0)
            .frame(
                egui::Frame::new()
                    .fill(palette.panel)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .inner_margin(Margin::same(0)),
            )
            .show_separator_line(false)
            .show(ctx, |ui| {
                ui.set_height(ui.available_height());

                ui.add_space(8.0);
                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(12, 4))
                    .show(ui, |ui| {
                        theme::section_header(ui, &palette, "NAVIGATION", palette.ink_muted);
                    });

                let inst_badge = format!("[{:02}]", self.profiles.profiles.len());
                let col_badge = format!("[{:02}]", self.collections.collections.len());
                let acct_badge = format!("[{:02}]", self.accounts.accounts.len());
                let wall_badge = format!(
                    "[{:02}]",
                    self.statuses
                        .values()
                        .filter(|s| matches!(s.state, InstanceState::Running))
                        .count()
                );
                let active_group = match self.active_view {
                    ActiveView::InstanceDetail => ActiveView::Instances,
                    other => other,
                };

                let config_badge = if self
                    .app_update_check
                    .as_ref()
                    .is_some_and(|u| u.update_available)
                    || self.app_update_installed.is_some()
                {
                    Some("UPD")
                } else {
                    None
                };
                let live_rec_n = self.replays.live_recording_count();
                let orphan_rec_n = self.replays.orphan_count();
                let ready_rec_n = self.replays.ready_unspliced_count();
                let (replays_badge, replays_badge_col): (Option<String>, Color32) =
                    if live_rec_n > 0 {
                        (Some(format!("REC {live_rec_n}")), palette.danger)
                    } else if orphan_rec_n > 0 {
                        (Some(format!("!{orphan_rec_n}")), palette.warn)
                    } else if ready_rec_n > 0 {
                        (Some(format!("[{ready_rec_n:02}]")), palette.focus)
                    } else {
                        (None, palette.focus)
                    };
                let arch_badge = format!("[{:02}]", self.archive.store.repos.len());
                let manhattan_running = self.manhattan_mgr.running_count();
                let manhattan_badge = format!("[{manhattan_running:02}]");
                let nav_items = [
                    (
                        ActiveView::Instances,
                        "01",
                        NavIcon::Instances,
                        "INSTANCES",
                        Some(inst_badge.as_str()),
                        palette.focus,
                    ),
                    (
                        ActiveView::Collections,
                        "02",
                        NavIcon::Collections,
                        "COLLECTIONS",
                        Some(col_badge.as_str()),
                        palette.bot,
                    ),
                    (
                        ActiveView::Discover,
                        "03",
                        NavIcon::Discover,
                        "DISCOVER",
                        Some("MR+CF"),
                        palette.cf,
                    ),
                    (
                        ActiveView::Accounts,
                        "04",
                        NavIcon::Accounts,
                        "ACCOUNTS",
                        Some(acct_badge.as_str()),
                        palette.player,
                    ),
                    (
                        ActiveView::Console,
                        "05",
                        NavIcon::Console,
                        "CONSOLE",
                        Some("LIVE"),
                        palette.mr,
                    ),
                    (
                        ActiveView::Wall,
                        "06",
                        NavIcon::Wall,
                        "WALL",
                        Some(wall_badge.as_str()),
                        palette.bot,
                    ),
                    (
                        ActiveView::Replays,
                        "07",
                        NavIcon::Replays,
                        "REPLAYS",
                        replays_badge.as_deref(),
                        replays_badge_col,
                    ),
                    (
                        ActiveView::Archives,
                        "08",
                        NavIcon::Archives,
                        "ARCHIVES",
                        Some(arch_badge.as_str()),
                        palette.focus,
                    ),
                    (
                        ActiveView::Manhattan,
                        "09",
                        NavIcon::Manhattan,
                        "MANHATTAN",
                        Some(manhattan_badge.as_str()),
                        if manhattan_running > 0 {
                            palette.bot
                        } else {
                            palette.focus
                        },
                    ),
                    (
                        ActiveView::Config,
                        "10",
                        NavIcon::Config,
                        "CONFIG",
                        config_badge,
                        if config_badge.is_some() {
                            palette.warn
                        } else {
                            palette.meta
                        },
                    ),
                ];

                for (view, num, icon, label, badge_opt, badge_col) in nav_items {
                    if theme::term_nav_item(
                        ui,
                        &palette,
                        num,
                        icon,
                        label,
                        badge_opt.map(|b| (b, badge_col)),
                        active_group == view,
                    )
                    .clicked()
                    {
                        self.active_view = view;
                    }
                }

                ui.add_space(10.0);
                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(12, 4))
                    .show(ui, |ui| {
                        theme::section_header(ui, &palette, "QUICK LAUNCH", palette.ink_muted);
                    });

                let quick_profiles: Vec<Profile> =
                    self.profiles.profiles.iter().take(4).cloned().collect();
                let mut quick_launch: Option<Profile> = None;
                let mut quick_stop: Option<String> = None;
                let mut quick_manage: Option<String> = None;

                egui::Frame::NONE
                    .inner_margin(Margin::symmetric(10, 2))
                    .show(ui, |ui| {
                        if quick_profiles.is_empty() {
                            ui.label(
                                RichText::new("No profiles yet.")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                        }
                        for qp in &quick_profiles {
                            let is_run = self
                                .statuses
                                .get(&qp.id)
                                .is_some_and(|s| s.state.is_active());
                            let dot_col = if is_run {
                                palette.mr
                            } else if qp.kind == ProfileKind::Bot {
                                palette.bot
                            } else {
                                palette.player
                            };

                            theme::term_box(
                                ui,
                                palette.bg,
                                palette.border,
                                Margin::symmetric(6, 4),
                                |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let (dot_r, _) = ui.allocate_exact_size(
                                            egui::vec2(7.0, 7.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(
                                            dot_r,
                                            CornerRadius::ZERO,
                                            dot_col,
                                        );

                                        let name_w = (ui.available_width() - 34.0).max(60.0);
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(name_w, 18.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .add(
                                                        egui::Label::new(
                                                            RichText::new(&qp.name)
                                                                .monospace()
                                                                .size(11.5)
                                                                .color(palette.ink),
                                                        )
                                                        .truncate()
                                                        .sense(egui::Sense::click()),
                                                    )
                                                    .clicked()
                                                {
                                                    quick_manage = Some(qp.id.clone());
                                                }
                                            },
                                        );

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let (sym, col) = if is_run {
                                                    ("■", palette.danger)
                                                } else {
                                                    ("▶", palette.ink_dim)
                                                };
                                                if ui
                                                    .add(
                                                        egui::Button::new(
                                                            RichText::new(sym)
                                                                .monospace()
                                                                .size(11.5)
                                                                .color(col),
                                                        )
                                                        .frame(false),
                                                    )
                                                    .clicked()
                                                {
                                                    if is_run {
                                                        quick_stop = Some(qp.id.clone());
                                                    } else {
                                                        quick_launch = Some(qp.clone());
                                                    }
                                                }
                                            },
                                        );
                                    });
                                },
                            );
                            ui.add_space(3.0);
                        }
                    });

                if let Some(pid) = quick_manage {
                    self.open_instance_detail(&pid);
                }
                if let Some(p) = quick_launch {
                    self.launch_profiles(vec![p]);
                }
                if let Some(pid) = quick_stop {
                    self.stop_profile(pid);
                }

                // Bottom Fleet Status & Kill Switch
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    egui::Frame::NONE
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());

                            let stop_lbl = format!("[■] STOP ALL ({running_count})");
                            let stop_tone = if running_count > 0 {
                                ButtonTone::Danger
                            } else {
                                ButtonTone::Secondary
                            };
                            if ui
                                .add_sized([ui.available_width(), 28.0], |ui: &mut egui::Ui| {
                                    theme::term_button(ui, &palette, &stop_lbl, stop_tone)
                                })
                                .clicked()
                            {
                                self.stop_all();
                            }
                            ui.add_space(8.0);

                            theme::term_surface(ui, &palette, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("FLEET")
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.ink_muted),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(if running_count > 0 {
                                                    "● ONLINE"
                                                } else {
                                                    "○ IDLE"
                                                })
                                                .monospace()
                                                .size(11.0)
                                                .strong()
                                                .color(if running_count > 0 {
                                                    palette.mr
                                                } else {
                                                    palette.ink_muted
                                                }),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(2.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!("P:{players_run}/{players_tot}"))
                                            .monospace()
                                            .size(11.5)
                                            .strong()
                                            .color(palette.player),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format!("B:{bots_run}/{bots_tot}"))
                                                    .monospace()
                                                    .size(11.5)
                                                    .strong()
                                                    .color(palette.bot),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("RAM")
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_muted),
                                    );
                                    let allocated_mb = (p_ram_mb + b_ram_mb) as f32;
                                    let cap_mb = (allocated_mb * 1.15).max(4096.0);
                                    let p_frac = (p_ram_mb as f32 / cap_mb).min(1.0);
                                    let b_frac = (b_ram_mb as f32 / cap_mb).min(1.0 - p_frac);
                                    let bar_w = (ui.available_width() - 42.0).max(48.0);
                                    theme::term_pixel_ram_bar(ui, &palette, p_frac, b_frac, bar_w);
                                    ui.label(
                                        RichText::new(format!("{total_mem_gb:.1}G"))
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_dim),
                                    );
                                });
                            });
                        });
                });
            });

        // 4. Main Workspace
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.inner_margin(Margin::same(16)))
            .show(ctx, |ui| match self.active_view {
                ActiveView::Instances => self.ui_instances(ui, ctx, &palette),
                ActiveView::Collections => self.ui_collections(ui, ctx, &palette),
                ActiveView::InstanceDetail => {
                    let mut app = AppCtx {
                        rt: &self.rt,
                        paths: &self.paths,
                        palette: &palette,
                        settings: &self.settings,
                        accounts: &self.accounts,
                        profiles: &self.profiles,
                        statuses: &self.statuses,
                        detected_javas: &self.detected_javas,
                        version_cache: &mut self.version_cache,
                    };
                    let actions = self.instance_detail.ui(ui, &mut app, &self.manager);
                    self.handle_instance_actions(actions, ctx);
                }
                ActiveView::Discover => {
                    let app = AppCtx {
                        rt: &self.rt,
                        paths: &self.paths,
                        palette: &palette,
                        settings: &self.settings,
                        accounts: &self.accounts,
                        profiles: &self.profiles,
                        statuses: &self.statuses,
                        detected_javas: &self.detected_javas,
                        version_cache: &mut self.version_cache,
                    };
                    let actions = self.mods_view.ui(ui, &app);
                    self.handle_mods_actions(actions);
                }
                ActiveView::Accounts => self.ui_accounts(ui, &palette),
                ActiveView::Console => self.ui_console(ui, &palette),
                ActiveView::Wall => {
                    let app = AppCtx {
                        rt: &self.rt,
                        paths: &self.paths,
                        palette: &palette,
                        settings: &self.settings,
                        accounts: &self.accounts,
                        profiles: &self.profiles,
                        statuses: &self.statuses,
                        detected_javas: &self.detected_javas,
                        version_cache: &mut self.version_cache,
                    };
                    let actions = self.wall.ui(ui, &app);
                    self.handle_wall_actions(actions, ctx);
                }
                ActiveView::Replays => {
                    let app = AppCtx {
                        rt: &self.rt,
                        paths: &self.paths,
                        palette: &palette,
                        settings: &self.settings,
                        accounts: &self.accounts,
                        profiles: &self.profiles,
                        statuses: &self.statuses,
                        detected_javas: &self.detected_javas,
                        version_cache: &mut self.version_cache,
                    };
                    let actions = self.replays.ui(ui, &app);
                    self.handle_replays_actions(actions, ctx);
                }
                ActiveView::Archives => {
                    let app = AppCtx {
                        rt: &self.rt,
                        paths: &self.paths,
                        palette: &palette,
                        settings: &self.settings,
                        accounts: &self.accounts,
                        profiles: &self.profiles,
                        statuses: &self.statuses,
                        detected_javas: &self.detected_javas,
                        version_cache: &mut self.version_cache,
                    };
                    let actions = self.archive.ui(ui, &app);
                    self.handle_archive_actions(actions);
                }
                ActiveView::Manhattan => self.ui_manhattan(ui, ctx, &palette),
                ActiveView::Config => self.ui_config(ui, ctx, &palette),
            });

        // 5. Drag-and-Drop hover overlay
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let screen = ctx.screen_rect();
            egui::Area::new(Id::new("mub_dnd_overlay"))
                .order(Order::Foreground)
                .anchor(Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.painter().rect_filled(
                        screen,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(0, 0, 0, 140),
                    );
                    theme::term_box(
                        ui,
                        palette.raised,
                        palette.focus,
                        Margin::same(24),
                        |ui| {
                            let (drop_title, drop_sub) = if self.active_view == ActiveView::Archives {
                                (
                                    "DROP WORLD .ZIP FILES OR FOLDERS TO ARCHIVE",
                                    "Folder of Day_* zips, single world folder, or loose .zip files -> Deduplicate & Rebuild",
                                )
                            } else {
                                (
                                    "DROP FILES TO IMPORT / INSTALL",
                                    ".mrpack / .zip -> Import Modpack as new Profile\n.jar -> Install Mod to target profile's mods/",
                                )
                            };
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(drop_title)
                                        .monospace()
                                        .size(15.0)
                                        .strong()
                                        .color(palette.focus),
                                );
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(drop_sub)
                                        .monospace()
                                        .size(12.0)
                                        .color(palette.ink_dim),
                                );
                            });
                        },
                    );
                });
        }

        // 6. Command Palette Modal (Ctrl+K)
        if self.show_cmd_palette {
            self.ui_command_palette(ctx, &palette);
        }
    }
}

impl MubApp {
    fn ui_command_palette(&mut self, ctx: &egui::Context, palette: &Palette) {
        let screen = ctx.screen_rect();
        egui::Area::new(Id::new("mub_command_palette"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_TOP, egui::vec2(0.0, 72.0))
            .show(ctx, |ui| {
                ui.painter().rect_filled(
                    screen,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(0, 0, 0, 145),
                );

                theme::term_raised(ui, palette, |ui| {
                    ui.set_width(520.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("COMMAND PALETTE [CTRL+K]")
                                .monospace()
                                .strong()
                                .size(12.0)
                                .color(palette.focus),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::term_button(ui, palette, "ESC", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.show_cmd_palette = false;
                            }
                        });
                    });
                    theme::term_divider(ui, palette);

                    let (resp, _, _) = theme::term_search_bar(
                        ui,
                        palette,
                        &mut self.cmd_query,
                        ">",
                        "type command or profile name...",
                        496.0,
                    );
                    resp.request_focus();

                    ui.add_space(4.0);
                    let q = self.cmd_query.trim().to_lowercase();

                    let static_cmds: Vec<(&str, &str, Color32, u8)> = vec![
                        ("> go instances", "01 INSTANCES", palette.focus, 1),
                        ("> go bot collections", "02 COLLECTIONS", palette.bot, 8),
                        (
                            "> discover modrinth + curseforge",
                            "03 DISCOVER",
                            palette.meta,
                            2,
                        ),
                        ("> go accounts", "04 ACCOUNTS", palette.player, 3),
                        ("> go console", "05 CONSOLE", palette.mr, 4),
                        ("> go wall (bot thumbnails)", "06 WALL", palette.bot, 9),
                        (
                            "> go replays (flashback manager)",
                            "07 REPLAYS",
                            palette.danger,
                            10,
                        ),
                        (
                            "> go world archives (soho + restic + gdrive)",
                            "08 ARCHIVES",
                            palette.focus,
                            11,
                        ),
                        (
                            "> go manhattan (rust bots + studio)",
                            "09 MANHATTAN",
                            palette.bot,
                            12,
                        ),
                        ("> go config", "10 CONFIG", palette.meta, 5),
                        ("> launch all bots (staggered)", "SWARM", palette.bot, 6),
                        ("> stop all active instances", "SIGKILL", palette.danger, 7),
                    ];

                    for (cmd, tag, tag_col, code) in static_cmds {
                        if !q.is_empty() && !cmd.contains(&q) && !tag.to_lowercase().contains(&q) {
                            continue;
                        }
                        if cmd_row(ui, palette, cmd, tag, tag_col) {
                            self.show_cmd_palette = false;
                            match code {
                                1 => self.active_view = ActiveView::Instances,
                                2 => self.active_view = ActiveView::Discover,
                                3 => self.active_view = ActiveView::Accounts,
                                4 => self.active_view = ActiveView::Console,
                                5 => self.active_view = ActiveView::Config,
                                6 => self.launch_all_bots(),
                                7 => self.stop_all(),
                                8 => self.active_view = ActiveView::Collections,
                                9 => self.active_view = ActiveView::Wall,
                                10 => self.active_view = ActiveView::Replays,
                                11 => self.active_view = ActiveView::Archives,
                                12 => self.active_view = ActiveView::Manhattan,
                                _ => {}
                            }
                        }
                    }

                    let matching_profiles: Vec<Profile> = self
                        .profiles
                        .profiles
                        .iter()
                        .filter(|p| {
                            q.is_empty()
                                || p.name.to_lowercase().contains(&q)
                                || p.mc_version.to_lowercase().contains(&q)
                        })
                        .take(5)
                        .cloned()
                        .collect();

                    for p in matching_profiles {
                        let lbl = format!("> manage profile {}", p.name);
                        let tag = format!("MC {}", p.mc_version);
                        let col = if p.kind == ProfileKind::Bot {
                            palette.bot
                        } else {
                            palette.player
                        };
                        if cmd_row(ui, palette, &lbl, &tag, col) {
                            self.show_cmd_palette = false;
                            self.open_instance_detail(&p.id);
                        }
                    }
                });
            });
    }
}

fn cmd_row(ui: &mut egui::Ui, palette: &Palette, label: &str, tag: &str, tag_col: Color32) -> bool {
    let mut clicked = false;
    let resp = theme::term_row(ui, palette, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(label)
                            .monospace()
                            .size(12.0)
                            .color(palette.ink),
                    )
                    .frame(false),
                )
                .clicked()
            {
                clicked = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(tag)
                        .monospace()
                        .size(11.0)
                        .strong()
                        .color(tag_col),
                );
            });
        });
    });
    if resp.response.interact(egui::Sense::click()).clicked() {
        clicked = true;
    }
    clicked
}
