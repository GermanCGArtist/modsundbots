use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, RichText};
use mub_archive::{
    ArchiveEngine, ArchiveRepoConfig, SohoBackupMode, connect_google_drive,
    import_existing_restic_repo, import_existing_soho_repo, init_local_repo, init_local_soho_repo,
};
use mub_core::AppPaths;

use super::{ArchiveAction, ArchiveBgEvent, ArchiveViewState, FolderPickTarget, ImportModalTab};
use mub_ui::ToastTone;
use mub_ui::theme::{self, ButtonTone, Palette};

impl ArchiveViewState {
    pub(super) fn ui_repo_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let title = if self.editing_repo_id.is_some() {
            "EDIT ARCHIVE REPOSITORY"
        } else {
            "NEW ARCHIVE REPOSITORY"
        };
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(510.0)
            .show(ctx, |ui| {
                ui.set_width(490.0);

                if self.editing_repo_id.is_none() {
                    ui.label(
                        RichText::new("BACKEND ENGINE")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    let prev_engine = self.form_engine;
                    ui.horizontal(|ui| {
                        ui.radio_value(
                            &mut self.form_engine,
                            ArchiveEngine::Soho,
                            "Soho (Recommended · chunk-aware, fast, unencrypted)",
                        );
                        ui.radio_value(
                            &mut self.form_engine,
                            ArchiveEngine::Restic,
                            "Restic (encrypted)",
                        );
                    });
                    if self.form_engine != prev_engine {
                        if self.form_engine == ArchiveEngine::Soho
                            && self.form_local_path.contains("restic_repos")
                        {
                            self.form_local_path =
                                self.form_local_path.replace("restic_repos", "soho_repos");
                        } else if self.form_engine == ArchiveEngine::Restic
                            && self.form_local_path.contains("soho_repos")
                        {
                            self.form_local_path =
                                self.form_local_path.replace("soho_repos", "restic_repos");
                        }
                    }
                    ui.add_space(4.0);
                }

                ui.label(
                    RichText::new("NAME")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [480.0, 24.0],
                    egui::TextEdit::singleline(&mut self.form_name),
                );

                ui.label(
                    RichText::new("PROJECT TAG")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [480.0, 24.0],
                    egui::TextEdit::singleline(&mut self.form_project_tag),
                );

                let local_lbl = if self.form_engine == ArchiveEngine::Soho {
                    "LOCAL SOHO REPO PATH"
                } else {
                    "LOCAL RESTIC REPO PATH"
                };
                ui.label(
                    RichText::new(local_lbl)
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [400.0, 24.0],
                        egui::TextEdit::singleline(&mut self.form_local_path),
                    );
                    if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary).clicked() {
                        self.spawn_pick_folder(
                            rt,
                            ctx,
                            FolderPickTarget::NewRepoLocalPath,
                            &self.form_local_path,
                        );
                    }
                });

                let pw_matches = if self.form_engine == ArchiveEngine::Restic {
                    Self::render_password_pair(
                        ui,
                        palette,
                        (
                            "RESTIC PASSWORD (required by Restic)",
                            "CONFIRM PASSWORD (type twice)",
                        ),
                        &mut self.form_password,
                        &mut self.form_password_confirm,
                        &mut self.show_password,
                        480.0,
                    )
                } else {
                    ui.label(
                        RichText::new("SOHO STORAGE MODE")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.horizontal(|ui| {
                        ui.radio_value(
                            &mut self.form_soho_mode,
                            SohoBackupMode::Zstd,
                            "Chunk + Zstd",
                        );
                        ui.radio_value(
                            &mut self.form_soho_mode,
                            SohoBackupMode::Chunk,
                            "Raw Chunks",
                        );
                        ui.radio_value(
                            &mut self.form_soho_mode,
                            SohoBackupMode::Whole,
                            "Whole File",
                        );
                    });
                    ui.checkbox(
                        &mut self.form_soho_auto_index,
                        "Auto-build restore index after backups (faster restores)",
                    );
                    true
                };

                ui.checkbox(
                    &mut self.form_map_auto_ingest,
                    "Add each archived world to the Claudius web map",
                );

                ui.label(
                    RichText::new("GOOGLE DRIVE RCLONE REMOTE (optional)")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [480.0, 24.0],
                    egui::TextEdit::singleline(&mut self.form_rclone_remote)
                        .hint_text("e.g. gdrive:Minecraft/Backups/world_archive"),
                );

                ui.label(
                    RichText::new("LINKED SOURCE WORLD FOLDER (optional)")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [400.0, 24.0],
                        egui::TextEdit::singleline(&mut self.form_source_folder)
                            .hint_text(r"e.g. D:\mc_world_archive\my_world\worlds"),
                    );
                    if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary).clicked() {
                        self.spawn_pick_folder(
                            rt,
                            ctx,
                            FolderPickTarget::NewRepoSourceFolder,
                            &self.form_source_folder,
                        );
                    }
                });

                if self.form_engine == ArchiveEngine::Restic {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("MIN FREE GB")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.add_sized(
                                [105.0, 24.0],
                                egui::TextEdit::singleline(&mut self.form_min_free_gb),
                            );
                        });
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("CUSTOM STAGING DIR (optional)")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [290.0, 24.0],
                                    egui::TextEdit::singleline(&mut self.form_staging_dir),
                                );
                                if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                    .clicked()
                                {
                                    self.spawn_pick_folder(
                                        rt,
                                        ctx,
                                        FolderPickTarget::NewRepoStagingDir,
                                        &self.form_staging_dir,
                                    );
                                }
                            });
                        });
                    });
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        self.show_new_repo_modal = false;
                    }
                    let save_lbl = if self.modal_busy {
                        "SAVING..."
                    } else {
                        "SAVE & INIT"
                    };
                    if theme::term_button(ui, palette, save_lbl, ButtonTone::Cta).clicked()
                        && !self.modal_busy
                    {
                        let name = self.form_name.trim().to_string();
                        let pass = self.form_password.clone();
                        let is_soho = self.form_engine == ArchiveEngine::Soho;
                        if name.is_empty() || (!is_soho && !pw_matches) {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                if is_soho {
                                    "Repository name is required.".into()
                                } else {
                                    "Name is required and both password fields must match.".into()
                                },
                            ));
                        } else if is_soho && self.form_local_path.trim().is_empty() {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                "Soho repositories require a local repository path.".into(),
                            ));
                        } else {
                            let tag = if self.form_project_tag.trim().is_empty() {
                                name.clone()
                            } else {
                                self.form_project_tag.trim().to_string()
                            };
                            let local_opt = {
                                let t = self.form_local_path.trim().trim_matches('"');
                                if t.is_empty() {
                                    None
                                } else {
                                    Some(PathBuf::from(t))
                                }
                            };
                            let remote_opt = {
                                let t = self.form_rclone_remote.trim();
                                if t.is_empty() {
                                    None
                                } else {
                                    Some(t.to_string())
                                }
                            };
                            let mut cfg = if let Some(ref eid) = self.editing_repo_id
                                && let Some(existing) = self.store.get(eid)
                            {
                                let mut c = existing.clone();
                                c.name = name;
                                c.project_tag = tag;
                                c.local_repo_path = local_opt.clone();
                                c.password = pass.clone();
                                c.rclone_remote = remote_opt;
                                c.soho_mode = self.form_soho_mode;
                                c.soho_auto_index = self.form_soho_auto_index;
                                c.map_auto_ingest = self.form_map_auto_ingest;
                                c
                            } else if is_soho {
                                let mut c = ArchiveRepoConfig::new_soho(
                                    name,
                                    tag,
                                    local_opt.clone(),
                                    self.form_soho_mode,
                                    remote_opt,
                                );
                                c.soho_auto_index = self.form_soho_auto_index;
                                c.map_auto_ingest = self.form_map_auto_ingest;
                                c
                            } else {
                                let mut c = ArchiveRepoConfig::new(
                                    name,
                                    tag,
                                    local_opt.clone(),
                                    pass.clone(),
                                    remote_opt,
                                );
                                c.map_auto_ingest = self.form_map_auto_ingest;
                                c
                            };
                            cfg.staging_dir = {
                                let t = self.form_staging_dir.trim().trim_matches('"');
                                if t.is_empty() {
                                    None
                                } else {
                                    Some(PathBuf::from(t))
                                }
                            };
                            cfg.source_world_folder = {
                                let t = self.form_source_folder.trim().trim_matches('"');
                                if t.is_empty() {
                                    None
                                } else {
                                    Some(PathBuf::from(t))
                                }
                            };
                            cfg.min_free_gb = self.form_min_free_gb.trim().parse().unwrap_or(50.0);

                            self.modal_busy = true;
                            let tools_dir = paths.tools_dir();
                            let tx = self.tx.clone();
                            let ctx_c = ctx.clone();
                            rt.spawn(async move {
                                if let Some(ref lp) = local_opt {
                                    let init_res = if is_soho {
                                        let lp_c = lp.clone();
                                        tokio::task::spawn_blocking(move || {
                                            init_local_soho_repo(&lp_c)
                                        })
                                        .await
                                        .unwrap_or_else(
                                            |e| Err(mub_core::MubError::Launch(e.to_string())),
                                        )
                                    } else {
                                        init_local_repo(&tools_dir, lp, &pass).await
                                    };
                                    if let Err(e) = init_res {
                                        let _ = tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                        ctx_c.request_repaint();
                                        return;
                                    }
                                }
                                let _ = tx.send(ArchiveBgEvent::RepoCreated(cfg));
                                ctx_c.request_repaint();
                            });
                        }
                    }
                });
            });
    }

    pub(super) fn ui_import_existing_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        egui::Window::new("IMPORT EXISTING REPO OR WORLD ARCHIVE")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(550.0)
            .show(ctx, |ui| {
                ui.set_width(530.0);

                ui.horizontal(|ui| {
                    if theme::term_tab(
                        ui,
                        palette,
                        "FROM SOHO REPO",
                        self.import_modal_tab == ImportModalTab::SohoRepo,
                    )
                    .clicked()
                    {
                        self.import_modal_tab = ImportModalTab::SohoRepo;
                    }
                    ui.add_space(12.0);
                    if theme::term_tab(
                        ui,
                        palette,
                        "FROM RESTIC REPO (LOCAL / GDRIVE)",
                        self.import_modal_tab == ImportModalTab::ResticRepo,
                    )
                    .clicked()
                    {
                        self.import_modal_tab = ImportModalTab::ResticRepo;
                    }
                    ui.add_space(12.0);
                    if theme::term_tab(
                        ui,
                        palette,
                        "FROM EXISTING WORLD FOLDER",
                        self.import_modal_tab == ImportModalTab::WorldFolder,
                    )
                    .clicked()
                    {
                        self.import_modal_tab = ImportModalTab::WorldFolder;
                    }
                });
                theme::term_divider(ui, palette);
                ui.add_space(4.0);

                match self.import_modal_tab {
                    ImportModalTab::SohoRepo => {
                        ui.label(
                            RichText::new("LOCAL SOHO REPOSITORY FOLDER (contains SOHO marker):")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            ui.add_sized(
                                [440.0, 24.0],
                                egui::TextEdit::singleline(&mut self.imp_soho_path)
                                    .hint_text(r"D:\mc_world_archive\soho_repo"),
                            );
                            if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.spawn_pick_folder(
                                    rt,
                                    ctx,
                                    FolderPickTarget::ImportSohoLocalPath,
                                    &self.imp_soho_path,
                                );
                            }
                        });

                        ui.label(
                            RichText::new("SOHO STORAGE MODE (for new snapshots):")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.imp_soho_mode,
                                SohoBackupMode::Zstd,
                                "Chunk + Zstd",
                            );
                            ui.radio_value(
                                &mut self.imp_soho_mode,
                                SohoBackupMode::Chunk,
                                "Raw Chunks",
                            );
                            ui.radio_value(
                                &mut self.imp_soho_mode,
                                SohoBackupMode::Whole,
                                "Whole File",
                            );
                        });

                        ui.label(
                            RichText::new("OPTIONAL GOOGLE DRIVE REMOTE (for syncing):")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_sized(
                            [520.0, 24.0],
                            egui::TextEdit::singleline(&mut self.imp_soho_rclone)
                                .hint_text("gdrive:Minecraft/MyWorld/soho_repo"),
                        );

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.show_import_modal = false;
                            }
                            let lbl = if self.modal_busy {
                                "VALIDATING..."
                            } else {
                                "VALIDATE & IMPORT"
                            };
                            if theme::term_button(ui, palette, lbl, ButtonTone::Cta).clicked()
                                && !self.modal_busy
                            {
                                let path_str =
                                    self.imp_soho_path.trim().trim_matches('"').to_string();
                                let rclone_opt = {
                                    let t = self.imp_soho_rclone.trim();
                                    if t.is_empty() {
                                        None
                                    } else {
                                        Some(t.to_string())
                                    }
                                };
                                let mode = self.imp_soho_mode;
                                if path_str.is_empty() {
                                    actions.push(ArchiveAction::Toast(
                                        ToastTone::Warn,
                                        "Soho repository folder path is required.".into(),
                                    ));
                                } else {
                                    self.modal_busy = true;
                                    let tx = self.tx.clone();
                                    let ctx_c = ctx.clone();
                                    rt.spawn(async move {
                                        let p = PathBuf::from(&path_str);
                                        let res = tokio::task::spawn_blocking(move || {
                                            import_existing_soho_repo(&p)
                                        })
                                        .await;
                                        match res {
                                            Ok(Ok(info)) => {
                                                let mut cfg = ArchiveRepoConfig::new_soho(
                                                    info.suggested_name.clone(),
                                                    info.suggested_project_tag.clone(),
                                                    Some(PathBuf::from(&path_str)),
                                                    mode,
                                                    rclone_opt,
                                                );
                                                if cfg.rclone_remote.is_none() {
                                                    cfg.upload_after_archive = false;
                                                }
                                                let _ = tx.send(ArchiveBgEvent::RepoCreated(cfg));
                                            }
                                            Ok(Err(e)) => {
                                                let _ =
                                                    tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                            }
                                            Err(e) => {
                                                let _ =
                                                    tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                            }
                                        }
                                        ctx_c.request_repaint();
                                    });
                                }
                            }
                        });
                    }
                    ImportModalTab::ResticRepo => {
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.imp_restic_is_remote,
                                false,
                                "Local Restic Folder",
                            );
                            ui.radio_value(
                                &mut self.imp_restic_is_remote,
                                true,
                                "Google Drive (rclone remote)",
                            );
                        });
                        ui.add_space(4.0);
                        let target_lbl = if self.imp_restic_is_remote {
                            "RCLONE REMOTE PATH:"
                        } else {
                            "LOCAL RESTIC REPO PATH:"
                        };
                        let hint = if self.imp_restic_is_remote {
                            "gdrive:Minecraft/Backups/world_archive"
                        } else {
                            r"D:\mc_world_archive\my_world\restic_repo"
                        };
                        ui.label(
                            RichText::new(target_lbl)
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        if !self.imp_restic_is_remote {
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [440.0, 24.0],
                                    egui::TextEdit::singleline(&mut self.imp_restic_target)
                                        .hint_text(hint),
                                );
                                if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                    .clicked()
                                {
                                    self.spawn_pick_folder(
                                        rt,
                                        ctx,
                                        FolderPickTarget::ImportResticLocalPath,
                                        &self.imp_restic_target,
                                    );
                                }
                            });
                        } else {
                            ui.add_sized(
                                [520.0, 24.0],
                                egui::TextEdit::singleline(&mut self.imp_restic_target)
                                    .hint_text(hint),
                            );
                        }

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("RESTIC PASSWORD:")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let eye_lbl = if self.show_password { "HIDE" } else { "SHOW" };
                                    if theme::term_button(ui, palette, eye_lbl, ButtonTone::Subtle)
                                        .clicked()
                                    {
                                        self.show_password = !self.show_password;
                                    }
                                },
                            );
                        });
                        ui.add_sized(
                            [520.0, 24.0],
                            egui::TextEdit::singleline(&mut self.imp_restic_password)
                                .password(!self.show_password),
                        );

                        let pair_lbl = if self.imp_restic_is_remote {
                            "OPTIONAL LOCAL MIRROR PATH (blank = remote-only):"
                        } else {
                            "OPTIONAL GOOGLE DRIVE REMOTE (for syncing):"
                        };
                        ui.label(
                            RichText::new(pair_lbl)
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        if self.imp_restic_is_remote {
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [440.0, 24.0],
                                    egui::TextEdit::singleline(&mut self.imp_restic_pair),
                                );
                                if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                    .clicked()
                                {
                                    self.spawn_pick_folder(
                                        rt,
                                        ctx,
                                        FolderPickTarget::ImportResticPairLocalPath,
                                        &self.imp_restic_pair,
                                    );
                                }
                            });
                        } else {
                            ui.add_sized(
                                [520.0, 24.0],
                                egui::TextEdit::singleline(&mut self.imp_restic_pair),
                            );
                        }

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.show_import_modal = false;
                            }
                            let lbl = if self.modal_busy {
                                "VALIDATING..."
                            } else {
                                "VALIDATE & IMPORT"
                            };
                            if theme::term_button(ui, palette, lbl, ButtonTone::Cta).clicked()
                                && !self.modal_busy
                            {
                                let target =
                                    self.imp_restic_target.trim().trim_matches('"').to_string();
                                let pass = self.imp_restic_password.clone();
                                let is_remote = self.imp_restic_is_remote;
                                let pair =
                                    self.imp_restic_pair.trim().trim_matches('"').to_string();
                                if target.is_empty() || pass.is_empty() {
                                    actions.push(ArchiveAction::Toast(
                                        ToastTone::Warn,
                                        "Repo path/remote and password are required.".into(),
                                    ));
                                } else {
                                    self.modal_busy = true;
                                    let tools_dir = paths.tools_dir();
                                    let tx = self.tx.clone();
                                    let ctx_c = ctx.clone();
                                    rt.spawn(async move {
                                        match import_existing_restic_repo(
                                            &tools_dir, &target, is_remote, &pass,
                                        )
                                        .await
                                        {
                                            Ok(info) => {
                                                let _ = tx.send(
                                                    ArchiveBgEvent::ExistingResticImported {
                                                        info,
                                                        is_remote,
                                                        raw_target: target,
                                                        password: pass,
                                                        paired_local_or_remote: pair,
                                                    },
                                                );
                                            }
                                            Err(e) => {
                                                let _ =
                                                    tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                            }
                                        }
                                        ctx_c.request_repaint();
                                    });
                                }
                            }
                        });
                    }
                    ImportModalTab::WorldFolder => {
                        ui.label(
                            RichText::new("BACKEND ENGINE:")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.imp_world_engine,
                                ArchiveEngine::Soho,
                                "Soho (Recommended · fast, unencrypted)",
                            );
                            ui.radio_value(
                                &mut self.imp_world_engine,
                                ArchiveEngine::Restic,
                                "Restic (encrypted)",
                            );
                        });
                        ui.add_space(4.0);

                        ui.label(
                            RichText::new("EXISTING WORLD ARCHIVE FOLDER (read-only source):")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            ui.add_sized(
                                [440.0, 24.0],
                                egui::TextEdit::singleline(&mut self.imp_world_folder)
                                    .hint_text(r"D:\mc_world_archive\my_world\worlds"),
                            );
                            if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.spawn_pick_folder(
                                    rt,
                                    ctx,
                                    FolderPickTarget::ImportWorldFolder,
                                    &self.imp_world_folder,
                                );
                            }
                        });

                        ui.label(
                            RichText::new("PROJECT NAME:")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_sized(
                            [520.0, 24.0],
                            egui::TextEdit::singleline(&mut self.imp_world_repo_name)
                                .hint_text("my_world"),
                        );

                        let repo_path_lbl = if self.imp_world_engine == ArchiveEngine::Soho {
                            "LOCAL SOHO REPO PATH (created or attached):"
                        } else {
                            "LOCAL RESTIC REPO PATH (created or attached):"
                        };
                        ui.label(
                            RichText::new(repo_path_lbl)
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.horizontal(|ui| {
                            let hint = if self.imp_world_engine == ArchiveEngine::Soho {
                                r"D:\mc_world_archive\my_world\soho_repo"
                            } else {
                                r"D:\mc_world_archive\my_world\restic_repo"
                            };
                            ui.add_sized(
                                [440.0, 24.0],
                                egui::TextEdit::singleline(&mut self.imp_world_repo_path)
                                    .hint_text(hint),
                            );
                            if theme::term_button(ui, palette, "BROWSE", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.spawn_pick_folder(
                                    rt,
                                    ctx,
                                    FolderPickTarget::ImportWorldRepoPath,
                                    &self.imp_world_repo_path,
                                );
                            }
                        });

                        let pw_matches = if self.imp_world_engine == ArchiveEngine::Restic {
                            Self::render_password_pair(
                                ui,
                                palette,
                                (
                                    "RESTIC PASSWORD (required by Restic):",
                                    "CONFIRM PASSWORD (type twice):",
                                ),
                                &mut self.imp_world_password,
                                &mut self.imp_world_password_confirm,
                                &mut self.show_password,
                                520.0,
                            )
                        } else {
                            ui.label(
                                RichText::new("SOHO STORAGE MODE:")
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.ink_muted),
                            );
                            ui.horizontal(|ui| {
                                ui.radio_value(
                                    &mut self.imp_world_soho_mode,
                                    SohoBackupMode::Zstd,
                                    "Chunk + Zstd",
                                );
                                ui.radio_value(
                                    &mut self.imp_world_soho_mode,
                                    SohoBackupMode::Chunk,
                                    "Raw Chunks",
                                );
                                ui.radio_value(
                                    &mut self.imp_world_soho_mode,
                                    SohoBackupMode::Whole,
                                    "Whole File",
                                );
                            });
                            true
                        };

                        ui.label(
                            RichText::new("GOOGLE DRIVE RCLONE REMOTE (optional):")
                                .monospace()
                                .size(11.0)
                                .color(palette.ink_muted),
                        );
                        ui.add_sized(
                            [520.0, 24.0],
                            egui::TextEdit::singleline(&mut self.imp_world_rclone).hint_text(
                                "gdrive:Minecraft/Backups/world_archive",
                            ),
                        );

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary)
                                .clicked()
                            {
                                self.show_import_modal = false;
                            }
                            let lbl = if self.modal_busy {
                                "IMPORTING..."
                            } else {
                                "IMPORT & SCAN WORLDS"
                            };
                            if theme::term_button(ui, palette, lbl, ButtonTone::Cta).clicked()
                                && !self.modal_busy
                            {
                                let wf = PathBuf::from(
                                    self.imp_world_folder.trim().trim_matches('"'),
                                );
                                let pass = self.imp_world_password.clone();
                                let is_soho = self.imp_world_engine == ArchiveEngine::Soho;
                                if !wf.is_dir() || (!is_soho && !pw_matches) {
                                    actions.push(ArchiveAction::Toast(
                                        ToastTone::Warn,
                                        if is_soho {
                                            "A valid world folder is required.".into()
                                        } else {
                                            "Valid world folder and matching passwords are required."
                                                .into()
                                        },
                                    ));
                                } else {
                                    let derived_name = if self.imp_world_repo_name.trim().is_empty()
                                    {
                                        wf.parent()
                                            .and_then(|p| p.file_name())
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("world_archive")
                                            .to_string()
                                    } else {
                                        self.imp_world_repo_name.trim().to_string()
                                    };
                                    let repo_path = if self.imp_world_repo_path.trim().is_empty() {
                                        let dir_name = if is_soho {
                                            "soho_repos"
                                        } else {
                                            "restic_repos"
                                        };
                                        paths.root.join(dir_name).join(&derived_name)
                                    } else {
                                        PathBuf::from(
                                            self.imp_world_repo_path.trim().trim_matches('"'),
                                        )
                                    };
                                    let rclone_opt = {
                                        let t = self.imp_world_rclone.trim();
                                        if t.is_empty() {
                                            None
                                        } else {
                                            Some(t.to_string())
                                        }
                                    };
                                    let mut cfg = if is_soho {
                                        ArchiveRepoConfig::new_soho(
                                            derived_name.clone(),
                                            derived_name,
                                            Some(repo_path.clone()),
                                            self.imp_world_soho_mode,
                                            rclone_opt,
                                        )
                                    } else {
                                        ArchiveRepoConfig::new(
                                            derived_name.clone(),
                                            derived_name,
                                            Some(repo_path.clone()),
                                            pass.clone(),
                                            rclone_opt,
                                        )
                                    };
                                    cfg.source_world_folder = Some(wf.clone());
                                    if cfg.rclone_remote.is_none() {
                                        cfg.upload_after_archive = false;
                                    }

                                    self.modal_busy = true;
                                    let tools_dir = paths.tools_dir();
                                    let tx = self.tx.clone();
                                    let ctx_c = ctx.clone();
                                    rt.spawn(async move {
                                        let init_res = if is_soho {
                                            let rp = repo_path.clone();
                                            tokio::task::spawn_blocking(move || {
                                                init_local_soho_repo(&rp)
                                            })
                                            .await
                                            .unwrap_or_else(|e| {
                                                Err(mub_core::MubError::Launch(e.to_string()))
                                            })
                                        } else {
                                            init_local_repo(&tools_dir, &repo_path, &pass).await
                                        };
                                        if let Err(e) = init_res {
                                            let _ = tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                        } else {
                                            let _ = tx.send(ArchiveBgEvent::WorldFolderImported {
                                                cfg,
                                                scan_folder: wf,
                                            });
                                        }
                                        ctx_c.request_repaint();
                                    });
                                }
                            }
                        });
                    }
                }
            });
    }

    pub(super) fn ui_connect_gdrive_modal(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        egui::Window::new("CONNECT GOOGLE DRIVE (1-CLICK OAUTH)")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .default_width(500.0)
            .show(ctx, |ui| {
                ui.set_width(480.0);

                ui.label(
                    RichText::new(
                        "Opens your browser directly to Google Sign-In and saves the rclone remote automatically. Installs rclone first if missing.",
                    )
                    .monospace()
                    .size(11.5)
                    .color(palette.ink_dim),
                );
                ui.add_space(6.0);

                ui.label(
                    RichText::new("REMOTE NAME:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [470.0, 24.0],
                    egui::TextEdit::singleline(&mut self.gdrive_remote_name).hint_text("gdrive"),
                );

                ui.add_space(4.0);
                theme::term_toggle(
                    ui,
                    palette,
                    &mut self.gdrive_show_advanced,
                    "Advanced: Use Own Google Cloud Client ID / Secret (optional)",
                    palette.focus,
                );

                if self.gdrive_show_advanced {
                    ui.label(
                        RichText::new("CLIENT ID:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add_sized(
                        [470.0, 24.0],
                        egui::TextEdit::singleline(&mut self.gdrive_client_id),
                    );
                    ui.label(
                        RichText::new("CLIENT SECRET:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add_sized(
                        [470.0, 24.0],
                        egui::TextEdit::singleline(&mut self.gdrive_client_secret).password(true),
                    );
                }

                if !self.tool_health.rclone_remotes.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "Existing remotes: {}",
                            self.tool_health.rclone_remotes.join(", ")
                        ))
                        .monospace()
                        .size(11.0)
                        .color(palette.mr),
                    );
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Secondary).clicked() {
                        self.show_gdrive_modal = false;
                    }
                    let btn_lbl = if self.gdrive_busy {
                        "WAITING FOR BROWSER SIGN-IN..."
                    } else {
                        "SIGN IN IN BROWSER"
                    };
                    if theme::term_button(ui, palette, btn_lbl, ButtonTone::Cta).clicked()
                        && !self.gdrive_busy
                    {
                        let rname = self.gdrive_remote_name.trim().to_string();
                        if rname.is_empty() {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                "Remote name cannot be empty.".into(),
                            ));
                        } else {
                            self.gdrive_busy = true;
                            self.push_log(format!(
                                "Starting Google Drive browser OAuth for remote '{rname}'..."
                            ));
                            let tools_dir = paths.tools_dir();
                            let cid = self.gdrive_client_id.clone();
                            let csec = self.gdrive_client_secret.clone();
                            let tx = self.tx.clone();
                            let ctx_c = ctx.clone();
                            rt.spawn(async move {
                                match connect_google_drive(
                                    &tools_dir,
                                    &rname,
                                    Some(&cid),
                                    Some(&csec),
                                )
                                .await
                                {
                                    Ok(remote) => {
                                        let _ = tx.send(ArchiveBgEvent::GDriveConnected(remote));
                                    }
                                    Err(e) => {
                                        let _ = tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                    }
                                }
                                ctx_c.request_repaint();
                            });
                        }
                    }
                });
            });
    }
}
