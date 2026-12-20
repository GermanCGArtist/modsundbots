use std::path::PathBuf;

use eframe::egui::{self, Color32, RichText};
use mub_core::{Profile, ProfileKind};

use crate::app::{ActiveView, MubApp, ProfileFilter, ToastTone};
use crate::widgets::format::format_playtime;
use crate::widgets::theme::{self, ButtonTone, Palette};
use crate::widgets::version_picker::{LoaderChoice, LoaderPickerState, McPickerState};

/// Bulk-edit action collected during `ui_instances` and applied after the immutable profile loop.
enum BulkEditOp {
    Group(Option<String>),
    Memory(u32, u32),
    QuickConnect(Option<String>),
    McAndLoader(String, mub_core::ModLoader),
    AutoRestart(bool),
    HideWindow(Option<bool>),
}

impl MubApp {
    pub fn ui_instances(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        let total_count = self.profiles.profiles.len();
        let players_tot = self
            .profiles
            .profiles
            .iter()
            .filter(|p| p.kind == ProfileKind::Player)
            .count();
        let bots_tot = total_count.saturating_sub(players_tot);

        // Header row
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - 420.0).max(180.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("INSTANCES")
                            .monospace()
                            .size(16.0)
                            .strong()
                            .color(palette.ink),
                    );
                    ui.label(
                        RichText::new(format!("[{total_count}]"))
                            .monospace()
                            .size(14.0)
                            .strong()
                            .color(palette.focus),
                    );
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Isolated player & bot profiles, staggered swarm launches, fleet mod updates, and bulk editing.",
                        )
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                    )
                    .truncate(),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "[+] NEW PROFILE", ButtonTone::Cta).clicked() {
                    self.show_new_profile = !self.show_new_profile;
                    if self.show_new_profile {
                        self.show_import_pack = false;
                    }
                }
                if theme::term_button(ui, palette, "[▶▶] LAUNCH BOTS", ButtonTone::Bot).clicked() {
                    self.launch_all_bots();
                }
                if theme::term_button(ui, palette, "[↓] IMPORT PACK", ButtonTone::Secondary)
                    .clicked()
                {
                    self.show_import_pack = !self.show_import_pack;
                    if self.show_import_pack {
                        self.show_new_profile = false;
                    }
                }
                if !self.selected_profiles.is_empty()
                    && theme::term_button(
                        ui,
                        palette,
                        &format!("[▶] LAUNCH ({})", self.selected_profiles.len()),
                        ButtonTone::Focus,
                    )
                    .clicked()
                {
                    let selected: Vec<Profile> = self
                        .profiles
                        .profiles
                        .iter()
                        .filter(|p| self.selected_profiles.contains(&p.id))
                        .cloned()
                        .collect();
                    self.launch_profiles(selected);
                }
            });
        });

        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        // Inline Import Pack drawer
        if self.show_import_pack {
            self.ui_import_pack_drawer(ui, ctx, palette);
            ui.add_space(8.0);
        }

        // Inline New Profile drawer
        if self.show_new_profile {
            self.ui_new_profile_drawer(ui, ctx, palette);
            ui.add_space(8.0);
        }

        // Filter, Search & 1-Click Fleet Mod Update Toolbar
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                for (f, lbl, tone) in [
                    (
                        ProfileFilter::All,
                        format!("ALL [{total_count}]"),
                        ButtonTone::Focus,
                    ),
                    (
                        ProfileFilter::Players,
                        format!("PLAYERS [{players_tot}]"),
                        ButtonTone::Player,
                    ),
                    (
                        ProfileFilter::Bots,
                        format!("BOTS [{bots_tot}]"),
                        ButtonTone::Bot,
                    ),
                ] {
                    let active = self.profile_filter == f;
                    if theme::term_button(
                        ui,
                        palette,
                        &lbl,
                        if active { tone } else { ButtonTone::Subtle },
                    )
                    .clicked()
                    {
                        self.profile_filter = f;
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "↻", ButtonTone::Subtle)
                        .on_hover_text("Refresh cached mod counts")
                        .clicked()
                    {
                        self.mod_count_cache.clear();
                    }

                    let chk_lbl = if self.checking_all_updates {
                        "[↻] CHECKING..."
                    } else {
                        "[↻] CHECK"
                    };
                    if ui
                        .add_enabled_ui(!self.checking_all_updates && !self.fleet_updating, |ui| {
                            theme::term_button(ui, palette, chk_lbl, ButtonTone::Secondary)
                        })
                        .inner
                        .on_hover_text(
                            "Check Modrinth & CurseForge for available updates across all profiles",
                        )
                        .clicked()
                    {
                        self.spawn_check_all_updates(ctx);
                    }

                    let upd_all_lbl = if self.fleet_updating {
                        "[↑] UPDATING..."
                    } else {
                        "[↑] UPDATE ALL MODS"
                    };
                    if ui
                        .add_enabled_ui(
                            !self.fleet_updating && !self.profiles.profiles.is_empty(),
                            |ui| theme::term_button(ui, palette, upd_all_lbl, ButtonTone::Warn),
                        )
                        .inner
                        .on_hover_text(
                            "Download once and update mods across all stopped profiles (MR+CF+GH)",
                        )
                        .clicked()
                    {
                        let ids: Vec<String> = self
                            .profiles
                            .profiles
                            .iter()
                            .map(|p| p.id.clone())
                            .collect();
                        self.trigger_fleet_mod_update(ctx, ids);
                    }

                    if bots_tot > 0
                        && ui
                            .add_enabled_ui(!self.fleet_updating, |ui| {
                                theme::term_button(ui, palette, "[↑] UPDATE BOTS", ButtonTone::Bot)
                            })
                            .inner
                            .on_hover_text(
                                "Update mods for all stopped bot profiles (deduplicated)",
                            )
                            .clicked()
                    {
                        let bot_ids: Vec<String> = self
                            .profiles
                            .profiles
                            .iter()
                            .filter(|p| p.kind == ProfileKind::Bot)
                            .map(|p| p.id.clone())
                            .collect();
                        self.trigger_fleet_mod_update(ctx, bot_ids);
                    }

                    theme::term_search_bar(
                        ui,
                        palette,
                        &mut self.search_query,
                        ">",
                        "filter profiles...",
                        190.0,
                    );
                });
            });
        });

        ui.add_space(6.0);

        // Selection & Bulk Edit Action Bar (visible whenever >=1 profile is checked)
        if !self.selected_profiles.is_empty() {
            self.ui_selection_bar(ui, ctx, palette);
            ui.add_space(6.0);
        }

        // Quick Collections Strip
        if !self.collections.collections.is_empty() {
            let mut quick_start_col: Option<String> = None;
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("BOT COLLECTIONS:")
                            .monospace()
                            .size(11.0)
                            .strong()
                            .color(palette.bot),
                    );
                    for col in &self.collections.collections {
                        let lbl =
                            format!("[▶▶] START ALL: {} ({})", col.name, col.profile_ids.len());
                        if theme::term_button(ui, palette, &lbl, ButtonTone::Bot).clicked() {
                            quick_start_col = Some(col.id.clone());
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "MANAGE →", ButtonTone::Subtle).clicked()
                        {
                            self.active_view = ActiveView::Collections;
                        }
                    });
                });
            });
            if let Some(cid) = quick_start_col {
                self.launch_collection(&cid);
            }
            ui.add_space(6.0);
        }

        if self.profiles.profiles.is_empty() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(28.0);
                    ui.label(
                        RichText::new("NO PROFILES CONFIGURED")
                            .monospace()
                            .size(14.0)
                            .strong()
                            .color(palette.ink),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Click '[+] NEW PROFILE', '[↓] IMPORT PACK', or drop a .mrpack / .zip file onto the window.",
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

        // Ensure mod counts are cached for visible profiles before rendering rows cleanly
        let profile_ids: Vec<String> = self
            .profiles
            .profiles
            .iter()
            .map(|p| p.id.clone())
            .collect();
        for pid in profile_ids {
            let _ = self.cached_mod_count(&pid);
        }

        let query = self.search_query.trim().to_lowercase();
        let mut to_launch = Vec::new();
        let mut to_stop = Vec::new();
        let mut to_manage: Option<String> = None;
        let mut to_logs: Option<String> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            for p in &self.profiles.profiles {
                match self.profile_filter {
                    ProfileFilter::Players if p.kind != ProfileKind::Player => continue,
                    ProfileFilter::Bots if p.kind != ProfileKind::Bot => continue,
                    _ => {}
                }
                let acc_name = p
                    .account_id
                    .as_deref()
                    .and_then(|id| self.accounts.get(id))
                    .map(|a| a.username.as_str())
                    .unwrap_or("UNASSIGNED");
                let loader_str = p.mod_loader.to_string();

                if !query.is_empty()
                    && !p.name.to_lowercase().contains(&query)
                    && !acc_name.to_lowercase().contains(&query)
                    && !loader_str.to_lowercase().contains(&query)
                    && !p.mc_version.to_lowercase().contains(&query)
                    && !p
                        .group
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&query)
                {
                    continue;
                }

                let status = self.statuses.get(&p.id);
                let is_active = status.is_some_and(|s| s.state.is_active());
                let (kind_fg, kind_bg, kind_lbl) = match p.kind {
                    ProfileKind::Player => (palette.player, palette.player_bg, "PLAYER"),
                    ProfileKind::Bot => (palette.bot, palette.bot_bg, "BOT"),
                };
                let mods_count = self.mod_count_cache.get(&p.id).copied().unwrap_or(0);
                let upd_count = self.profile_update_counts.get(&p.id).copied().unwrap_or(0);

                theme::term_row(ui, palette, |ui| {
                    ui.set_width(ui.available_width());
                    let row_w = ui.available_width();
                    let right_w = 240.0_f32;
                    let mid_w = (row_w - 30.0 - 38.0 - right_w - 22.0).max(160.0);

                    ui.horizontal(|ui| {
                        let mut checked = self.selected_profiles.contains(&p.id);
                        if ui.checkbox(&mut checked, "").changed() {
                            if checked {
                                self.selected_profiles.insert(p.id.clone());
                            } else {
                                self.selected_profiles.remove(&p.id);
                            }
                        }

                        crate::widgets::profile_image::paint(
                            ui,
                            &self.paths,
                            p,
                            kind_fg,
                            kind_bg,
                            38.0,
                        );
                        ui.add_space(4.0);

                        ui.allocate_ui_with_layout(
                            egui::vec2(mid_w, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(mid_w);
                                ui.horizontal_wrapped(|ui| {
                                    if ui
                                        .link(
                                            RichText::new(&p.name)
                                                .monospace()
                                                .size(13.5)
                                                .strong()
                                                .color(palette.ink),
                                        )
                                        .clicked()
                                    {
                                        to_manage = Some(p.id.clone());
                                    }
                                    theme::term_badge(ui, kind_lbl, kind_fg, kind_bg);
                                    if let Some(grp) = &p.group
                                        && !grp.trim().is_empty()
                                    {
                                        theme::term_badge_bordered(
                                            ui,
                                            grp,
                                            palette.meta,
                                            palette.meta_bg,
                                            palette.border_hi,
                                        );
                                    }

                                    match status.map(|s| &s.state) {
                                        Some(mub_core::InstanceState::Running) => {
                                            let pid = status.and_then(|s| s.pid).unwrap_or(0);
                                            theme::term_badge(
                                                ui,
                                                &format!("● RUNNING PID:{pid}"),
                                                palette.mr,
                                                palette.mr_bg,
                                            );
                                        }
                                        Some(mub_core::InstanceState::Preparing) => {
                                            let prog = status
                                                .and_then(|s| s.progress.as_deref())
                                                .unwrap_or("PREPARING");
                                            theme::term_badge(
                                                ui,
                                                &format!("◐ {prog}"),
                                                palette.warn,
                                                palette.warn_bg,
                                            );
                                        }
                                        Some(mub_core::InstanceState::Restarting {
                                            attempt,
                                            ..
                                        }) => {
                                            theme::term_badge(
                                                ui,
                                                &format!("↻ RESTARTING #{attempt}"),
                                                palette.warn,
                                                palette.warn_bg,
                                            );
                                        }
                                        Some(mub_core::InstanceState::Failed { .. }) => {
                                            theme::term_badge(
                                                ui,
                                                "× FAILED",
                                                palette.danger,
                                                palette.danger_bg,
                                            );
                                        }
                                        _ => {
                                            theme::term_badge_bordered(
                                                ui,
                                                "○ IDLE",
                                                palette.ink_muted,
                                                Color32::TRANSPARENT,
                                                palette.border,
                                            );
                                        }
                                    }

                                    if upd_count > 0 {
                                        theme::term_badge(
                                            ui,
                                            &format!("↑ {upd_count} UPD"),
                                            palette.warn,
                                            palette.warn_bg,
                                        );
                                    }
                                });

                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(
                                        RichText::new(format!("MC {}", p.mc_version))
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.meta),
                                    );
                                    ui.label(
                                        RichText::new("│")
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.border_hi),
                                    );
                                    ui.label(
                                        RichText::new(&loader_str)
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.meta),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "│ ACCT: {} │ RAM: {}M │ MODS: {} │ TIME: {}",
                                            acc_name,
                                            p.memory_max_mb,
                                            mods_count,
                                            format_playtime(p.playtime_secs)
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_muted),
                                    );
                                    if let Some(srv) = &p.quick_connect
                                        && !srv.trim().is_empty()
                                    {
                                        ui.label(
                                            RichText::new("│")
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.border_hi),
                                        );
                                        ui.label(
                                            RichText::new(srv)
                                                .monospace()
                                                .size(11.0)
                                                .color(palette.player),
                                        );
                                    }
                                });
                            },
                        );

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::term_button(ui, palette, "LOGS", ButtonTone::Subtle).clicked()
                            {
                                to_logs = Some(p.id.clone());
                            }
                            if theme::term_button(ui, palette, "MANAGE", ButtonTone::Secondary)
                                .clicked()
                            {
                                to_manage = Some(p.id.clone());
                            }
                            if is_active {
                                if theme::term_button(ui, palette, "[■] STOP", ButtonTone::Danger)
                                    .clicked()
                                {
                                    to_stop.push(p.id.clone());
                                }
                            } else if theme::term_button(ui, palette, "[▶] PLAY", ButtonTone::Cta)
                                .clicked()
                            {
                                to_launch.push(p.clone());
                            }
                        });
                    });
                });
                ui.add_space(5.0);
            }
        });

        if !to_launch.is_empty() {
            self.launch_profiles(to_launch);
        }
        for id in to_stop {
            self.stop_profile(id);
        }
        if let Some(pid) = to_manage {
            self.open_instance_detail(&pid);
        }
        if let Some(pid) = to_logs {
            self.open_instance_console(&pid);
        }
    }

    fn ui_selection_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        let sel_count = self.selected_profiles.len();
        let mut pending_op: Option<BulkEditOp> = None;

        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                theme::term_badge(
                    ui,
                    &format!("{sel_count} SELECTED"),
                    palette.on_focus,
                    palette.focus,
                );

                let sel_ids: Vec<String> = self
                    .profiles
                    .profiles
                    .iter()
                    .filter(|p| self.selected_profiles.contains(&p.id))
                    .map(|p| p.id.clone())
                    .collect();

                if ui
                    .add_enabled_ui(!self.fleet_updating, |ui| {
                        theme::term_button(
                            ui,
                            palette,
                            &format!("[↑] UPDATE MODS ({sel_count})"),
                            ButtonTone::Warn,
                        )
                    })
                    .inner
                    .clicked()
                {
                    self.trigger_fleet_mod_update(ctx, sel_ids.clone());
                }

                if theme::term_button(ui, palette, "[■] STOP SEL", ButtonTone::Danger).clicked() {
                    for id in &sel_ids {
                        if self.statuses.get(id).is_some_and(|s| s.state.is_active()) {
                            self.stop_profile(id.clone());
                        }
                    }
                }

                if sel_count == 1
                    && let Some(src_id) = sel_ids.first()
                    && let Some(src) = self.profiles.get(src_id).cloned()
                {
                    theme::term_toggle(
                        ui,
                        palette,
                        &mut self.bulk_clone_with_content,
                        "CLONE WITH CONTENT",
                        palette.meta,
                    );
                    if theme::term_button(ui, palette, "CLONE", ButtonTone::Secondary).clicked() {
                        let clone_name = unique_profile_clone_name(&src.name, &self.profiles);
                        match Profile::clone_with_content(
                            &self.paths,
                            &src,
                            &clone_name,
                            self.bulk_clone_with_content,
                        ) {
                            Ok(cloned) => {
                                let cid = cloned.id.clone();
                                self.profiles.upsert(cloned);
                                self.save_profiles();
                                self.mod_count_cache.remove(&cid);
                                self.push_toast(
                                    ToastTone::Focus,
                                    format!("Cloned '{}' -> '{clone_name}'", src.name),
                                );
                            }
                            Err(e) => {
                                self.push_toast(ToastTone::Danger, format!("Clone failed: {e}"));
                            }
                        }
                    }
                }

                if sel_count >= 2 {
                    let edit_lbl = if self.show_bulk_edit {
                        "HIDE BULK EDIT"
                    } else {
                        "[✎] BULK EDIT"
                    };
                    if theme::term_button(ui, palette, edit_lbl, ButtonTone::Focus).clicked() {
                        self.show_bulk_edit = !self.show_bulk_edit;
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                        self.selected_profiles.clear();
                        self.show_bulk_edit = false;
                    }
                    if theme::term_button(ui, palette, "SELECT ALL", ButtonTone::Subtle).clicked() {
                        for p in &self.profiles.profiles {
                            self.selected_profiles.insert(p.id.clone());
                        }
                    }
                });
            });

            if self.show_bulk_edit && sel_count >= 2 {
                ui.add_space(6.0);
                theme::term_divider(ui, palette);
                ui.add_space(4.0);
                theme::section_header(
                    ui,
                    palette,
                    &format!("BULK EDIT ({sel_count} PROFILES)"),
                    palette.focus,
                );
                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("GROUP:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bulk_group)
                            .hint_text("empty clears")
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(110.0),
                    );
                    if theme::term_button(ui, palette, "APPLY GROUP", ButtonTone::Secondary)
                        .clicked()
                    {
                        let g = self.bulk_group.trim();
                        pending_op =
                            Some(BulkEditOp::Group((!g.is_empty()).then(|| g.to_string())));
                    }

                    ui.separator();
                    ui.label(
                        RichText::new("RAM MIN/MAX:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.bulk_mem_min)
                            .range(128..=16384)
                            .speed(64),
                    );
                    ui.add(
                        egui::DragValue::new(&mut self.bulk_mem_max)
                            .range(256..=32768)
                            .speed(128),
                    );
                    if theme::term_button(ui, palette, "APPLY RAM", ButtonTone::Secondary).clicked()
                    {
                        pending_op = Some(BulkEditOp::Memory(
                            self.bulk_mem_min.min(self.bulk_mem_max),
                            self.bulk_mem_max.max(self.bulk_mem_min),
                        ));
                    }

                    ui.separator();
                    ui.label(
                        RichText::new("SERVER:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.bulk_quick_connect)
                            .hint_text("host:port")
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(130.0),
                    );
                    if theme::term_button(ui, palette, "APPLY SERVER", ButtonTone::Secondary)
                        .clicked()
                    {
                        let s = self.bulk_quick_connect.trim();
                        pending_op = Some(BulkEditOp::QuickConnect(
                            (!s.is_empty()).then(|| s.to_string()),
                        ));
                    }
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("AUTO-RESTART:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if theme::term_button(ui, palette, "ON", ButtonTone::Warn).clicked() {
                        pending_op = Some(BulkEditOp::AutoRestart(true));
                    }
                    if theme::term_button(ui, palette, "OFF", ButtonTone::Subtle).clicked() {
                        pending_op = Some(BulkEditOp::AutoRestart(false));
                    }

                    ui.separator();
                    ui.label(
                        RichText::new("HIDE WINDOW:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if theme::term_button(ui, palette, "HIDE", ButtonTone::Bot).clicked() {
                        pending_op = Some(BulkEditOp::HideWindow(Some(true)));
                    }
                    if theme::term_button(ui, palette, "SHOW", ButtonTone::Player).clicked() {
                        pending_op = Some(BulkEditOp::HideWindow(Some(false)));
                    }
                    if theme::term_button(ui, palette, "DEFAULT", ButtonTone::Subtle).clicked() {
                        pending_op = Some(BulkEditOp::HideWindow(None));
                    }
                });

                ui.add_space(4.0);
                self.version_cache.ensure_mc_loaded(&self.rt, ctx);
                self.version_cache.ensure_loader_loaded(
                    &self.rt,
                    ctx,
                    &self.bulk_mc_version,
                    self.bulk_loader_choice,
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("MC + LOADER:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if self.version_cache.render_mc_picker(
                        ui,
                        palette,
                        &self.rt,
                        McPickerState {
                            id_salt: "bulk_mc_combo",
                            mc_version: &mut self.bulk_mc_version,
                            show_snapshots: &mut self.bulk_show_snapshots,
                            search: &mut self.bulk_mc_search,
                        },
                    ) {
                        self.bulk_loader_ver.clear();
                    }
                    self.version_cache.render_loader_picker(
                        ui,
                        palette,
                        &self.rt,
                        LoaderPickerState {
                            id_salt: "bulk_loader_combo",
                            mc_version: &self.bulk_mc_version,
                            choice: &mut self.bulk_loader_choice,
                            loader_version: &mut self.bulk_loader_ver,
                            allow_forge_preserve: false,
                        },
                    );
                    let loader_ok = self.bulk_loader_choice == LoaderChoice::Vanilla
                        || !self.bulk_loader_ver.trim().is_empty();
                    if ui
                        .add_enabled_ui(
                            !self.bulk_mc_version.trim().is_empty() && loader_ok,
                            |ui| {
                                theme::term_button(ui, palette, "APPLY VERSION", ButtonTone::Focus)
                            },
                        )
                        .inner
                        .clicked()
                    {
                        pending_op = Some(BulkEditOp::McAndLoader(
                            self.bulk_mc_version.trim().to_string(),
                            self.bulk_loader_choice.to_mod_loader(&self.bulk_loader_ver),
                        ));
                    }
                });
            }
        });

        if let Some(op) = pending_op {
            let mut touched = 0usize;
            for p in &mut self.profiles.profiles {
                if !self.selected_profiles.contains(&p.id) {
                    continue;
                }
                touched += 1;
                match &op {
                    BulkEditOp::Group(g) => p.group = g.clone(),
                    BulkEditOp::Memory(min_mb, max_mb) => {
                        p.memory_min_mb = *min_mb;
                        p.memory_max_mb = *max_mb;
                    }
                    BulkEditOp::QuickConnect(s) => p.quick_connect = s.clone(),
                    BulkEditOp::McAndLoader(mc, loader) => {
                        p.mc_version = mc.clone();
                        p.mod_loader = loader.clone();
                    }
                    BulkEditOp::AutoRestart(v) => p.auto_restart = *v,
                    BulkEditOp::HideWindow(hw) => match hw {
                        None => p.hide_window = None,
                        Some(v) => {
                            let kind_def = matches!(p.kind, ProfileKind::Bot);
                            p.hide_window = (*v != kind_def).then_some(*v);
                        }
                    },
                }
            }
            if touched > 0 {
                self.save_profiles();
                self.push_toast(
                    ToastTone::Focus,
                    format!("Applied bulk edit to {touched} profile(s)"),
                );
            }
        }
    }

    fn ui_import_pack_drawer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    "IMPORT .MRPACK OR CURSEFORGE .ZIP PACK",
                    palette.cf,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLOSE", ButtonTone::Subtle).clicked() {
                        self.show_import_pack = false;
                    }
                });
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Paste a path to a .mrpack / CurseForge .zip below, or drag-and-drop the pack file directly onto this window.",
                )
                .monospace()
                .size(11.0)
                .color(palette.ink_muted),
            );
            ui.add_space(6.0);
            egui::Grid::new("import_pack_grid")
                .num_columns(2)
                .spacing([14.0, 6.0])
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("PACK FILE PATH")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.import_pack_path)
                            .hint_text(r"C:\path\to\modpack.mrpack or modpack.zip")
                            .font(egui::FontId::monospace(12.0))
                            .desired_width(420.0),
                    );
                    ui.end_row();

                    ui.label(
                        RichText::new("PROFILE NAME (OPT)")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.import_pack_name)
                            .hint_text("leave empty to use pack manifest name")
                            .font(egui::FontId::monospace(12.0))
                            .desired_width(260.0),
                    );
                    ui.end_row();

                    ui.label(
                        RichText::new("PROFILE KIND")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.horizontal(|ui| {
                        if theme::term_button(
                            ui,
                            palette,
                            "PLAYER",
                            if self.import_pack_kind == ProfileKind::Player {
                                ButtonTone::Player
                            } else {
                                ButtonTone::Subtle
                            },
                        )
                        .clicked()
                        {
                            self.import_pack_kind = ProfileKind::Player;
                        }
                        if theme::term_button(
                            ui,
                            palette,
                            "BOT",
                            if self.import_pack_kind == ProfileKind::Bot {
                                ButtonTone::Bot
                            } else {
                                ButtonTone::Subtle
                            },
                        )
                        .clicked()
                        {
                            self.import_pack_kind = ProfileKind::Bot;
                        }
                    });
                    ui.end_row();
                });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let can_import = !self.importing_pack && !self.import_pack_path.trim().is_empty();
                let lbl = if self.importing_pack {
                    "IMPORTING..."
                } else {
                    "IMPORT PACK"
                };
                if ui
                    .add_enabled_ui(can_import, |ui| {
                        theme::term_button(ui, palette, lbl, ButtonTone::Cta)
                    })
                    .inner
                    .clicked()
                {
                    let p = PathBuf::from(self.import_pack_path.trim().trim_matches('"'));
                    let name = {
                        let n = self.import_pack_name.trim();
                        if n.is_empty() {
                            None
                        } else {
                            Some(n.to_string())
                        }
                    };
                    self.spawn_import_pack(ctx, p, name, self.import_pack_kind);
                }
                if theme::term_button(ui, palette, "CANCEL", ButtonTone::Subtle).clicked() {
                    self.show_import_pack = false;
                }
            });
        });
    }

    fn ui_new_profile_drawer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, palette: &Palette) {
        self.version_cache.ensure_mc_loaded(&self.rt, ctx);
        self.version_cache.ensure_loader_loaded(
            &self.rt,
            ctx,
            &self.new_prof_mc_version,
            self.new_prof_loader_choice,
        );

        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    "CREATE NEW PROFILE (LIVE MOJANG + LOADER PICKER)",
                    palette.focus,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLOSE", ButtonTone::Subtle).clicked() {
                        self.show_new_profile = false;
                    }
                });
            });
            ui.add_space(6.0);

            ui.columns(2, |cols| {
                cols[0].vertical(|ui| {
                    ui.label(
                        RichText::new("PROFILE NAME")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_prof_name)
                            .hint_text("e.g. FarmBot-04")
                            .font(egui::FontId::monospace(12.0))
                            .desired_width(ui.available_width()),
                    );
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("MINECRAFT VERSION (LIVE MOJANG)")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    if self.version_cache.render_mc_picker(
                        ui,
                        palette,
                        &self.rt,
                        McPickerState {
                            id_salt: "new_prof_mc_combo",
                            mc_version: &mut self.new_prof_mc_version,
                            show_snapshots: &mut self.new_prof_show_snapshots,
                            search: &mut self.new_prof_mc_search,
                        },
                    ) {
                        self.new_prof_loader_ver.clear();
                        self.version_cache.ensure_loader_loaded(
                            &self.rt,
                            ctx,
                            &self.new_prof_mc_version,
                            self.new_prof_loader_choice,
                        );
                    }
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("MOD LOADER")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    self.version_cache.render_loader_picker(
                        ui,
                        palette,
                        &self.rt,
                        LoaderPickerState {
                            id_salt: "new_prof_loader_combo",
                            mc_version: &self.new_prof_mc_version,
                            choice: &mut self.new_prof_loader_choice,
                            loader_version: &mut self.new_prof_loader_ver,
                            allow_forge_preserve: false,
                        },
                    );
                });

                cols[1].vertical(|ui| {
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
                                    if self.new_prof_kind == ProfileKind::Player {
                                        ButtonTone::Player
                                    } else {
                                        ButtonTone::Subtle
                                    },
                                )
                                .clicked()
                                {
                                    self.new_prof_kind = ProfileKind::Player;
                                    self.new_prof_ram_max = 4096;
                                }
                                if theme::term_button(
                                    ui,
                                    palette,
                                    "BOT",
                                    if self.new_prof_kind == ProfileKind::Bot {
                                        ButtonTone::Bot
                                    } else {
                                        ButtonTone::Subtle
                                    },
                                )
                                .clicked()
                                {
                                    self.new_prof_kind = ProfileKind::Bot;
                                    self.new_prof_ram_max = 1024;
                                }
                            });
                        });

                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("MAX RAM (MB)")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.add(
                                egui::DragValue::new(&mut self.new_prof_ram_max)
                                    .range(256..=32768)
                                    .speed(128),
                            );
                        });

                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("GROUP (OPT)")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_prof_group)
                                    .hint_text("BOT-SWARM")
                                    .font(egui::FontId::monospace(12.0))
                                    .desired_width(120.0),
                            );
                        });
                    });

                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("ASSIGNED ACCOUNT")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    let acc_label = self
                        .new_prof_account_id
                        .as_deref()
                        .and_then(|id| self.accounts.get(id))
                        .map(|a| format!("{} ({})", a.username, a.role))
                        .unwrap_or_else(|| "<None>".to_string());
                    egui::ComboBox::from_id_salt("new_prof_acc_combo")
                        .selected_text(acc_label)
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.new_prof_account_id, None, "<None>");
                            for acc in &self.accounts.accounts {
                                ui.selectable_value(
                                    &mut self.new_prof_account_id,
                                    Some(acc.id.clone()),
                                    format!("{} ({})", acc.username, acc.role),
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
                        egui::TextEdit::singleline(&mut self.new_prof_server)
                            .hint_text("play.smp.gg:25565")
                            .font(egui::FontId::monospace(12.0))
                            .desired_width(ui.available_width()),
                    );
                });
            });

            ui.add_space(8.0);
            let loader_ok = self.new_prof_loader_choice == LoaderChoice::Vanilla
                || !self.new_prof_loader_ver.trim().is_empty();
            let name_ok = !self.new_prof_name.trim().is_empty();
            let mc_ok = !self.new_prof_mc_version.trim().is_empty();
            let can_create = name_ok && mc_ok && loader_ok;

            ui.horizontal(|ui| {
                if !loader_ok {
                    ui.label(
                        RichText::new(format!(
                            "Waiting for a valid {} loader version for MC {} (will not fall back to Vanilla).",
                            self.new_prof_loader_choice.label(),
                            self.new_prof_mc_version
                        ))
                        .monospace()
                        .size(11.0)
                        .color(palette.warn),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled_ui(can_create, |ui| {
                            theme::term_button(ui, palette, "CREATE PROFILE", ButtonTone::Cta)
                        })
                        .inner
                        .clicked()
                    {
                        let loader = self
                            .new_prof_loader_choice
                            .to_mod_loader(&self.new_prof_loader_ver);
                        let mut p = Profile::new(
                            self.new_prof_name.trim(),
                            self.new_prof_kind,
                            self.new_prof_mc_version.trim(),
                            loader.clone(),
                        );
                        p.memory_max_mb = self.new_prof_ram_max;
                        p.account_id = self.new_prof_account_id.clone();
                        if !self.new_prof_server.trim().is_empty() {
                            p.quick_connect = Some(self.new_prof_server.trim().to_string());
                        }
                        if !self.new_prof_group.trim().is_empty() {
                            p.group = Some(self.new_prof_group.trim().to_string());
                        }
                        let pname = p.name.clone();
                        let pid = p.id.clone();
                        let mc = p.mc_version.clone();
                        self.profiles.upsert(p);
                        self.save_profiles();
                        self.target_profile_id = Some(pid);
                        self.new_prof_name.clear();
                        self.new_prof_group.clear();
                        self.show_new_profile = false;
                        self.push_toast(
                            if self.new_prof_kind == ProfileKind::Bot {
                                ToastTone::Bot
                            } else {
                                ToastTone::Player
                            },
                            format!("Created profile '{pname}' ({mc} · {loader})"),
                        );
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Subtle).clicked() {
                        self.show_new_profile = false;
                    }
                });
            });
        });
    }
}

fn unique_profile_clone_name(base: &str, profiles: &mub_core::ProfileStore) -> String {
    let first = format!("{base}-Copy");
    if profiles.find_by_name(&first).is_none() {
        return first;
    }
    for idx in 2..=99 {
        let cand = format!("{base}-Copy-{idx}");
        if profiles.find_by_name(&cand).is_none() {
            return cand;
        }
    }
    format!("{base}-Copy-{}", profiles.profiles.len() + 1)
}
