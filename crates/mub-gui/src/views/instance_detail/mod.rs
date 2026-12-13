pub mod content;
pub mod settings;
pub mod worlds_logs;

pub use worlds_logs::{log_line_color, matches_log_filter, render_blinking_cursor};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, RichText};
use mub_core::{
    AppPaths, CatalogClient, ContentKind, ContentUpdateInfo, DownloadProgress, InstanceManager,
    InstanceState, LauncherSettings, ModLoader, Profile, ProfileKind, ProfileStore, WorldInfo,
    export_mrpack, list_installed_content, list_saved_worlds, open_in_file_manager,
    sync_content_to_profiles,
};
use tokio::sync::mpsc;

use crate::app::{AppCtx, ToastTone};
use crate::widgets::format::{format_dl_progress, format_playtime};
use crate::widgets::theme::{self, ButtonTone};
use crate::widgets::version_picker::LoaderChoice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceSubTab {
    Content,
    WorldsFiles,
    Logs,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentFilterKind {
    All,
    Mod,
    ResourcePack,
    Shader,
    DataPack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevelFilter {
    All,
    Info,
    Warn,
    Err,
}

pub enum InstanceAction {
    Back,
    AddContent(String),
    Launch(Profile),
    Stop(String),
    ProfileUpdated(Profile),
    ProfileCreated(Profile),
    ProfileDeleted { id: String, delete_files: bool },
    UpdateCountChanged { profile_id: String, count: usize },
    CopyDiagnostics(String),
    Toast(ToastTone, String),
    TaskProgress(Option<(f32, String)>),
}

enum InstBgEvent {
    UpdatesChecked {
        profile_id: String,
        updates: HashMap<(ContentKind, String), ContentUpdateInfo>,
    },
    SingleUpdated {
        profile_id: String,
        kind: ContentKind,
        old_filename: String,
        new_filename: String,
    },
    UpdateProgress {
        kind: ContentKind,
        filename: String,
        progress: DownloadProgress,
        batch_index: Option<(usize, usize)>,
    },
    AllUpdated {
        profile_id: String,
        count: usize,
    },
    Error(String),
}

struct SettingsDraft {
    profile_id: String,
    name: String,
    kind: ProfileKind,
    group: String,
    mc_version: String,
    show_snapshots: bool,
    mc_search: String,
    loader_choice: LoaderChoice,
    loader_version: String,
    account_id: Option<String>,
    memory_min_mb: u32,
    memory_max_mb: u32,
    java_override: String,
    jvm_args_text: String,
    use_resolution: bool,
    res_width: u32,
    res_height: u32,
    hide_window: bool,
    auto_restart: bool,
    quick_connect: String,
}

impl SettingsDraft {
    fn from_profile(p: &Profile) -> Self {
        let (loader_choice, loader_version) = match &p.mod_loader {
            ModLoader::Vanilla => (LoaderChoice::Vanilla, String::new()),
            ModLoader::Fabric { loader_version } => (LoaderChoice::Fabric, loader_version.clone()),
            ModLoader::Quilt { loader_version } => (LoaderChoice::Quilt, loader_version.clone()),
            ModLoader::NeoForge { loader_version } => {
                (LoaderChoice::NeoForge, loader_version.clone())
            }
            ModLoader::Forge { loader_version } => (LoaderChoice::Forge, loader_version.clone()),
        };
        let (use_resolution, res_width, res_height) = match p.resolution {
            Some((w, h)) => (true, w, h),
            None => (false, 1280, 720),
        };
        Self {
            profile_id: p.id.clone(),
            name: p.name.clone(),
            kind: p.kind,
            group: p.group.clone().unwrap_or_default(),
            mc_version: p.mc_version.clone(),
            show_snapshots: false,
            mc_search: String::new(),
            loader_choice,
            loader_version,
            account_id: p.account_id.clone(),
            memory_min_mb: p.memory_min_mb,
            memory_max_mb: p.memory_max_mb,
            java_override: p.java_path.clone().unwrap_or_default(),
            jvm_args_text: p.jvm_args.join(" "),
            use_resolution,
            res_width,
            res_height,
            hide_window: p.hides_window(),
            auto_restart: p.auto_restart,
            quick_connect: p.quick_connect.clone().unwrap_or_default(),
        }
    }
}

pub struct InstanceDetailState {
    pub profile_id: String,
    pub sub_tab: InstanceSubTab,
    content_filter: ContentFilterKind,
    log_filter: LogLevelFilter,
    log_search: String,

    // Export .mrpack drawer
    show_export: bool,
    export_dest: String,
    export_version: String,
    export_summary: String,

    // Content update tracking for current profile
    checking_updates: bool,
    updating_items: HashSet<(ContentKind, String)>,
    update_progress: HashMap<(ContentKind, String), DownloadProgress>,
    updates: HashMap<(ContentKind, String), ContentUpdateInfo>,

    // Cached content / worlds (avoids scanning disk on every frame)
    cached_content_profile: Option<String>,
    cached_content: Vec<mub_core::InstalledContentItem>,
    pub content_dirty: bool,
    cached_worlds_profile: Option<String>,
    cached_worlds: Vec<WorldInfo>,
    pub(super) worlds_dirty: bool,

    // Clone toggle (default ON: copy mods/config/resourcepacks/shaderpacks)
    clone_with_content: bool,

    // Settings editor draft & 2-step delete
    draft: Option<SettingsDraft>,
    confirm_delete: bool,
    delete_disk_files: bool,

    tx: mpsc::UnboundedSender<InstBgEvent>,
    rx: mpsc::UnboundedReceiver<InstBgEvent>,
}

impl InstanceDetailState {
    pub fn new(profile_id: impl Into<String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            profile_id: profile_id.into(),
            sub_tab: InstanceSubTab::Content,
            content_filter: ContentFilterKind::All,
            log_filter: LogLevelFilter::All,
            log_search: String::new(),
            show_export: false,
            export_dest: String::new(),
            export_version: "1.0.0".to_string(),
            export_summary: String::new(),
            checking_updates: false,
            updating_items: HashSet::new(),
            update_progress: HashMap::new(),
            updates: HashMap::new(),
            cached_content_profile: None,
            cached_content: Vec::new(),
            content_dirty: true,
            cached_worlds_profile: None,
            cached_worlds: Vec::new(),
            worlds_dirty: true,
            clone_with_content: true,
            draft: None,
            confirm_delete: false,
            delete_disk_files: false,
            tx,
            rx,
        }
    }

    pub fn open_profile(&mut self, profile: &Profile, paths: &AppPaths) {
        self.profile_id = profile.id.clone();
        self.confirm_delete = false;
        self.delete_disk_files = false;
        self.show_export = false;
        self.export_dest = paths
            .root()
            .join(format!("{}.mrpack", sanitize_filename(&profile.name)))
            .display()
            .to_string();
        self.export_version = "1.0.0".to_string();
        self.export_summary.clear();
        self.updates.clear();
        self.updating_items.clear();
        self.update_progress.clear();
        self.checking_updates = false;
        self.content_dirty = true;
        self.worlds_dirty = true;
        self.draft = Some(SettingsDraft::from_profile(profile));
    }

    fn ensure_content_loaded(&mut self, paths: &AppPaths, profile_id: &str) {
        if !self.content_dirty && self.cached_content_profile.as_deref() == Some(profile_id) {
            return;
        }
        let mut all = Vec::new();
        for kind in [
            ContentKind::Mod,
            ContentKind::ResourcePack,
            ContentKind::Shader,
            ContentKind::DataPack,
        ] {
            if let Ok(items) = list_installed_content(paths, profile_id, kind) {
                all.extend(items);
            }
        }
        self.cached_content = all;
        self.cached_content_profile = Some(profile_id.to_string());
        self.content_dirty = false;
    }

    pub(super) fn ensure_worlds_loaded(
        &mut self,
        paths: &AppPaths,
        profile_id: &str,
    ) -> &[WorldInfo] {
        if self.worlds_dirty || self.cached_worlds_profile.as_deref() != Some(profile_id) {
            self.cached_worlds = list_saved_worlds(paths, profile_id).unwrap_or_default();
            self.cached_worlds_profile = Some(profile_id.to_string());
            self.worlds_dirty = false;
        }
        &self.cached_worlds
    }

    fn drain_events(&mut self, actions: &mut Vec<InstanceAction>) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                InstBgEvent::UpdatesChecked {
                    profile_id,
                    updates,
                } => {
                    self.checking_updates = false;
                    actions.push(InstanceAction::TaskProgress(None));
                    if profile_id == self.profile_id {
                        let count = updates.len();
                        self.updates = updates;
                        actions.push(InstanceAction::UpdateCountChanged { profile_id, count });
                        let tone = if count > 0 {
                            ToastTone::Warn
                        } else {
                            ToastTone::Mr
                        };
                        actions.push(InstanceAction::Toast(
                            tone,
                            if count > 0 {
                                format!("Found {count} content update(s) via MR/CF/GH.")
                            } else {
                                "All installed content is up to date.".to_string()
                            },
                        ));
                    }
                }
                InstBgEvent::UpdateProgress {
                    kind,
                    filename,
                    progress,
                    batch_index,
                } => {
                    let frac = match batch_index {
                        Some((idx, total)) if total > 0 => {
                            let item_f = progress.fraction().unwrap_or(0.5);
                            ((idx as f32 + item_f) / total as f32).clamp(0.0, 1.0)
                        }
                        _ => progress.fraction().unwrap_or(0.35),
                    };
                    let prefix = match batch_index {
                        Some((idx, total)) => format!("[{}/{}] ", idx + 1, total),
                        None => String::new(),
                    };
                    let msg = format!("{prefix}{}", format_dl_progress(&progress));
                    self.update_progress.insert((kind, filename), progress);
                    actions.push(InstanceAction::TaskProgress(Some((frac, msg))));
                }
                InstBgEvent::SingleUpdated {
                    profile_id,
                    kind,
                    old_filename,
                    new_filename,
                } => {
                    self.updating_items.remove(&(kind, old_filename.clone()));
                    self.update_progress.remove(&(kind, old_filename.clone()));
                    if self.updating_items.is_empty() {
                        actions.push(InstanceAction::TaskProgress(None));
                    }
                    if profile_id == self.profile_id {
                        self.updates.remove(&(kind, old_filename));
                        self.content_dirty = true;
                        actions.push(InstanceAction::UpdateCountChanged {
                            profile_id,
                            count: self.updates.len(),
                        });
                    }
                    actions.push(InstanceAction::Toast(
                        ToastTone::Mr,
                        format!("Updated to {new_filename}"),
                    ));
                }
                InstBgEvent::AllUpdated { profile_id, count } => {
                    self.updating_items.clear();
                    self.update_progress.clear();
                    actions.push(InstanceAction::TaskProgress(None));
                    if profile_id == self.profile_id {
                        self.updates.clear();
                        self.content_dirty = true;
                        actions.push(InstanceAction::UpdateCountChanged {
                            profile_id,
                            count: 0,
                        });
                    }
                    actions.push(InstanceAction::Toast(
                        ToastTone::Mr,
                        format!("Updated {count} content item(s)."),
                    ));
                }
                InstBgEvent::Error(e) => {
                    self.checking_updates = false;
                    self.updating_items.clear();
                    self.update_progress.clear();
                    actions.push(InstanceAction::TaskProgress(None));
                    actions.push(InstanceAction::Toast(ToastTone::Danger, e));
                }
            }
        }
    }

    fn spawn_check_updates(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        settings: &LauncherSettings,
        profile: &Profile,
        actions: &mut Vec<InstanceAction>,
    ) {
        if self.checking_updates {
            return;
        }
        self.checking_updates = true;
        actions.push(InstanceAction::TaskProgress(Some((
            0.25,
            format!("Hashing & checking updates for {}...", profile.name),
        ))));
        let catalog = CatalogClient::with_github(
            settings.effective_curseforge_api_key(),
            settings.effective_github_update_token(),
            settings.github_mod_repos.clone(),
        );
        let paths = paths.clone();
        let pid = profile.id.clone();
        let mc = profile.mc_version.clone();
        let loader = profile.mod_loader.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            let kinds = [
                ContentKind::Mod,
                ContentKind::ResourcePack,
                ContentKind::Shader,
                ContentKind::DataPack,
            ];
            let mut found = HashMap::new();
            for k in kinds {
                match catalog
                    .identify_and_check_updates(&paths, &pid, k, &mc, &loader)
                    .await
                {
                    Ok(list) => {
                        for u in list {
                            found.insert((u.kind, u.filename.clone()), u);
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(InstBgEvent::Error(format!(
                            "Update check failed ({}): {e}",
                            k.label()
                        )));
                        ctx.request_repaint();
                        return;
                    }
                }
            }
            let _ = tx.send(InstBgEvent::UpdatesChecked {
                profile_id: pid,
                updates: found,
            });
            ctx.request_repaint();
        });
    }

    pub(super) fn spawn_update_single(
        &mut self,
        ctx: &egui::Context,
        app: &AppCtx<'_>,
        profile: &Profile,
        update: ContentUpdateInfo,
        actions: &mut Vec<InstanceAction>,
    ) {
        let rt = app.rt;
        let paths = app.paths;
        let settings = app.settings;
        let key = (update.kind, update.filename.clone());
        if self.updating_items.contains(&key) {
            return;
        }
        self.updating_items.insert(key.clone());
        self.update_progress.insert(
            key,
            DownloadProgress {
                filename: update.filename.clone(),
                downloaded_bytes: 0,
                total_bytes: None,
                stage: format!("Starting update for {}...", update.filename),
            },
        );
        actions.push(InstanceAction::TaskProgress(Some((
            0.05,
            format!("Updating {}...", update.filename),
        ))));
        let catalog = CatalogClient::with_github(
            settings.effective_curseforge_api_key(),
            settings.effective_github_update_token(),
            settings.github_mod_repos.clone(),
        );
        let paths = paths.clone();
        let pid = profile.id.clone();
        let mc = profile.mc_version.clone();
        let loader = profile.mod_loader.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            let kind = update.kind;
            let old_filename = update.filename.clone();
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let fname_prog = old_filename.clone();
            let mut last_emit = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(200))
                .unwrap_or_else(std::time::Instant::now);
            match catalog
                .update_content_item_progress(
                    &paths,
                    &pid,
                    &update,
                    Some(&mc),
                    Some(&loader),
                    |prog| {
                        let done = prog
                            .total_bytes
                            .is_some_and(|t| t > 0 && prog.downloaded_bytes >= t);
                        let is_stage_change = !prog.stage.starts_with("Downloading ");
                        if done
                            || is_stage_change
                            || last_emit.elapsed() >= std::time::Duration::from_millis(60)
                        {
                            last_emit = std::time::Instant::now();
                            let _ = tx_prog.send(InstBgEvent::UpdateProgress {
                                kind,
                                filename: fname_prog.clone(),
                                progress: prog,
                                batch_index: None,
                            });
                            ctx_prog.request_repaint();
                        }
                    },
                )
                .await
            {
                Ok(new_filename) => {
                    let _ = tx.send(InstBgEvent::SingleUpdated {
                        profile_id: pid,
                        kind,
                        old_filename,
                        new_filename,
                    });
                }
                Err(e) => {
                    let _ = tx.send(InstBgEvent::Error(format!("Update failed: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn spawn_update_all(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        settings: &LauncherSettings,
        profile: &Profile,
        actions: &mut Vec<InstanceAction>,
    ) {
        if self.updates.is_empty() {
            return;
        }
        let list: Vec<ContentUpdateInfo> = self.updates.values().cloned().collect();
        for u in &list {
            self.updating_items.insert((u.kind, u.filename.clone()));
        }
        actions.push(InstanceAction::TaskProgress(Some((
            0.35,
            format!("Updating {} item(s)...", list.len()),
        ))));

        let catalog = CatalogClient::with_github(
            settings.effective_curseforge_api_key(),
            settings.effective_github_update_token(),
            settings.github_mod_repos.clone(),
        );
        let paths = paths.clone();
        let pid = profile.id.clone();
        let mc = profile.mc_version.clone();
        let loader = profile.mod_loader.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            let tx_prog = tx.clone();
            let ctx_prog = ctx.clone();
            let mut last_emit = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(200))
                .unwrap_or_else(std::time::Instant::now);
            match catalog
                .update_all_content_progress(
                    &paths,
                    &pid,
                    &list,
                    Some(&mc),
                    Some(&loader),
                    |idx, total, prog| {
                        let done = prog
                            .total_bytes
                            .is_some_and(|t| t > 0 && prog.downloaded_bytes >= t);
                        let is_stage_change = !prog.stage.starts_with("Downloading ");
                        if done
                            || is_stage_change
                            || last_emit.elapsed() >= std::time::Duration::from_millis(60)
                        {
                            last_emit = std::time::Instant::now();
                            if let Some(u) = list.get(idx) {
                                let _ = tx_prog.send(InstBgEvent::UpdateProgress {
                                    kind: u.kind,
                                    filename: u.filename.clone(),
                                    progress: prog,
                                    batch_index: Some((idx, total)),
                                });
                                ctx_prog.request_repaint();
                            }
                        }
                    },
                )
                .await
            {
                Ok(updated) => {
                    let _ = tx.send(InstBgEvent::AllUpdated {
                        profile_id: pid,
                        count: updated.len(),
                    });
                }
                Err(e) => {
                    let _ = tx.send(InstBgEvent::Error(format!("Batch update failed: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        app: &mut AppCtx<'_>,
        manager: &InstanceManager,
    ) -> Vec<InstanceAction> {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;
        let settings = app.settings;
        let profiles = app.profiles;
        let accounts = app.accounts;
        let statuses = app.statuses;
        let mut actions = Vec::new();
        self.drain_events(&mut actions);

        let Some(profile) = profiles.get(&self.profile_id).cloned() else {
            theme::term_surface(ui, palette, |ui| {
                ui.label(
                    RichText::new("Instance not found.")
                        .monospace()
                        .color(palette.ink_muted),
                );
                if theme::term_button(ui, palette, "<- BACK TO INSTANCES", ButtonTone::Secondary)
                    .clicked()
                {
                    actions.push(InstanceAction::Back);
                }
            });
            return actions;
        };

        if self
            .draft
            .as_ref()
            .is_none_or(|d| d.profile_id != profile.id)
        {
            self.draft = Some(SettingsDraft::from_profile(&profile));
            self.export_dest = paths
                .root()
                .join(format!("{}.mrpack", sanitize_filename(&profile.name)))
                .display()
                .to_string();
        }

        let status = statuses.get(&profile.id);
        let is_active = matches!(
            status.map(|s| &s.state),
            Some(
                InstanceState::Running
                    | InstanceState::Preparing
                    | InstanceState::Restarting { .. }
            )
        );

        // Top Bar
        ui.horizontal(|ui| {
            if theme::term_button(ui, palette, "<- BACK TO INSTANCES", ButtonTone::Secondary)
                .clicked()
            {
                actions.push(InstanceAction::Back);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "CLONE", ButtonTone::Secondary).clicked() {
                    let clone_name = unique_clone_name(&profile.name, profiles);
                    match Profile::clone_with_content(
                        paths,
                        &profile,
                        &clone_name,
                        self.clone_with_content,
                    ) {
                        Ok(cloned) => {
                            let note = if self.clone_with_content {
                                " (with mods & configs)"
                            } else {
                                " (settings only)"
                            };
                            actions.push(InstanceAction::ProfileCreated(cloned));
                            actions.push(InstanceAction::Toast(
                                ToastTone::Focus,
                                format!("Cloned '{}' -> '{clone_name}'{note}", profile.name),
                            ));
                        }
                        Err(e) => {
                            actions.push(InstanceAction::Toast(
                                ToastTone::Danger,
                                format!("Clone failed: {e}"),
                            ));
                        }
                    }
                }
                theme::term_toggle(
                    ui,
                    palette,
                    &mut self.clone_with_content,
                    "WITH CONTENT",
                    palette.meta,
                )
                .on_hover_text("Copy mods, configs, resource packs, and shaders when cloning");
                if theme::term_button(ui, palette, "[↑] EXPORT .MRPACK", ButtonTone::Secondary)
                    .clicked()
                {
                    self.show_export = !self.show_export;
                }
                if theme::term_button(ui, palette, "[DIR] OPEN FOLDER", ButtonTone::Secondary)
                    .clicked()
                {
                    let dir = paths.instance_dir(&profile.id);
                    if let Err(e) = open_in_file_manager(&dir) {
                        actions.push(InstanceAction::Toast(
                            ToastTone::Danger,
                            format!("Failed to open folder: {e}"),
                        ));
                    } else {
                        actions.push(InstanceAction::Toast(
                            ToastTone::Meta,
                            format!("Opened {}", dir.display()),
                        ));
                    }
                }
            });
        });

        // Inline Export .mrpack drawer
        if self.show_export {
            ui.add_space(6.0);
            theme::term_raised(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                theme::section_header(ui, palette, "EXPORT .MRPACK ARCHIVE", palette.mr);
                ui.add_space(6.0);
                egui::Grid::new("export_mrpack_grid")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("DESTINATION")
                                .monospace()
                                .size(11.5)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.export_dest)
                                .font(egui::FontId::monospace(12.0))
                                .desired_width(420.0),
                        );
                        ui.end_row();

                        ui.label(
                            RichText::new("PACK VERSION")
                                .monospace()
                                .size(11.5)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.export_version)
                                .font(egui::FontId::monospace(12.0))
                                .desired_width(140.0),
                        );
                        ui.end_row();

                        ui.label(
                            RichText::new("SUMMARY")
                                .monospace()
                                .size(11.5)
                                .color(palette.ink_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.export_summary)
                                .hint_text("optional pack summary")
                                .font(egui::FontId::monospace(12.0))
                                .desired_width(420.0),
                        );
                        ui.end_row();
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if theme::term_button(ui, palette, "EXPORT NOW", ButtonTone::Modrinth).clicked()
                    {
                        let dest = PathBuf::from(self.export_dest.trim());
                        let ver = if self.export_version.trim().is_empty() {
                            "1.0.0"
                        } else {
                            self.export_version.trim()
                        };
                        let sum = if self.export_summary.trim().is_empty() {
                            None
                        } else {
                            Some(self.export_summary.trim())
                        };
                        match export_mrpack(paths, &profile, &dest, ver, sum) {
                            Ok(()) => {
                                self.show_export = false;
                                actions.push(InstanceAction::Toast(
                                    ToastTone::Mr,
                                    format!("Exported .mrpack -> {}", dest.display()),
                                ));
                            }
                            Err(e) => {
                                actions.push(InstanceAction::Toast(
                                    ToastTone::Danger,
                                    format!("Export failed: {e}"),
                                ));
                            }
                        }
                    }
                    if theme::term_button(ui, palette, "CANCEL", ButtonTone::Subtle).clicked() {
                        self.show_export = false;
                    }
                });
            });
        }

        ui.add_space(8.0);

        // Hero Summary Card
        let (kind_fg, kind_bg, kind_label) = match profile.kind {
            ProfileKind::Player => (palette.player, palette.player_bg, "PLAYER"),
            ProfileKind::Bot => (palette.bot, palette.bot_bg, "BOT"),
        };
        let acc_name = profile
            .account_id
            .as_deref()
            .and_then(|id| accounts.get(id))
            .map(|a| a.username.as_str())
            .unwrap_or("UNASSIGNED");
        let java_label = profile
            .java_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Auto");

        theme::term_raised(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            let hero_mid_w = (ui.available_width() - 48.0 - 250.0 - 24.0).max(180.0);
            ui.horizontal(|ui| {
                theme::paint_avatar_tile(ui, &profile.name, kind_fg, kind_bg, 48.0);
                ui.add_space(8.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(hero_mid_w, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(hero_mid_w);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(&profile.name)
                                    .monospace()
                                    .size(16.0)
                                    .strong()
                                    .color(palette.ink),
                            );
                            theme::term_badge(ui, kind_label, kind_fg, kind_bg);
                            if let Some(grp) = &profile.group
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
                            theme::term_badge(
                                ui,
                                &format!("MC {} · {}", profile.mc_version, profile.mod_loader),
                                palette.meta,
                                palette.meta_bg,
                            );
                            match status.map(|s| &s.state) {
                                Some(InstanceState::Running) => {
                                    let pid = status.and_then(|s| s.pid).unwrap_or(0);
                                    theme::term_badge(
                                        ui,
                                        &format!("● RUNNING PID:{pid}"),
                                        palette.mr,
                                        palette.mr_bg,
                                    );
                                }
                                Some(InstanceState::Preparing) => {
                                    theme::term_badge(
                                        ui,
                                        "◐ PREPARING",
                                        palette.warn,
                                        palette.warn_bg,
                                    );
                                }
                                Some(InstanceState::Restarting { attempt, .. }) => {
                                    theme::term_badge(
                                        ui,
                                        &format!("↻ RESTARTING (#{attempt})"),
                                        palette.warn,
                                        palette.warn_bg,
                                    );
                                }
                                Some(InstanceState::Failed { .. }) => {
                                    theme::term_badge(
                                        ui,
                                        "× FAILED",
                                        palette.danger,
                                        palette.danger_bg,
                                    );
                                }
                                _ => {}
                            }
                        });
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "ACCOUNT: {}  │  HEAP: {}..{} MB  │  PLAYTIME: {}  │  JAVA: {}",
                                    acc_name,
                                    profile.memory_min_mb,
                                    profile.memory_max_mb,
                                    format_playtime(profile.playtime_secs),
                                    java_label
                                ))
                                .monospace()
                                .size(11.5)
                                .color(palette.ink_muted),
                            )
                            .truncate(),
                        );
                    },
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if is_active {
                        if theme::term_button(ui, palette, "[■] STOP", ButtonTone::Danger).clicked()
                        {
                            actions.push(InstanceAction::Stop(profile.id.clone()));
                        }
                    } else if theme::term_button(ui, palette, "[▶] LAUNCH", ButtonTone::Cta)
                        .clicked()
                    {
                        actions.push(InstanceAction::Launch(profile.clone()));
                    }
                    if theme::term_button(ui, palette, "[+] ADD CONTENT", ButtonTone::Focus)
                        .clicked()
                    {
                        actions.push(InstanceAction::AddContent(profile.id.clone()));
                    }
                });
            });
        });

        ui.add_space(10.0);

        // Gather installed content (cached per profile, invalidated on mutations or Refresh)
        self.ensure_content_loaded(paths, &profile.id);
        let content_count = self.cached_content.len();

        // Sub-tabs row + right-side Content actions
        ui.horizontal(|ui| {
            let content_lbl = format!("CONTENT ({content_count})");
            if theme::term_tab(
                ui,
                palette,
                &content_lbl,
                self.sub_tab == InstanceSubTab::Content,
            )
            .clicked()
            {
                self.sub_tab = InstanceSubTab::Content;
            }
            if theme::term_tab(
                ui,
                palette,
                "WORLDS & FILES",
                self.sub_tab == InstanceSubTab::WorldsFiles,
            )
            .clicked()
            {
                self.sub_tab = InstanceSubTab::WorldsFiles;
            }
            if theme::term_tab(ui, palette, "LOGS", self.sub_tab == InstanceSubTab::Logs).clicked()
            {
                self.sub_tab = InstanceSubTab::Logs;
            }
            if theme::term_tab(
                ui,
                palette,
                "SETTINGS",
                self.sub_tab == InstanceSubTab::Settings,
            )
            .clicked()
            {
                self.sub_tab = InstanceSubTab::Settings;
            }

            if self.sub_tab == InstanceSubTab::Content {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "[⇄] SYNC TO BOTS", ButtonTone::Bot)
                        .clicked()
                    {
                        let bot_ids: Vec<String> = profiles
                            .profiles
                            .iter()
                            .filter(|p| p.kind == ProfileKind::Bot && p.id != profile.id)
                            .map(|p| p.id.clone())
                            .collect();
                        if bot_ids.is_empty() {
                            actions.push(InstanceAction::Toast(
                                ToastTone::Warn,
                                "No other Bot profiles to sync to.".to_string(),
                            ));
                        } else {
                            let mut total_copied = 0usize;
                            for k in [
                                ContentKind::Mod,
                                ContentKind::ResourcePack,
                                ContentKind::Shader,
                                ContentKind::DataPack,
                            ] {
                                if let Ok(n) =
                                    sync_content_to_profiles(paths, &profile.id, &bot_ids, k)
                                {
                                    total_copied += n;
                                }
                            }
                            actions.push(InstanceAction::Toast(
                                ToastTone::Bot,
                                format!(
                                    "Synced {total_copied} file(s) to {} bot profile(s).",
                                    bot_ids.len()
                                ),
                            ));
                        }
                    }

                    let pending = self.updates.len();
                    if pending > 0
                        && theme::term_button(
                            ui,
                            palette,
                            &format!("[↑] UPDATE ALL ({pending})"),
                            ButtonTone::Warn,
                        )
                        .clicked()
                    {
                        self.spawn_update_all(rt, ctx, paths, settings, &profile, &mut actions);
                    }

                    let chk_lbl = if self.checking_updates {
                        "[↻] CHECKING..."
                    } else {
                        "[↻] CHECK UPDATES"
                    };
                    if ui
                        .add_enabled_ui(!self.checking_updates, |ui| {
                            theme::term_button(ui, palette, chk_lbl, ButtonTone::Secondary)
                        })
                        .inner
                        .clicked()
                    {
                        self.spawn_check_updates(rt, ctx, paths, settings, &profile, &mut actions);
                    }
                    if theme::term_button(ui, palette, "↻", ButtonTone::Subtle)
                        .on_hover_text("Rescan content & worlds from disk")
                        .clicked()
                    {
                        self.content_dirty = true;
                        self.worlds_dirty = true;
                    }
                });
            }
        });
        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        match self.sub_tab {
            InstanceSubTab::Content => {
                self.ui_content_tab(ui, app, &profile, &mut actions);
            }
            InstanceSubTab::WorldsFiles => {
                self.ui_worlds_tab(ui, app, &profile, &mut actions);
            }
            InstanceSubTab::Logs => {
                self.ui_logs_tab(ui, app, &profile, status, manager, &mut actions);
            }
            InstanceSubTab::Settings => {
                self.ui_settings_tab(ui, app, &profile, is_active, &mut actions);
            }
        }

        actions
    }
}

fn sanitize_filename(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if s.is_empty() {
        "modpack".to_string()
    } else {
        s
    }
}

fn unique_clone_name(base: &str, profiles: &ProfileStore) -> String {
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
