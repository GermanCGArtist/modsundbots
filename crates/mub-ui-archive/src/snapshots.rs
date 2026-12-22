use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use eframe::egui::{self, RichText};
use mub_archive::{
    ArchiveEngine, ArchiveSnapshot, RebuildRequest, RebuildScope, RebuildTarget, RepoSource,
    rebuild_snapshots,
};
use mub_core::open_in_file_manager;
use tokio::sync::mpsc;

use super::{
    ArchiveAction, ArchiveBgEvent, ArchiveSubTab, ArchiveViewState, FolderPickTarget,
    RebuildModeChoice,
};
use mub_ui::theme::{self, ButtonTone};
use mub_ui::{AppCtx, ToastTone};

impl ArchiveViewState {
    pub(super) fn ui_snapshots_rebuild_tab(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;
        let profiles = app.profiles;
        let Some(repo) = self.active_repo().cloned() else {
            return;
        };

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("SOURCE:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                );
                if repo.has_local()
                    && theme::term_button(
                        ui,
                        palette,
                        "LOCAL REPO",
                        if self.snapshot_source == RepoSource::Local {
                            ButtonTone::Focus
                        } else {
                            ButtonTone::Secondary
                        },
                    )
                    .clicked()
                    && self.snapshot_source != RepoSource::Local
                {
                    self.snapshot_source = RepoSource::Local;
                    self.loaded_repo_key = None;
                }
                if repo.has_remote()
                    && theme::term_button(
                        ui,
                        palette,
                        "GOOGLE DRIVE (rclone)",
                        if self.snapshot_source == RepoSource::GoogleDrive {
                            ButtonTone::Focus
                        } else {
                            ButtonTone::Secondary
                        },
                    )
                    .clicked()
                    && self.snapshot_source != RepoSource::GoogleDrive
                {
                    self.snapshot_source = RepoSource::GoogleDrive;
                    self.loaded_repo_key = None;
                }

                ui.add_space(8.0);
                theme::term_search_bar(
                    ui,
                    palette,
                    &mut self.snap_search,
                    "/",
                    "search day tag or snapshot ID...",
                    280.0,
                );

                ui.add_sized(
                    [150.0, 24.0],
                    egui::TextEdit::singleline(&mut self.range_input)
                        .hint_text("e.g. 695-704")
                        .font(egui::FontId::monospace(11.5)),
                );
                if theme::term_button(ui, palette, "SELECT RANGE", ButtonTone::Secondary).clicked()
                {
                    self.select_day_range();
                }
                if theme::term_button(ui, palette, "CLEAR SEL", ButtonTone::Subtle).clicked() {
                    self.selected_snapshot_ids.clear();
                }
            });
        });

        ui.add_space(6.0);
        let drawer_h = if self.console_drawer_open {
            165.0
        } else {
            36.0
        };
        let list_h = (ui.available_height() - drawer_h - 60.0).max(160.0);

        ui.columns(2, |cols| {
            theme::term_surface(&mut cols[0], palette, |ui| {
                let col_w = ui.available_width();
                ui.set_width(col_w);
                ui.set_max_width(col_w);
                theme::section_header(
                    ui,
                    palette,
                    &format!(
                        "SNAPSHOTS ({} · {} selected)",
                        self.snapshots.len(),
                        self.selected_snapshot_ids.len()
                    ),
                    palette.ink,
                );
                ui.add_space(4.0);
                if self.loading_snapshots && self.snapshots.is_empty() {
                    ui.label(
                        RichText::new("Loading snapshots from repository...")
                            .monospace()
                            .size(11.5)
                            .color(palette.focus),
                    );
                } else if self.snapshots.is_empty() {
                    ui.label(
                        RichText::new("No snapshots found yet.")
                            .monospace()
                            .size(11.5)
                            .color(palette.ink_muted),
                    );
                } else {
                    if self.loading_snapshots {
                        ui.label(
                            RichText::new("Refreshing snapshots in background...")
                                .monospace()
                                .size(10.5)
                                .color(palette.focus),
                        );
                    }
                    let q = self.snap_search.trim().to_ascii_lowercase();
                    egui::ScrollArea::vertical()
                        .id_salt("snapshots_list_scroll")
                        .auto_shrink([false, false])
                        .max_height(list_h)
                        .show(ui, |ui| {
                            let row_max_w = ui.available_width();
                            for snap in &self.snapshots {
                                let lbl = snap.display_label();
                                if !q.is_empty()
                                    && !lbl.to_ascii_lowercase().contains(&q)
                                    && !snap.short_id.to_ascii_lowercase().contains(&q)
                                {
                                    continue;
                                }
                                let mut on = self.selected_snapshot_ids.contains(&snap.id);
                                let show_short_id = !snap.short_id.is_empty()
                                    && !lbl.starts_with(&snap.short_id);
                                let short_time = snap.time.get(..19).unwrap_or(&snap.time);
                                let mut job = egui::text::LayoutJob::default();
                                job.append(
                                    lbl,
                                    0.0,
                                    egui::TextFormat {
                                        font_id: egui::FontId::monospace(11.5),
                                        color: if on { palette.focus } else { palette.ink },
                                        ..Default::default()
                                    },
                                );
                                if show_short_id {
                                    job.append(
                                        &format!("  {}", snap.short_id),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: egui::FontId::monospace(10.5),
                                            color: palette.meta,
                                            ..Default::default()
                                        },
                                    );
                                }
                                if !short_time.is_empty() {
                                    job.append(
                                        &format!("  {short_time}"),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: egui::FontId::monospace(10.5),
                                            color: palette.ink_muted,
                                            ..Default::default()
                                        },
                                    );
                                }
                                let tooltip = if show_short_id {
                                    format!("{lbl}\nID: {}\n{short_time}", snap.short_id)
                                } else {
                                    format!("{lbl}\n{short_time}")
                                };

                                ui.allocate_ui_with_layout(
                                    egui::vec2(row_max_w, 24.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                                        if theme::term_toggle(
                                            ui,
                                            palette,
                                            &mut on,
                                            "",
                                            palette.focus,
                                        )
                                        .changed()
                                        {
                                            if on {
                                                self.selected_snapshot_ids
                                                    .insert(snap.id.clone());
                                            } else {
                                                self.selected_snapshot_ids.remove(&snap.id);
                                            }
                                        }
                                        let lbl_resp = ui
                                            .add(
                                                egui::Label::new(job)
                                                    .truncate()
                                                    .selectable(false)
                                                    .sense(egui::Sense::click()),
                                            )
                                            .on_hover_text(tooltip);
                                        if lbl_resp.clicked() {
                                            if on {
                                                self.selected_snapshot_ids.remove(&snap.id);
                                            } else {
                                                self.selected_snapshot_ids
                                                    .insert(snap.id.clone());
                                            }
                                        }
                                    },
                                );
                            }
                        });
                }
            });

            theme::term_surface(&mut cols[1], palette, |ui| {
                ui.set_width(ui.available_width());
                theme::section_header(ui, palette, "REBUILD SELECTED DAYS", palette.focus);
                ui.add_space(6.0);

                ui.label(
                    RichText::new("1. CONTENT SCOPE:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.radio_value(
                        &mut self.rebuild_scope,
                        RebuildScope::WorldOnly,
                        "World Only (world/)",
                    );
                    ui.radio_value(
                        &mut self.rebuild_scope,
                        RebuildScope::FullSnapshot,
                        "Full Snapshot (+ renders & extras)",
                    );
                });

                ui.add_space(6.0);
                ui.label(
                    RichText::new("2. OUTPUT MODE:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.radio_value(
                        &mut self.rebuild_mode,
                        RebuildModeChoice::Folder,
                        "Extracted Folder",
                    );
                    ui.radio_value(
                        &mut self.rebuild_mode,
                        RebuildModeChoice::Zip,
                        "Export .zip",
                    );
                    ui.radio_value(
                        &mut self.rebuild_mode,
                        RebuildModeChoice::InstanceSaves,
                        "Into Instance saves/",
                    );
                });

                ui.add_space(6.0);
                match self.rebuild_mode {
                    RebuildModeChoice::Folder => {
                        ui.label(
                            RichText::new("OUTPUT DIRECTORY:")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            let w = (ui.available_width() - 80.0).max(120.0);
                            ui.add_sized(
                                [w, 24.0],
                                egui::TextEdit::singleline(&mut self.rebuild_dest_folder)
                                    .font(egui::FontId::monospace(11.5)),
                            );
                            if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.spawn_pick_folder(
                                    rt,
                                    ctx,
                                    FolderPickTarget::RebuildDestFolder,
                                    &self.rebuild_dest_folder,
                                );
                            }
                        });
                    }
                    RebuildModeChoice::Zip => {
                        ui.label(
                            RichText::new("ZIP OUTPUT DIRECTORY:")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            let w = (ui.available_width() - 80.0).max(120.0);
                            ui.add_sized(
                                [w, 24.0],
                                egui::TextEdit::singleline(&mut self.rebuild_zip_folder)
                                    .font(egui::FontId::monospace(11.5)),
                            );
                            if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.spawn_pick_folder(
                                    rt,
                                    ctx,
                                    FolderPickTarget::RebuildZipFolder,
                                    &self.rebuild_zip_folder,
                                );
                            }
                        });
                    }
                    RebuildModeChoice::InstanceSaves => {
                        ui.label(
                            RichText::new("TARGET MINECRAFT INSTANCE:")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        let sel_name = self
                            .rebuild_profile_id
                            .as_deref()
                            .and_then(|id| profiles.get(id))
                            .map(|p| format!("{} (MC {})", p.name, p.mc_version))
                            .unwrap_or_else(|| "<no instances>".into());
                        egui::ComboBox::from_id_salt("rebuild_instance_select")
                            .selected_text(RichText::new(sel_name).monospace().size(11.5))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for p in &profiles.profiles {
                                    let lbl = format!("{} (MC {})", p.name, p.mc_version);
                                    if ui
                                        .selectable_label(
                                            self.rebuild_profile_id.as_deref() == Some(&p.id),
                                            lbl,
                                        )
                                        .clicked()
                                    {
                                        self.rebuild_profile_id = Some(p.id.clone());
                                    }
                                }
                            });
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("SAVE NAME PREFIX:")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_sized(
                            [ui.available_width(), 24.0],
                            egui::TextEdit::singleline(&mut self.rebuild_world_prefix)
                                .font(egui::FontId::monospace(11.5)),
                        );
                    }
                }

                ui.add_space(10.0);
                let sel_snaps: Vec<ArchiveSnapshot> = self
                    .snapshots
                    .iter()
                    .filter(|s| self.selected_snapshot_ids.contains(&s.id))
                    .cloned()
                    .collect();

                ui.horizontal(|ui| {
                    let btn_lbl = format!("REBUILD SELECTED ({})", sel_snaps.len());
                    if theme::term_button(ui, palette, &btn_lbl, ButtonTone::Cta).clicked()
                        && !self.job_running
                    {
                        if sel_snaps.is_empty() {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                "Select one or more snapshots on the left.".into(),
                            ));
                        } else {
                            let target_opt = match self.rebuild_mode {
                                RebuildModeChoice::Folder => Some(RebuildTarget::ExtractToFolder(
                                    PathBuf::from(self.rebuild_dest_folder.trim()),
                                )),
                                RebuildModeChoice::Zip => Some(RebuildTarget::ExportAsZip(
                                    PathBuf::from(self.rebuild_zip_folder.trim()),
                                )),
                                RebuildModeChoice::InstanceSaves => {
                                    if let Some(ref pid) = self.rebuild_profile_id {
                                        Some(RebuildTarget::IntoInstanceSaves {
                                            saves_dir: paths.saves_dir(pid),
                                            world_name_prefix: self.rebuild_world_prefix.clone(),
                                        })
                                    } else {
                                        actions.push(ArchiveAction::Toast(
                                            ToastTone::Warn,
                                            "Create an instance first or choose Folder/.zip."
                                                .into(),
                                        ));
                                        None
                                    }
                                }
                            };
                            if let Some(target) = target_opt {
                                self.pause_flag = None;
                                let cancel = Arc::new(AtomicBool::new(false));
                                self.cancel_flag = Some(Arc::clone(&cancel));
                                self.job_paused = false;
                                self.job_running = true;
                                self.job_done_items = 0;
                                self.job_total_items = sel_snaps.len();
                                self.job_progress = 0.05;
                                self.job_label =
                                    format!("Rebuilding {} snapshot(s)...", sel_snaps.len());
                                self.unzip_active.clear();
                                self.restic_active = Some((
                                    "RESTORE".into(),
                                    0.05,
                                    "Starting restic restore...".into(),
                                ));
                                self.last_rebuild_outputs.clear();
                                let src = self.snapshot_source;
                                let scope = self.rebuild_scope;
                                let tools_dir = paths.tools_dir();
                                let staging = paths.archive_staging_dir();
                                let tx = self.tx.clone();
                                let ctx_c = ctx.clone();
                                let r_clone = repo.clone();
                                let snaps_for_rebuild = sel_snaps.clone();
                                rt.spawn(async move {
                                    let (ptx, mut prx) = mpsc::unbounded_channel();
                                    let fwd_tx = tx.clone();
                                    let fwd_ctx = ctx_c.clone();
                                    let fwd = tokio::spawn(async move {
                                        while let Some(ev) = prx.recv().await {
                                            let _ = fwd_tx.send(ArchiveBgEvent::Progress(ev));
                                            fwd_ctx.request_repaint();
                                        }
                                    });
                                    rebuild_snapshots(
                                        RebuildRequest {
                                            tools_dir,
                                            cfg: r_clone,
                                            source: src,
                                            snapshots: snaps_for_rebuild,
                                            scope,
                                            target,
                                            default_staging: staging,
                                            cancel,
                                        },
                                        ptx,
                                    )
                                    .await;
                                    let _ = fwd.await;
                                    ctx_c.request_repaint();
                                });
                            }
                        }
                    }

                    if repo.engine == ArchiveEngine::Soho
                        && theme::term_button(
                            ui,
                            palette,
                            if sel_snaps.len() >= 2 {
                                "COMPARE IN MAP"
                            } else {
                                "VIEW IN MAP"
                            },
                            ButtonTone::Focus,
                        )
                        .on_hover_text(
                            "Open 03 MAP VIEW (select 1 snapshot to inspect, or 2+ to compare oldest vs newest)",
                        )
                        .clicked()
                    {
                        if sel_snaps.len() >= 2 {
                            let base_id = sel_snaps.first().map(|s| s.id.clone());
                            let cur_id = sel_snaps.last().map(|s| s.id.clone());
                            if let Some(cur) = cur_id {
                                self.map_view.jump_to_compare(&cur, base_id.as_deref());
                            }
                        } else if let Some(one) = sel_snaps.first().or_else(|| self.snapshots.last())
                        {
                            self.map_view.jump_to_compare(&one.id, None);
                        }
                        self.map_view.quick_mode = false;
                        self.sub_tab = ArchiveSubTab::MapView;
                    }

                    if let Some(first_out) = self.last_rebuild_outputs.first().cloned()
                        && theme::term_button(ui, palette, "OPEN OUTPUT", ButtonTone::Secondary)
                            .clicked()
                    {
                        let dir_to_open = if first_out.is_file() {
                            first_out.parent().unwrap_or(&first_out).to_path_buf()
                        } else {
                            first_out
                        };
                        let _ = open_in_file_manager(&dir_to_open);
                    }
                });
            });
        });

        ui.add_space(6.0);
        self.ui_console_drawer(ui, ctx, palette, actions);
    }
}
