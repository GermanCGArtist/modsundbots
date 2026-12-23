use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use eframe::egui::{self, Margin, RichText};
use mub_archive::{ArchiveItemMode, run_archive_queue};
use mub_core::AppPaths;
use tokio::sync::mpsc;

use super::{ArchiveAction, ArchiveBgEvent, ArchiveViewState, FolderPickTarget, fmt_bytes};
use mub_ui::ToastTone;
use mub_ui::theme::{self, ButtonTone, Palette};

impl ArchiveViewState {
    pub(super) fn ui_import_dedup_tab(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let Some(repo) = self.active_repo().cloned() else {
            return;
        };

        // Drop zone + path scanner
        theme::term_box(ui, palette.surface, palette.focus, Margin::same(10), |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("DROP .ZIP FILES OR A WORLD FOLDER ANYWHERE IN THIS WINDOW")
                                .monospace()
                                .size(12.5)
                                .strong()
                                .color(palette.focus),
                        );
                        ui.label(
                            RichText::new(
                                "Auto-detects Minecraft worlds (level.dat / region/*.mca), renders, and extras. Source files are strictly read-only.",
                            )
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_dim),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(ref linked) = repo.source_world_folder
                            && theme::term_button(
                                ui,
                                palette,
                                "RE-SCAN LINKED FOLDER",
                                ButtonTone::Focus,
                            )
                            .clicked()
                            && !self.scanning
                        {
                            let p = linked.clone();
                            self.manual_scan_path = p.display().to_string();
                            self.spawn_scan_paths(rt, ctx, vec![p]);
                        }
                    });
                });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("PATH:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                );
                let w = (ui.available_width() - 210.0).max(120.0);
                ui.add_sized(
                    [w, 24.0],
                    egui::TextEdit::singleline(&mut self.manual_scan_path)
                        .hint_text(r"e.g. D:\mc_world_archive\my_world\worlds")
                        .font(egui::FontId::monospace(11.5)),
                );
                if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                    .on_hover_text("Pick a folder using Windows Explorer")
                    .clicked()
                {
                    self.spawn_pick_folder(
                        rt,
                        ctx,
                        FolderPickTarget::ManualScanFolder,
                        &self.manual_scan_path,
                    );
                }
                let scan_lbl = if self.scanning {
                    "SCANNING..."
                } else {
                    "SCAN PATH"
                };
                if theme::term_button(ui, palette, scan_lbl, ButtonTone::Secondary).clicked()
                    && !self.scanning
                {
                    let p = PathBuf::from(self.manual_scan_path.trim().trim_matches('"'));
                    if p.exists() {
                        self.spawn_scan_paths(rt, ctx, vec![p]);
                    } else {
                        actions.push(ArchiveAction::Toast(
                            ToastTone::Warn,
                            format!("Path does not exist: {}", p.display()),
                        ));
                    }
                }
            });
        });

        ui.add_space(6.0);

        // Queue controls + Run bar
        let selected_count = self.queue.iter().filter(|q| q.selected).count();
        let selected_bytes: u64 = self
            .queue
            .iter()
            .filter(|q| q.selected)
            .map(|q| q.total_source_bytes)
            .sum();

        let drawer_h = if self.console_drawer_open {
            175.0
        } else {
            36.0
        };
        let queue_scroll_h = (ui.available_height() - drawer_h - 115.0).clamp(110.0, 340.0);

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    &format!("PREVIEW QUEUE ({}/{})", selected_count, self.queue.len()),
                    palette.ink,
                );
                ui.add_space(6.0);
                if theme::term_button(ui, palette, "SELECT NEW", ButtonTone::Secondary).clicked() {
                    for q in &mut self.queue {
                        q.selected = !q.already_in_repo && q.mode != ArchiveItemMode::EmptySkip;
                    }
                }
                if theme::term_button(ui, palette, "ALL", ButtonTone::Subtle).clicked() {
                    for q in &mut self.queue {
                        if q.mode != ArchiveItemMode::EmptySkip {
                            q.selected = true;
                        }
                    }
                }
                if theme::term_button(ui, palette, "NONE", ButtonTone::Subtle).clicked() {
                    for q in &mut self.queue {
                        q.selected = false;
                    }
                }
                if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked()
                    && !self.job_running
                {
                    self.queue.clear();
                    self.queue_status_msg.clear();
                }

                // Parallel unzip worker selector
                if let Some(r_mut) = self.active_repo_mut() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("UNZIP WORKERS:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    let worker_lbl = if r_mut.unzip_workers == 0 {
                        "AUTO".to_string()
                    } else {
                        format!("{}x", r_mut.unzip_workers)
                    };
                    let mut changed = false;
                    egui::ComboBox::from_id_salt("archive_unzip_workers")
                        .selected_text(RichText::new(worker_lbl).monospace().size(11.5))
                        .width(68.0)
                        .show_ui(ui, |ui| {
                            for (val, txt) in [
                                (0u8, "AUTO (SSD space-aware)"),
                                (1, "1x (Lowest SSD usage)"),
                                (2, "2x (Pipeline)"),
                                (3, "3x (Fast NVMe)"),
                                (4, "4x (Max)"),
                            ] {
                                if ui
                                    .selectable_label(r_mut.unzip_workers == val, txt)
                                    .clicked()
                                {
                                    r_mut.unzip_workers = val;
                                    changed = true;
                                }
                            }
                        });
                    if changed {
                        let _ = self.store.save(&paths.archives_file());
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !self.job_running
                        && theme::term_button(
                            ui,
                            palette,
                            &format!(
                                "START ARCHIVE ({selected_count} · {})",
                                fmt_bytes(selected_bytes)
                            ),
                            ButtonTone::Cta,
                        )
                        .clicked()
                    {
                        if selected_count == 0 {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                "Select at least one item in the queue.".into(),
                            ));
                        } else if !repo.has_local() {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                "Configure a Local Repository path first (EDIT repo).".into(),
                            ));
                        } else {
                            let pause = Arc::new(AtomicBool::new(false));
                            let cancel = Arc::new(AtomicBool::new(false));
                            self.pause_flag = Some(pause.clone());
                            self.cancel_flag = Some(cancel.clone());
                            self.job_paused = false;
                            self.job_running = true;
                            self.job_done_items = 0;
                            self.job_total_items = selected_count;
                            self.job_progress = 0.0;
                            self.job_label =
                                format!("Starting archive of {selected_count} item(s)...");
                            self.unzip_active.clear();
                            self.restic_active =
                                Some(("STARTING".into(), 0.0, "Preparing pipeline...".into()));
                            self.upload_pending_after_job =
                                repo.upload_after_archive && repo.has_remote();
                            let items_clone = self.queue.clone();
                            let tools_dir = paths.tools_dir();
                            let staging = paths.archive_staging_dir();
                            let tx = self.tx.clone();
                            let ctx_c = ctx.clone();
                            let r_clone = repo.clone();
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
                                run_archive_queue(
                                    r_clone,
                                    tools_dir,
                                    staging,
                                    items_clone,
                                    pause,
                                    cancel,
                                    ptx,
                                )
                                .await;
                                let _ = fwd.await;
                                ctx_c.request_repaint();
                            });
                        }
                    }

                    if repo.has_remote()
                        && let Some(r_mut) = self.active_repo_mut()
                        && theme::term_toggle(
                            ui,
                            palette,
                            &mut r_mut.upload_after_archive,
                            "Upload to Google Drive",
                            palette.player,
                        )
                        .changed()
                    {
                        let _ = self.store.save(&paths.archives_file());
                    }
                });
            });

            if !self.queue_status_msg.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(&self.queue_status_msg)
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_dim),
                );
            }

            if !self.queue.is_empty() {
                ui.add_space(4.0);
                theme::term_search_bar(
                    ui,
                    palette,
                    &mut self.queue_filter,
                    "/",
                    "filter queue by day or zip name...",
                    320.0,
                );
                ui.add_space(4.0);
                let qf = self.queue_filter.trim().to_ascii_lowercase();

                egui::ScrollArea::vertical()
                    .id_salt("archive_queue_scroll")
                    .max_height(queue_scroll_h)
                    .show(ui, |ui| {
                        for item in &mut self.queue {
                            if !qf.is_empty() && !item.label.to_ascii_lowercase().contains(&qf) {
                                continue;
                            }
                            ui.horizontal(|ui| {
                                theme::term_toggle(
                                    ui,
                                    palette,
                                    &mut item.selected,
                                    "",
                                    palette.focus,
                                );
                                ui.add_sized(
                                    [130.0, 22.0],
                                    egui::TextEdit::singleline(&mut item.label)
                                        .font(egui::FontId::monospace(11.5)),
                                );
                                let mode_col = match item.mode {
                                    ArchiveItemMode::Standard => palette.mr,
                                    ArchiveItemMode::MultiZip => palette.player,
                                    ArchiveItemMode::RendersOrExtrasOnly => palette.warn,
                                    ArchiveItemMode::EmptySkip => palette.ink_muted,
                                };
                                theme::term_badge_bordered(
                                    ui,
                                    item.mode.label(),
                                    mode_col,
                                    palette.bg,
                                    mode_col,
                                );
                                if item.already_in_repo {
                                    theme::term_badge(
                                        ui,
                                        "IN REPO",
                                        palette.on_focus,
                                        palette.meta,
                                    );
                                }
                                ui.label(
                                    RichText::new(fmt_bytes(item.total_source_bytes))
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.ink_dim),
                                );
                                let pzip = item
                                    .primary_zip
                                    .as_ref()
                                    .and_then(|p| p.file_name())
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("-");
                                let extra_txt = format!(
                                    "{pzip}  | png:{} extra:{}",
                                    item.renders.len(),
                                    item.secondary_world_zips.len()
                                        + item.non_world_zips.len()
                                        + item.other_files.len()
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(extra_txt)
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.ink_muted),
                                    )
                                    .truncate(),
                                );
                            });
                        }
                    });
            }
        });

        ui.add_space(6.0);
        self.ui_console_drawer(ui, ctx, palette, actions);
    }
}
