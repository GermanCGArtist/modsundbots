use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, Color32, Margin, RichText};
use mub_core::{
    AppPaths, ArchiveEngine, ArchiveItemMode, ArchiveProgressEvent, ArchiveQueueItem,
    ArchiveRepoConfig, ArchiveRepoStore, ArchiveSnapshot, ImportedResticInfo, ProfileStore,
    RebuildScope, RebuildTarget, RepoSource, SohoBackupMode, SohoIndexReport, SohoVerifyReport,
    ToolHealth, check_repo, check_tool_health, connect_google_drive,
    import_existing_restic_repo, import_existing_soho_repo, index_soho_repo, init_local_repo,
    init_local_soho_repo, install_rclone_tool, install_restic_tool, list_snapshots,
    measure_local_repo_bytes, open_in_file_manager, rebuild_snapshots, repair_soho_repo,
    run_archive_queue, scan_dropped_paths, sync_repo_to_gdrive,
};
use tokio::sync::mpsc;

use crate::ToastTone;
use crate::theme::{self, ButtonTone, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveSubTab {
    ImportDedup,
    SnapshotsRebuild,
    Console,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportModalTab {
    FromSohoRepo,
    FromResticRepo,
    FromWorldFolder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebuildModeChoice {
    Folder,
    Zip,
    InstanceSaves,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderPickTarget {
    ManualScanFolder,
    NewRepoLocalPath,
    NewRepoSourceFolder,
    NewRepoStagingDir,
    ImportResticLocalPath,
    ImportResticPairLocalPath,
    ImportSohoLocalPath,
    ImportWorldFolder,
    ImportWorldRepoPath,
    RebuildDestFolder,
    RebuildZipFolder,
}

pub enum ArchiveAction {
    Toast(ToastTone, String),
    TaskProgress(Option<(f32, String)>),
}

enum ArchiveBgEvent {
    ToolHealthLoaded(ToolHealth),
    ToolInstalled {
        tool: &'static str,
        path: PathBuf,
    },
    GDriveConnected(String),
    SnapshotsLoaded {
        repo_id: String,
        source: RepoSource,
        snapshots: Vec<ArchiveSnapshot>,
        local_bytes: Option<(u64, usize)>,
    },
    SnapshotsError {
        repo_id: String,
        error: String,
    },
    RepoCreated(ArchiveRepoConfig),
    ExistingResticImported {
        info: ImportedResticInfo,
        is_remote: bool,
        raw_target: String,
        password: String,
        paired_local_or_remote: String,
    },
    WorldFolderImported {
        cfg: ArchiveRepoConfig,
        scan_folder: PathBuf,
    },
    ScanFinished {
        items: Vec<ArchiveQueueItem>,
        source_summary: String,
    },
    CheckFinished(Result<String, String>),
    SohoIndexFinished(Result<SohoIndexReport, String>),
    SohoRepairFinished(Result<SohoVerifyReport, String>),
    FolderPicked {
        target: FolderPickTarget,
        path: PathBuf,
    },
    Progress(ArchiveProgressEvent),
    OpError(String),
}

pub struct ArchiveViewState {
    pub store: ArchiveRepoStore,
    pub selected_repo_id: Option<String>,
    pub sub_tab: ArchiveSubTab,

    pub tool_health: ToolHealth,
    tool_health_requested: bool,
    installing_tool: Option<&'static str>,

    // Snapshots cache for active repo
    pub snapshot_source: RepoSource,
    pub snapshots: Vec<ArchiveSnapshot>,
    pub loading_snapshots: bool,
    pub local_repo_stats: Option<(u64, usize)>,
    loaded_repo_key: Option<(String, RepoSource)>,

    // Import & Dedup queue
    pub manual_scan_path: String,
    pub scanning: bool,
    pub queue: Vec<ArchiveQueueItem>,
    pub queue_filter: String,
    pub queue_status_msg: String,

    // Active background job + live streaming progress
    pub job_running: bool,
    pub job_paused: bool,
    pub job_label: String,
    pub job_progress: f32,
    pub job_done_items: usize,
    pub job_total_items: usize,
    pub restic_active: Option<(String, f32, String)>,
    pub unzip_active: BTreeMap<String, (f32, String)>,
    pub upload_pending_after_job: bool,
    pub console_drawer_open: bool,
    pub job_logs: VecDeque<String>,
    pause_flag: Option<Arc<AtomicBool>>,
    cancel_flag: Option<Arc<AtomicBool>>,

    // Snapshots & Rebuild state
    pub snap_search: String,
    pub selected_snapshot_ids: HashSet<String>,
    pub range_input: String,
    rebuild_scope: RebuildScope,
    rebuild_mode: RebuildModeChoice,
    pub rebuild_dest_folder: String,
    pub rebuild_zip_folder: String,
    pub rebuild_profile_id: Option<String>,
    pub rebuild_world_prefix: String,
    pub last_rebuild_outputs: Vec<PathBuf>,

    // Modals: New/Edit Repo, Import Existing, Connect GDrive
    show_new_repo_modal: bool,
    editing_repo_id: Option<String>,
    form_engine: ArchiveEngine,
    form_soho_mode: SohoBackupMode,
    form_soho_auto_index: bool,
    form_name: String,
    form_project_tag: String,
    form_local_path: String,
    form_password: String,
    form_password_confirm: String,
    form_rclone_remote: String,
    form_staging_dir: String,
    form_min_free_gb: String,
    form_source_folder: String,
    show_password: bool,

    show_import_modal: bool,
    import_modal_tab: ImportModalTab,
    imp_restic_is_remote: bool,
    imp_restic_target: String,
    imp_restic_password: String,
    imp_restic_pair: String,
    imp_soho_path: String,
    imp_soho_mode: SohoBackupMode,
    imp_soho_rclone: String,
    imp_world_engine: ArchiveEngine,
    imp_world_soho_mode: SohoBackupMode,
    imp_world_folder: String,
    imp_world_repo_name: String,
    imp_world_repo_path: String,
    imp_world_password: String,
    imp_world_password_confirm: String,
    imp_world_rclone: String,
    modal_busy: bool,

    show_gdrive_modal: bool,
    gdrive_remote_name: String,
    gdrive_client_id: String,
    gdrive_client_secret: String,
    gdrive_show_advanced: bool,
    gdrive_busy: bool,

    tx: mpsc::UnboundedSender<ArchiveBgEvent>,
    rx: mpsc::UnboundedReceiver<ArchiveBgEvent>,
}

impl ArchiveViewState {
    pub fn new(paths: &AppPaths) -> Self {
        let store = ArchiveRepoStore::load(&paths.archives_file()).unwrap_or_default();
        let selected_repo_id = store.repos.first().map(|r| r.id.clone());
        let (tx, rx) = mpsc::unbounded_channel();

        Self {
            store,
            selected_repo_id,
            sub_tab: ArchiveSubTab::ImportDedup,
            tool_health: ToolHealth::default(),
            tool_health_requested: false,
            installing_tool: None,
            snapshot_source: RepoSource::Local,
            snapshots: Vec::new(),
            loading_snapshots: false,
            local_repo_stats: None,
            loaded_repo_key: None,
            manual_scan_path: String::new(),
            scanning: false,
            queue: Vec::new(),
            queue_filter: String::new(),
            queue_status_msg: String::new(),
            job_running: false,
            job_paused: false,
            job_label: String::new(),
            job_progress: 0.0,
            job_done_items: 0,
            job_total_items: 0,
            restic_active: None,
            unzip_active: BTreeMap::new(),
            upload_pending_after_job: false,
            console_drawer_open: true,
            job_logs: VecDeque::with_capacity(500),
            pause_flag: None,
            cancel_flag: None,
            snap_search: String::new(),
            selected_snapshot_ids: HashSet::new(),
            range_input: String::new(),
            rebuild_scope: RebuildScope::WorldOnly,
            rebuild_mode: RebuildModeChoice::Folder,
            rebuild_dest_folder: String::new(),
            rebuild_zip_folder: String::new(),
            rebuild_profile_id: None,
            rebuild_world_prefix: "rebuilt".to_string(),
            last_rebuild_outputs: Vec::new(),
            show_new_repo_modal: false,
            editing_repo_id: None,
            form_engine: ArchiveEngine::Soho,
            form_soho_mode: SohoBackupMode::Zstd,
            form_soho_auto_index: true,
            form_name: String::new(),
            form_project_tag: String::new(),
            form_local_path: String::new(),
            form_password: String::new(),
            form_password_confirm: String::new(),
            form_rclone_remote: String::new(),
            form_staging_dir: String::new(),
            form_min_free_gb: "50".to_string(),
            form_source_folder: String::new(),
            show_password: false,
            show_import_modal: false,
            import_modal_tab: ImportModalTab::FromSohoRepo,
            imp_restic_is_remote: false,
            imp_restic_target: String::new(),
            imp_restic_password: String::new(),
            imp_restic_pair: String::new(),
            imp_soho_path: String::new(),
            imp_soho_mode: SohoBackupMode::Zstd,
            imp_soho_rclone: String::new(),
            imp_world_engine: ArchiveEngine::Soho,
            imp_world_soho_mode: SohoBackupMode::Zstd,
            imp_world_folder: String::new(),
            imp_world_repo_name: String::new(),
            imp_world_repo_path: String::new(),
            imp_world_password: String::new(),
            imp_world_password_confirm: String::new(),
            imp_world_rclone: String::new(),
            modal_busy: false,
            show_gdrive_modal: false,
            gdrive_remote_name: "gdrive".to_string(),
            gdrive_client_id: String::new(),
            gdrive_client_secret: String::new(),
            gdrive_show_advanced: false,
            gdrive_busy: false,
            tx,
            rx,
        }
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        if self.job_logs.len() >= 500 {
            self.job_logs.pop_front();
        }
        self.job_logs.push_back(msg.into());
    }

    fn console_text(&self) -> String {
        if self.job_logs.is_empty() {
            "Idle — drop world zips or folders above to get started.".to_string()
        } else {
            self.job_logs.iter().cloned().collect::<Vec<_>>().join("\n")
        }
    }

    fn active_repo(&self) -> Option<&ArchiveRepoConfig> {
        self.selected_repo_id
            .as_deref()
            .and_then(|id| self.store.get(id))
    }

    fn active_repo_mut(&mut self) -> Option<&mut ArchiveRepoConfig> {
        let id = self.selected_repo_id.clone()?;
        self.store.get_mut(&id)
    }

    fn existing_day_tags(&self) -> HashSet<String> {
        self.snapshots
            .iter()
            .filter_map(|s| s.day_tag.clone())
            .collect()
    }

    fn refresh_existing_flags_in_queue(&mut self) {
        let existing = self.existing_day_tags();
        for item in &mut self.queue {
            let was_in_repo = item.already_in_repo;
            item.already_in_repo = existing.contains(&item.label);
            if !was_in_repo && item.already_in_repo {
                item.selected = false;
            }
        }
    }

    pub fn enqueue_dropped_paths(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: Vec<PathBuf>,
    ) {
        if paths.is_empty() {
            return;
        }
        if self.active_repo().is_none() {
            self.push_log("No archive repository selected — create or import a repo first.");
            self.show_import_modal = true;
            return;
        }
        self.sub_tab = ArchiveSubTab::ImportDedup;
        self.spawn_scan_paths(rt, ctx, paths);
    }

    fn spawn_scan_paths(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: Vec<PathBuf>,
    ) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        let existing = self.existing_day_tags();
        let summary = if paths.len() == 1 {
            paths[0].display().to_string()
        } else {
            format!("{} dropped path(s)", paths.len())
        };
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let items = tokio::task::spawn_blocking(move || scan_dropped_paths(&paths, &existing))
                .await
                .unwrap_or_default();
            let _ = tx.send(ArchiveBgEvent::ScanFinished {
                items,
                source_summary: summary,
            });
            ctx.request_repaint();
        });
    }

    fn spawn_refresh_tool_health(
        &self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
    ) {
        let tools_dir = paths.tools_dir();
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let h = check_tool_health(&tools_dir).await;
            let _ = tx.send(ArchiveBgEvent::ToolHealthLoaded(h));
            ctx_c.request_repaint();
        });
    }

    fn spawn_refresh_snapshots(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        repo: ArchiveRepoConfig,
        source: RepoSource,
    ) {
        self.loading_snapshots = true;
        self.loaded_repo_key = Some((repo.id.clone(), source));
        let tools_dir = paths.tools_dir();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let local_bytes = if let Some(ref lp) = repo.local_repo_path {
                let p = lp.clone();
                tokio::task::spawn_blocking(move || measure_local_repo_bytes(&p))
                    .await
                    .ok()
            } else {
                None
            };
            match list_snapshots(&tools_dir, &repo, source).await {
                Ok(snaps) => {
                    let _ = tx.send(ArchiveBgEvent::SnapshotsLoaded {
                        repo_id: repo.id,
                        source,
                        snapshots: snaps,
                        local_bytes,
                    });
                }
                Err(e) => {
                    let _ = tx.send(ArchiveBgEvent::SnapshotsError {
                        repo_id: repo.id,
                        error: e.to_string(),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    fn spawn_pick_folder(
        &self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        target: FolderPickTarget,
        initial_dir: &str,
    ) {
        let trimmed = initial_dir.trim().trim_matches('"');
        let start = if !trimmed.is_empty() && PathBuf::from(trimmed).is_dir() {
            Some(PathBuf::from(trimmed))
        } else {
            None
        };
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let picked = tokio::task::spawn_blocking(move || {
                let mut dlg = rfd::FileDialog::new().set_title("Select Folder");
                if let Some(dir) = start {
                    dlg = dlg.set_directory(dir);
                }
                dlg.pick_folder()
            })
            .await
            .ok()
            .flatten();
            if let Some(path) = picked {
                let _ = tx.send(ArchiveBgEvent::FolderPicked { target, path });
                ctx_c.request_repaint();
            }
        });
    }

    fn spawn_sync_gdrive(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        repo: ArchiveRepoConfig,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel.clone());
        self.pause_flag = None;
        self.job_paused = false;
        self.job_running = true;
        self.job_done_items = 0;
        self.job_total_items = 0;
        self.job_label = format!("Syncing {} -> Google Drive...", repo.name);
        self.job_progress = 0.1;
        self.unzip_active.clear();
        self.restic_active = Some((
            "RCLONE SYNC".to_string(),
            0.1,
            "Uploading pack files to Google Drive...".to_string(),
        ));
        let tools_dir = paths.tools_dir();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let (ptx, mut prx) = mpsc::unbounded_channel();
            let fwd_tx = tx.clone();
            let fwd_ctx = ctx.clone();
            let fwd = tokio::spawn(async move {
                while let Some(ev) = prx.recv().await {
                    let _ = fwd_tx.send(ArchiveBgEvent::Progress(ev));
                    fwd_ctx.request_repaint();
                }
            });
            sync_repo_to_gdrive(tools_dir, repo, cancel, ptx).await;
            let _ = fwd.await;
            ctx.request_repaint();
        });
    }

    fn drain_events(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                ArchiveBgEvent::ToolHealthLoaded(h) => {
                    self.tool_health = h;
                }
                ArchiveBgEvent::ToolInstalled { tool, path } => {
                    self.installing_tool = None;
                    let msg = format!("Installed {tool} at {}", path.display());
                    self.push_log(msg.clone());
                    actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                    self.spawn_refresh_tool_health(rt, ctx, paths);
                }
                ArchiveBgEvent::GDriveConnected(remote) => {
                    self.gdrive_busy = false;
                    self.show_gdrive_modal = false;
                    let msg = format!("Connected Google Drive remote '{remote}'");
                    self.push_log(msg.clone());
                    actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                    self.spawn_refresh_tool_health(rt, ctx, paths);
                }
                ArchiveBgEvent::SnapshotsLoaded {
                    repo_id,
                    source,
                    snapshots,
                    local_bytes,
                } => {
                    if self.selected_repo_id.as_deref() == Some(&repo_id) {
                        self.loading_snapshots = false;
                        self.snapshots = snapshots;
                        self.snapshot_source = source;
                        if let Some(lb) = local_bytes {
                            self.local_repo_stats = Some(lb);
                        }
                        self.refresh_existing_flags_in_queue();
                    }
                }
                ArchiveBgEvent::SnapshotsError { repo_id, error } => {
                    if self.selected_repo_id.as_deref() == Some(&repo_id) {
                        self.loading_snapshots = false;
                        self.snapshots.clear();
                        self.push_log(format!("Snapshot load error: {error}"));
                        actions.push(ArchiveAction::Toast(ToastTone::Warn, error));
                    }
                }
                ArchiveBgEvent::RepoCreated(cfg) => {
                    self.modal_busy = false;
                    self.show_new_repo_modal = false;
                    self.editing_repo_id = None;
                    let id = cfg.id.clone();
                    let name = cfg.name.clone();
                    let source = if cfg.has_local() {
                        RepoSource::Local
                    } else {
                        RepoSource::GoogleDrive
                    };
                    self.store.upsert(cfg.clone());
                    let _ = self.store.save(&paths.archives_file());
                    self.selected_repo_id = Some(id);
                    self.snapshot_source = source;
                    self.loaded_repo_key = None;
                    actions.push(ArchiveAction::Toast(
                        ToastTone::Mr,
                        format!("Saved archive repository '{name}'"),
                    ));
                    self.spawn_refresh_snapshots(rt, ctx, paths, cfg, source);
                }
                ArchiveBgEvent::ExistingResticImported {
                    info,
                    is_remote,
                    raw_target,
                    password,
                    paired_local_or_remote,
                } => {
                    self.modal_busy = false;
                    self.show_import_modal = false;
                    let (local_path, rclone_remote) = if is_remote {
                        let lp = paired_local_or_remote.trim();
                        (
                            if lp.is_empty() {
                                None
                            } else {
                                Some(PathBuf::from(lp))
                            },
                            Some(raw_target.trim().to_string()),
                        )
                    } else {
                        let rr = paired_local_or_remote.trim();
                        (
                            Some(PathBuf::from(raw_target.trim())),
                            if rr.is_empty() {
                                None
                            } else {
                                Some(rr.to_string())
                            },
                        )
                    };
                    let mut cfg = ArchiveRepoConfig::new(
                        info.suggested_name.clone(),
                        info.suggested_project_tag.clone(),
                        local_path,
                        password,
                        rclone_remote,
                    );
                    if cfg.rclone_remote.is_none() {
                        cfg.upload_after_archive = false;
                    }
                    let id = cfg.id.clone();
                    let src = if cfg.has_local() {
                        RepoSource::Local
                    } else {
                        RepoSource::GoogleDrive
                    };
                    self.store.upsert(cfg.clone());
                    let _ = self.store.save(&paths.archives_file());
                    self.selected_repo_id = Some(id);
                    self.snapshot_source = src;
                    self.snapshots = info.snapshots;
                    self.loaded_repo_key = Some((cfg.id.clone(), src));
                    if let Some(ref lp) = cfg.local_repo_path {
                        self.local_repo_stats = Some(measure_local_repo_bytes(lp));
                    } else {
                        self.local_repo_stats = None;
                    }
                    self.push_log(format!(
                        "Imported existing Restic repo '{}' ({} snapshots).",
                        cfg.name, info.snapshot_count
                    ));
                    actions.push(ArchiveAction::Toast(
                        ToastTone::Mr,
                        format!(
                            "Imported '{}' ({} snapshots)",
                            cfg.name, info.snapshot_count
                        ),
                    ));
                }
                ArchiveBgEvent::WorldFolderImported { cfg, scan_folder } => {
                    self.modal_busy = false;
                    self.show_import_modal = false;
                    let id = cfg.id.clone();
                    let name = cfg.name.clone();
                    self.store.upsert(cfg.clone());
                    let _ = self.store.save(&paths.archives_file());
                    self.selected_repo_id = Some(id);
                    self.snapshot_source = RepoSource::Local;
                    self.sub_tab = ArchiveSubTab::ImportDedup;
                    self.manual_scan_path = scan_folder.display().to_string();
                    self.spawn_refresh_snapshots(rt, ctx, paths, cfg, RepoSource::Local);
                    self.spawn_scan_paths(rt, ctx, vec![scan_folder]);
                    actions.push(ArchiveAction::Toast(
                        ToastTone::Mr,
                        format!("Imported world archive '{name}' & scanning folder..."),
                    ));
                }
                ArchiveBgEvent::ScanFinished {
                    items,
                    source_summary,
                } => {
                    self.scanning = false;
                    let count = items.len();
                    let new_count = items.iter().filter(|i| i.selected).count();
                    self.queue = items;
                    self.queue_status_msg = format!(
                        "Scanned {source_summary}: {count} item(s) found ({new_count} selected new)."
                    );
                    self.push_log(self.queue_status_msg.clone());
                }
                ArchiveBgEvent::CheckFinished(res) => {
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;
                    self.unzip_active.clear();
                    actions.push(ArchiveAction::TaskProgress(None));
                    match res {
                        Ok(msg) => {
                            self.push_log(format!("restic check OK:\n{msg}"));
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Mr,
                                "Repository integrity check passed!".into(),
                            ));
                        }
                        Err(e) => {
                            self.push_log(format!("verify/check FAILED: {e}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Danger, e));
                        }
                    }
                }
                ArchiveBgEvent::SohoIndexFinished(res) => {
                    self.job_running = false;
                    self.restic_active = None;
                    actions.push(ArchiveAction::TaskProgress(None));
                    match res {
                        Ok(report) => {
                            let msg = format!(
                                "Soho index built: {} generation(s), mapped={}",
                                report.generations, report.has_mapped_index
                            );
                            self.push_log(&msg);
                            actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                        }
                        Err(e) => {
                            self.push_log(format!("Soho index FAILED: {e}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Danger, e));
                        }
                    }
                }
                ArchiveBgEvent::SohoRepairFinished(res) => {
                    self.job_running = false;
                    self.restic_active = None;
                    actions.push(ArchiveAction::TaskProgress(None));
                    match res {
                        Ok(report) => {
                            let msg = format!(
                                "Soho repair finished: {} generation(s) checked, {} repaired",
                                report.generations_checked, report.repaired_generations
                            );
                            self.push_log(&msg);
                            actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                        }
                        Err(e) => {
                            self.push_log(format!("Soho repair FAILED: {e}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Danger, e));
                        }
                    }
                }
                ArchiveBgEvent::FolderPicked { target, path } => {
                    let s = path.display().to_string();
                    match target {
                        FolderPickTarget::ManualScanFolder => {
                            self.manual_scan_path = s;
                            self.spawn_scan_paths(rt, ctx, vec![path]);
                        }
                        FolderPickTarget::NewRepoLocalPath => self.form_local_path = s,
                        FolderPickTarget::NewRepoSourceFolder => self.form_source_folder = s,
                        FolderPickTarget::NewRepoStagingDir => self.form_staging_dir = s,
                        FolderPickTarget::ImportResticLocalPath => self.imp_restic_target = s,
                        FolderPickTarget::ImportResticPairLocalPath => self.imp_restic_pair = s,
                        FolderPickTarget::ImportSohoLocalPath => self.imp_soho_path = s,
                        FolderPickTarget::ImportWorldFolder => {
                            self.imp_world_folder = s;
                            if self.imp_world_repo_name.trim().is_empty()
                                && let Some(name) = path
                                    .parent()
                                    .and_then(|p| p.file_name())
                                    .and_then(|n| n.to_str())
                            {
                                self.imp_world_repo_name = name.to_string();
                            }
                        }
                        FolderPickTarget::ImportWorldRepoPath => self.imp_world_repo_path = s,
                        FolderPickTarget::RebuildDestFolder => self.rebuild_dest_folder = s,
                        FolderPickTarget::RebuildZipFolder => self.rebuild_zip_folder = s,
                    }
                }
                ArchiveBgEvent::OpError(err) => {
                    self.installing_tool = None;
                    self.gdrive_busy = false;
                    self.modal_busy = false;
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;
                    self.unzip_active.clear();
                    actions.push(ArchiveAction::TaskProgress(None));
                    self.push_log(format!("ERROR: {err}"));
                    actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                }
                ArchiveBgEvent::Progress(pev) => match pev {
                    ArchiveProgressEvent::Stage {
                        index,
                        total,
                        label,
                        message,
                    } => {
                        self.job_total_items = total;
                        if message.starts_with("Deduplicating") {
                            self.unzip_active.remove(&label);
                            self.job_label = format!("[{index}/{total}] {message}");
                            self.restic_active =
                                Some((format!("RESTIC {label}"), 0.0, "Scanning files...".into()));
                        } else if message.starts_with("Soho backing up") {
                            self.unzip_active.remove(&label);
                            self.job_label = format!("[{index}/{total}] {message}");
                            self.restic_active =
                                Some((format!("SOHO {label}"), 0.0, message.clone()));
                        } else if message.starts_with("Restoring")
                            || message.starts_with("Soho restoring")
                        {
                            self.job_done_items = self.job_done_items.max(index.saturating_sub(1));
                            self.job_label = format!("[{index}/{total}] {message}");
                            self.restic_active = Some((
                                format!("RESTORE {label}"),
                                0.0,
                                "Restoring from repository...".into(),
                            ));
                        } else if self.restic_active.is_none() {
                            self.job_label = format!("[{index}/{total}] {message}");
                        }
                        self.push_log(format!("[{index}/{total}] {label}: {message}"));
                        actions.push(ArchiveAction::TaskProgress(Some((
                            self.job_progress,
                            self.job_label.clone(),
                        ))));
                    }
                    ArchiveProgressEvent::ItemProgress {
                        label,
                        phase,
                        percent,
                        detail,
                    } => {
                        let p = percent.clamp(0.0, 1.0);
                        if phase == "UNZIP" {
                            if p >= 1.0 {
                                self.unzip_active.remove(&label);
                            } else {
                                self.unzip_active.insert(label, (p, detail));
                            }
                        } else {
                            // RESTIC / RESTORE / ZIP — drives overall monotonic progress!
                            self.restic_active = Some((format!("{phase} {label}"), p, detail));
                            if self.job_total_items > 0 {
                                let base =
                                    self.job_done_items as f32 / self.job_total_items as f32;
                                let slice = 1.0 / self.job_total_items as f32;
                                let candidate = (base + slice * p).clamp(0.0, 0.99);
                                if candidate > self.job_progress {
                                    self.job_progress = candidate;
                                }
                            }
                        }
                    }
                    ArchiveProgressEvent::ItemFinished {
                        index,
                        total,
                        label,
                        mode,
                        snapshot_id,
                        raw_bytes,
                        packed_added,
                        elapsed_secs,
                    } => {
                        let saved_pct = if raw_bytes > 0 {
                            (1.0 - (packed_added as f64 / raw_bytes as f64)) * 100.0
                        } else {
                            0.0
                        };
                        let line = format!(
                            "[{index}/{total}] {label} ({}) -> snap={snapshot_id} | {} -> {} ({saved_pct:.1}% saved) in {elapsed_secs:.1}s",
                            mode.label(),
                            fmt_bytes(raw_bytes),
                            fmt_bytes(packed_added)
                        );
                        self.push_log(line);
                        self.unzip_active.remove(&label);
                        self.restic_active = None;
                        self.job_done_items = self.job_done_items.max(index);
                        self.job_total_items = total;
                        self.job_progress = if total > 0 {
                            (self.job_done_items as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            1.0
                        };
                        for q in &mut self.queue {
                            if q.label == label {
                                q.already_in_repo = true;
                                q.selected = false;
                            }
                        }
                    }
                    ArchiveProgressEvent::ItemSkipped {
                        index,
                        total,
                        label,
                        reason,
                    } => {
                        self.unzip_active.remove(&label);
                        self.job_done_items = self.job_done_items.max(index);
                        self.job_total_items = total;
                        self.push_log(format!("[{index}/{total}] {label} SKIPPED ({reason})"));
                    }
                    ArchiveProgressEvent::SyncProgress { line } => {
                        self.job_label = format!("GDrive: {line}");
                        self.restic_active = Some(("RCLONE SYNC".to_string(), 0.5, line));
                        actions.push(ArchiveAction::TaskProgress(Some((
                            0.6,
                            self.job_label.clone(),
                        ))));
                    }
                    ArchiveProgressEvent::Paused(p) => {
                        self.job_paused = p;
                    }
                    ArchiveProgressEvent::Log(msg) => {
                        self.push_log(msg);
                    }
                    ArchiveProgressEvent::Completed {
                        processed,
                        total_raw,
                        total_packed_added,
                        cancelled,
                    } => {
                        let saved = if total_raw > 0 {
                            (1.0 - (total_packed_added as f64 / total_raw as f64)) * 100.0
                        } else {
                            0.0
                        };
                        let msg = if cancelled {
                            format!(
                                "Archive stopped after {processed} item(s): {} -> {} ({saved:.1}% saved).",
                                fmt_bytes(total_raw),
                                fmt_bytes(total_packed_added)
                            )
                        } else {
                            format!(
                                "Archive complete ({processed} snapshot(s)): {} -> {} ({saved:.1}% saved).",
                                fmt_bytes(total_raw),
                                fmt_bytes(total_packed_added)
                            )
                        };
                        self.push_log(msg.clone());
                        self.restic_active = None;
                        self.unzip_active.clear();
                        if let Some(repo) = self.active_repo().cloned() {
                            self.spawn_refresh_snapshots(
                                rt,
                                ctx,
                                paths,
                                repo.clone(),
                                self.snapshot_source,
                            );
                            if !cancelled && self.upload_pending_after_job && repo.has_remote() {
                                self.upload_pending_after_job = false;
                                self.spawn_sync_gdrive(rt, ctx, paths, repo);
                                continue;
                            }
                        }
                        self.upload_pending_after_job = false;
                        self.job_running = false;
                        self.job_paused = false;
                        self.job_progress = 1.0;
                        actions.push(ArchiveAction::TaskProgress(None));
                        actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                    }
                    ArchiveProgressEvent::SyncCompleted { cancelled } => {
                        self.job_running = false;
                        self.job_paused = false;
                        self.job_progress = 1.0;
                        self.restic_active = None;
                        self.unzip_active.clear();
                        actions.push(ArchiveAction::TaskProgress(None));
                        let msg = if cancelled {
                            "Google Drive sync stopped (resumable anytime).".to_string()
                        } else {
                            "Google Drive sync complete!".to_string()
                        };
                        self.push_log(msg.clone());
                        actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                    }
                    ArchiveProgressEvent::RebuildFinished {
                        rebuilt,
                        output_paths,
                    } => {
                        self.job_running = false;
                        self.job_paused = false;
                        self.job_progress = 1.0;
                        self.restic_active = None;
                        self.unzip_active.clear();
                        actions.push(ArchiveAction::TaskProgress(None));
                        self.last_rebuild_outputs = output_paths;
                        let msg = format!("Rebuilt {rebuilt} snapshot(s) successfully.");
                        self.push_log(msg.clone());
                        actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                    }
                    ArchiveProgressEvent::Error(err) => {
                        self.upload_pending_after_job = false;
                        self.job_running = false;
                        self.job_paused = false;
                        self.restic_active = None;
                        self.unzip_active.clear();
                        actions.push(ArchiveAction::TaskProgress(None));
                        self.push_log(format!("ERROR: {err}"));
                        actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                    }
                },
            }
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        profiles: &ProfileStore,
    ) -> Vec<ArchiveAction> {
        let mut actions = Vec::new();
        self.drain_events(rt, ctx, paths, &mut actions);

        if !self.tool_health_requested {
            self.tool_health_requested = true;
            self.spawn_refresh_tool_health(rt, ctx, paths);
        }

        if let Some(repo) = self.active_repo().cloned() {
            let desired_source = if self.snapshot_source == RepoSource::Local && !repo.has_local()
            {
                RepoSource::GoogleDrive
            } else if self.snapshot_source == RepoSource::GoogleDrive && !repo.has_remote() {
                RepoSource::Local
            } else {
                self.snapshot_source
            };
            if desired_source != self.snapshot_source {
                self.snapshot_source = desired_source;
            }
            let key = (repo.id.clone(), self.snapshot_source);
            if self.loaded_repo_key.as_ref() != Some(&key) && !self.loading_snapshots {
                self.spawn_refresh_snapshots(rt, ctx, paths, repo, self.snapshot_source);
            }
        }

        if self.rebuild_dest_folder.is_empty() {
            self.rebuild_dest_folder = paths.root.join("rebuilt_worlds").display().to_string();
        }
        if self.rebuild_zip_folder.is_empty() {
            self.rebuild_zip_folder = paths.root.join("rebuilt_zips").display().to_string();
        }
        if self.rebuild_profile_id.is_none() {
            self.rebuild_profile_id = profiles.profiles.first().map(|p| p.id.clone());
        }

        // 1. Top Repository & Tool Bar
        self.ui_repo_header(ui, ctx, palette, rt, paths, &mut actions);
        ui.add_space(6.0);

        if self.active_repo().is_none() {
            self.ui_empty_state(ui, palette);
        } else {
            // Sub-tabs
            ui.horizontal(|ui| {
                if theme::term_tab(
                    ui,
                    palette,
                    "01 IMPORT & DEDUPLICATE",
                    self.sub_tab == ArchiveSubTab::ImportDedup,
                )
                .clicked()
                {
                    self.sub_tab = ArchiveSubTab::ImportDedup;
                }
                ui.add_space(12.0);
                if theme::term_tab(
                    ui,
                    palette,
                    &format!("02 SNAPSHOTS & REBUILD ({})", self.snapshots.len()),
                    self.sub_tab == ArchiveSubTab::SnapshotsRebuild,
                )
                .clicked()
                {
                    self.sub_tab = ArchiveSubTab::SnapshotsRebuild;
                }
                ui.add_space(12.0);
                if theme::term_tab(
                    ui,
                    palette,
                    &format!("03 CONSOLE ({})", self.job_logs.len()),
                    self.sub_tab == ArchiveSubTab::Console,
                )
                .clicked()
                {
                    self.sub_tab = ArchiveSubTab::Console;
                }
            });
            theme::term_divider(ui, palette);
            ui.add_space(4.0);

            // Always-visible live progress & Pause/Resume/Stop banner when a job is active
            if self.job_running {
                self.ui_active_job_banner(ui, palette);
                ui.add_space(6.0);
            }

            match self.sub_tab {
                ArchiveSubTab::ImportDedup => {
                    self.ui_import_dedup_tab(ui, ctx, palette, rt, paths, &mut actions);
                }
                ArchiveSubTab::SnapshotsRebuild => {
                    self.ui_snapshots_rebuild_tab(
                        ui,
                        ctx,
                        palette,
                        rt,
                        paths,
                        profiles,
                        &mut actions,
                    );
                }
                ArchiveSubTab::Console => {
                    self.ui_full_console_tab(ui, ctx, palette, &mut actions);
                }
            }
        }

        if self.show_new_repo_modal {
            self.ui_repo_modal(ctx, palette, rt, paths, &mut actions);
        }
        if self.show_import_modal {
            self.ui_import_existing_modal(ctx, palette, rt, paths, &mut actions);
        }
        if self.show_gdrive_modal {
            self.ui_connect_gdrive_modal(ctx, palette, rt, paths, &mut actions);
        }

        actions
    }

    fn ui_repo_header(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("WORLD ARCHIVES")
                        .monospace()
                        .size(14.0)
                        .strong()
                        .color(palette.ink),
                );
                ui.add_space(6.0);
                theme::term_badge(ui, "SOHO", palette.on_focus, palette.bot);
                if let Some(ref rv) = self.tool_health.restic_version {
                    let short = rv.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
                    theme::term_badge(ui, &short.to_uppercase(), palette.on_focus, palette.mr);
                } else {
                    let lbl = if self.installing_tool == Some("restic") {
                        "INSTALLING RESTIC..."
                    } else {
                        "INSTALL RESTIC"
                    };
                    if theme::term_button(ui, palette, lbl, ButtonTone::Warn).clicked()
                        && self.installing_tool.is_none()
                    {
                        self.installing_tool = Some("restic");
                        self.push_log("Downloading official restic binary into shared/tools/...");
                        let td = paths.tools_dir();
                        let tx = self.tx.clone();
                        let ctx_c = ctx.clone();
                        rt.spawn(async move {
                            match install_restic_tool(&td).await {
                                Ok(p) => {
                                    let _ = tx.send(ArchiveBgEvent::ToolInstalled {
                                        tool: "restic",
                                        path: p,
                                    });
                                }
                                Err(e) => {
                                    let _ = tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                }
                            }
                            ctx_c.request_repaint();
                        });
                    }
                }

                if self.tool_health.rclone_version.is_some() {
                    let remotes_n = self.tool_health.rclone_remotes.len();
                    theme::term_badge(
                        ui,
                        &format!("RCLONE:{remotes_n}"),
                        palette.on_focus,
                        palette.player,
                    );
                } else {
                    let lbl = if self.installing_tool == Some("rclone") {
                        "INSTALLING RCLONE..."
                    } else {
                        "INSTALL RCLONE"
                    };
                    if theme::term_button(ui, palette, lbl, ButtonTone::Warn).clicked()
                        && self.installing_tool.is_none()
                    {
                        self.installing_tool = Some("rclone");
                        self.push_log("Downloading official rclone binary into shared/tools/...");
                        let td = paths.tools_dir();
                        let tx = self.tx.clone();
                        let ctx_c = ctx.clone();
                        rt.spawn(async move {
                            match install_rclone_tool(&td).await {
                                Ok(p) => {
                                    let _ = tx.send(ArchiveBgEvent::ToolInstalled {
                                        tool: "rclone",
                                        path: p,
                                    });
                                }
                                Err(e) => {
                                    let _ = tx.send(ArchiveBgEvent::OpError(e.to_string()));
                                }
                            }
                            ctx_c.request_repaint();
                        });
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "IMPORT EXISTING", ButtonTone::Focus)
                        .clicked()
                    {
                        self.show_import_modal = true;
                        self.modal_busy = false;
                    }
                    if theme::term_button(ui, palette, "+ NEW REPO", ButtonTone::Secondary)
                        .clicked()
                    {
                        self.open_new_repo_modal(paths);
                    }
                    if theme::term_button(ui, palette, "CONNECT GDRIVE", ButtonTone::Bot)
                        .on_hover_text("1-click browser sign-in to Google Drive via rclone")
                        .clicked()
                    {
                        self.gdrive_busy = false;
                        self.show_gdrive_modal = true;
                    }
                });
            });

            if !self.store.repos.is_empty() {
                ui.add_space(6.0);
                theme::term_divider(ui, palette);

                let active_id = self.selected_repo_id.clone().unwrap_or_default();
                let active_name = self
                    .active_repo()
                    .map(|r| r.name.clone())
                    .unwrap_or_else(|| "<select>".into());

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("ACTIVE REPO:")
                            .monospace()
                            .size(11.5)
                            .color(palette.ink_muted),
                    );
                    egui::ComboBox::from_id_salt("archive_repo_select")
                        .selected_text(RichText::new(&active_name).monospace().size(12.0))
                        .width(210.0)
                        .show_ui(ui, |ui| {
                            for repo in &self.store.repos {
                                if ui
                                    .selectable_label(active_id == repo.id, &repo.name)
                                    .clicked()
                                {
                                    self.selected_repo_id = Some(repo.id.clone());
                                    self.loaded_repo_key = None;
                                    self.snapshots.clear();
                                    self.selected_snapshot_ids.clear();
                                    self.local_repo_stats = None;
                                }
                            }
                        });

                    if let Some(repo) = self.active_repo().cloned() {
                        let engine_badge = match repo.engine {
                            ArchiveEngine::Soho => {
                                format!("SOHO · {}", repo.soho_mode.as_str().to_uppercase())
                            }
                            ArchiveEngine::Restic => "RESTIC".to_string(),
                        };
                        theme::term_badge_bordered(
                            ui,
                            &engine_badge,
                            palette.bot,
                            palette.bg,
                            palette.bot,
                        );
                        if let Some((bytes, files)) = self.local_repo_stats {
                            theme::term_badge_bordered(
                                ui,
                                &format!("{} · {files} packs", fmt_bytes(bytes)),
                                palette.ink_dim,
                                palette.bg,
                                palette.border_hi,
                            );
                        }
                        if repo.has_remote() {
                            theme::term_badge_bordered(
                                ui,
                                "GDRIVE LINKED",
                                palette.player,
                                palette.bg,
                                palette.player,
                            );
                        }

                        if theme::term_button(ui, palette, "REFRESH", ButtonTone::Secondary)
                            .clicked()
                            && !self.loading_snapshots
                        {
                            self.spawn_refresh_snapshots(
                                rt,
                                ctx,
                                paths,
                                repo.clone(),
                                self.snapshot_source,
                            );
                        }
                        if theme::term_button(ui, palette, "VERIFY", ButtonTone::Secondary)
                            .clicked()
                            && !self.job_running
                        {
                            self.job_running = true;
                            self.job_paused = false;
                            self.job_done_items = 0;
                            self.job_total_items = 0;
                            self.job_progress = 0.35;
                            let check_lbl = if repo.engine == ArchiveEngine::Soho {
                                "Running Soho verify..."
                            } else {
                                "Running restic check..."
                            };
                            self.job_label = check_lbl.into();
                            self.unzip_active.clear();
                            self.restic_active = Some((
                                "VERIFY".into(),
                                0.5,
                                "Checking repository pack integrity...".into(),
                            ));
                            self.push_log(check_lbl);
                            let src = self.snapshot_source;
                            let tools_dir = paths.tools_dir();
                            let tx = self.tx.clone();
                            let ctx_c = ctx.clone();
                            let r = repo.clone();
                            rt.spawn(async move {
                                let res = check_repo(&tools_dir, &r, src)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(ArchiveBgEvent::CheckFinished(res));
                                ctx_c.request_repaint();
                            });
                        }
                        if repo.engine == ArchiveEngine::Soho {
                            if theme::term_button(ui, palette, "INDEX", ButtonTone::Secondary)
                                .on_hover_text("Build memory-mapped restore index for faster restores")
                                .clicked()
                                && !self.job_running
                            {
                                self.job_running = true;
                                self.job_paused = false;
                                self.job_done_items = 0;
                                self.job_total_items = 0;
                                self.job_progress = 0.5;
                                self.job_label = "Building Soho restore index...".into();
                                self.unzip_active.clear();
                                self.restic_active = Some((
                                    "INDEX".into(),
                                    0.5,
                                    "Building Soho restore index...".into(),
                                ));
                                self.push_log("Building Soho restore index...");
                                let tx = self.tx.clone();
                                let ctx_c = ctx.clone();
                                let r = repo.clone();
                                rt.spawn(async move {
                                    let res = index_soho_repo(&r)
                                        .await
                                        .map_err(|e| e.to_string());
                                    let _ = tx.send(ArchiveBgEvent::SohoIndexFinished(res));
                                    ctx_c.request_repaint();
                                });
                            }
                            if theme::term_button(ui, palette, "REPAIR", ButtonTone::Warn)
                                .on_hover_text("Verify and repair single-pack or single-manifest corruption")
                                .clicked()
                                && !self.job_running
                            {
                                self.job_running = true;
                                self.job_paused = false;
                                self.job_done_items = 0;
                                self.job_total_items = 0;
                                self.job_progress = 0.5;
                                self.job_label = "Repairing Soho repository...".into();
                                self.unzip_active.clear();
                                self.restic_active = Some((
                                    "REPAIR".into(),
                                    0.5,
                                    "Verifying and repairing Soho packs...".into(),
                                ));
                                self.push_log("Running Soho repair...");
                                let tx = self.tx.clone();
                                let ctx_c = ctx.clone();
                                let r = repo.clone();
                                rt.spawn(async move {
                                    let res = repair_soho_repo(&r)
                                        .await
                                        .map_err(|e| e.to_string());
                                    let _ = tx.send(ArchiveBgEvent::SohoRepairFinished(res));
                                    ctx_c.request_repaint();
                                });
                            }
                        }
                        if repo.has_local()
                            && repo.has_remote()
                            && theme::term_button(
                                ui,
                                palette,
                                "SYNC TO GDRIVE",
                                ButtonTone::Bot,
                            )
                            .clicked()
                            && !self.job_running
                        {
                            self.spawn_sync_gdrive(rt, ctx, paths, repo.clone());
                        }
                        if theme::term_button(ui, palette, "EDIT", ButtonTone::Subtle).clicked() {
                            self.open_edit_repo_modal(&repo);
                        }
                        if theme::term_button(ui, palette, "UNLINK", ButtonTone::Danger)
                            .on_hover_text(
                                "Removes this repo from ModsUndBots config only. Never deletes files on disk.",
                            )
                            .clicked()
                        {
                            self.store.remove(&repo.id);
                            let _ = self.store.save(&paths.archives_file());
                            self.selected_repo_id = self.store.repos.first().map(|r| r.id.clone());
                            self.loaded_repo_key = None;
                            self.snapshots.clear();
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                format!("Unlinked '{}' (disk files untouched)", repo.name),
                            ));
                        }
                    }
                });
            }
        });
    }

    fn ui_empty_state(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("NO WORLD ARCHIVE REPOSITORY CONFIGURED")
                        .monospace()
                        .size(14.0)
                        .strong()
                        .color(palette.focus),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Import an existing Restic repo (local or Google Drive), import an existing folder of Minecraft worlds,\nor create a new deduplicated repository to drop .zip worlds into.",
                    )
                    .monospace()
                    .size(12.0)
                    .color(palette.ink_dim),
                );
                ui.add_space(14.0);
                if theme::term_button(
                    ui,
                    palette,
                    "IMPORT EXISTING REPO / WORLDS",
                    ButtonTone::Cta,
                )
                .clicked()
                {
                    self.show_import_modal = true;
                    self.modal_busy = false;
                }
            });
            ui.add_space(20.0);
        });
    }

    fn render_labeled_bar(
        ui: &mut egui::Ui,
        palette: &Palette,
        left_label: &str,
        right_stat: &str,
        frac: f32,
        fill_col: Color32,
    ) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(left_label)
                    .monospace()
                    .size(11.0)
                    .strong()
                    .color(palette.ink),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(right_stat)
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_dim),
                    )
                    .truncate(),
                );
            });
        });
        let w = ui.available_width().max(80.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 8.0), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            let p = ui.painter();
            p.rect_filled(rect, egui::CornerRadius::ZERO, palette.bg);
            let clamped = frac.clamp(0.0, 1.0);
            if clamped > 0.0 {
                let fill_rect = egui::Rect::from_min_size(
                    rect.min,
                    egui::vec2((rect.width() * clamped).max(2.0), rect.height()),
                );
                p.rect_filled(fill_rect, egui::CornerRadius::ZERO, fill_col);
            }
            p.rect_stroke(
                rect,
                egui::CornerRadius::ZERO,
                egui::Stroke::new(1.0_f32, palette.border_hi),
                egui::StrokeKind::Inside,
            );
        }
    }

    fn ui_active_job_banner(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        theme::term_box(
            ui,
            palette.raised,
            if self.job_paused {
                palette.warn
            } else {
                palette.focus
            },
            Margin::same(10),
            |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let status_txt = if self.job_paused {
                        "PAUSED"
                    } else {
                        "RUNNING"
                    };
                    let status_col = if self.job_paused {
                        palette.warn
                    } else {
                        palette.mr
                    };
                    theme::term_badge(ui, status_txt, palette.on_focus, status_col);

                    let btn_reserve = if self.pause_flag.is_some() { 135.0 } else { 65.0 };
                    let lbl_w = (ui.available_width() - btn_reserve).max(120.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(lbl_w, 22.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&self.job_label)
                                        .monospace()
                                        .size(12.0)
                                        .strong()
                                        .color(palette.ink),
                                )
                                .truncate(),
                            );
                        },
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::term_button(ui, palette, "STOP", ButtonTone::Danger).clicked()
                            && let Some(ref flag) = self.cancel_flag
                        {
                            flag.store(true, Ordering::Relaxed);
                            if let Some(ref pf) = self.pause_flag {
                                pf.store(false, Ordering::Relaxed);
                            }
                            self.job_paused = false;
                            self.push_log("Stop requested (finishing current safe step)...");
                        }
                        if self.pause_flag.is_some() {
                            let (lbl, tone) = if self.job_paused {
                                ("RESUME", ButtonTone::Cta)
                            } else {
                                ("PAUSE", ButtonTone::Warn)
                            };
                            if theme::term_button(ui, palette, lbl, tone).clicked()
                                && let Some(ref pf) = self.pause_flag
                            {
                                let next = !self.job_paused;
                                pf.store(next, Ordering::Relaxed);
                                self.job_paused = next;
                                self.push_log(if next {
                                    "Job PAUSED by user."
                                } else {
                                    "Job RESUMED by user."
                                });
                            }
                        }
                    });
                });

                ui.add_space(6.0);
                let overall_pct = (self.job_progress * 100.0).round() as u32;
                let overall_stat = if self.job_total_items > 0 {
                    format!(
                        "{}/{} items · {overall_pct}%",
                        self.job_done_items, self.job_total_items
                    )
                } else {
                    format!("{overall_pct}%")
                };
                Self::render_labeled_bar(
                    ui,
                    palette,
                    "OVERALL",
                    &overall_stat,
                    self.job_progress,
                    if self.job_paused {
                        palette.warn
                    } else {
                        palette.focus
                    },
                );

                if let Some((ref label, pct, ref detail)) = self.restic_active {
                    ui.add_space(5.0);
                    let pct_i = (pct * 100.0).round() as u32;
                    Self::render_labeled_bar(
                        ui,
                        palette,
                        label,
                        &format!("{pct_i}% · {detail}"),
                        pct,
                        palette.mr,
                    );
                }

                for (day, (pct, detail)) in &self.unzip_active {
                    ui.add_space(4.0);
                    let pct_i = (pct * 100.0).round() as u32;
                    Self::render_labeled_bar(
                        ui,
                        palette,
                        &format!("UNZIP {day}"),
                        &format!("{pct_i}% · {detail}"),
                        *pct,
                        palette.player,
                    );
                }
            },
        );
    }

    fn ui_import_dedup_tab(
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
        theme::term_box(
            ui,
            palette.surface,
            palette.focus,
            Margin::same(10),
            |ui| {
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
                            .hint_text(r"e.g. D:\mc_world_archive\bestes_projekt_1_18\worlds")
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
                    let scan_lbl = if self.scanning { "SCANNING..." } else { "SCAN PATH" };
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
            },
        );

        ui.add_space(6.0);

        // Queue controls + Run bar
        let selected_count = self.queue.iter().filter(|q| q.selected).count();
        let selected_bytes: u64 = self
            .queue
            .iter()
            .filter(|q| q.selected)
            .map(|q| q.total_source_bytes)
            .sum();

        let drawer_h = if self.console_drawer_open { 175.0 } else { 36.0 };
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
                                if ui.selectable_label(r_mut.unzip_workers == val, txt).clicked()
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
                            self.restic_active = Some((
                                "STARTING".into(),
                                0.0,
                                "Preparing pipeline...".into(),
                            ));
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
                    {
                        if theme::term_toggle(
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

    #[allow(clippy::too_many_arguments)]
    fn ui_snapshots_rebuild_tab(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        profiles: &ProfileStore,
        actions: &mut Vec<ArchiveAction>,
    ) {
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
                    230.0,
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
        let drawer_h = if self.console_drawer_open { 165.0 } else { 36.0 };
        let list_h = (ui.available_height() - drawer_h - 60.0).clamp(140.0, 320.0);

        ui.columns(2, |cols| {
            theme::term_surface(&mut cols[0], palette, |ui| {
                ui.set_width(ui.available_width());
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
                if self.loading_snapshots {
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
                    let q = self.snap_search.trim().to_ascii_lowercase();
                    egui::ScrollArea::vertical()
                        .id_salt("snapshots_list_scroll")
                        .max_height(list_h)
                        .show(ui, |ui| {
                            for snap in &self.snapshots {
                                let lbl = snap.display_label();
                                if !q.is_empty()
                                    && !lbl.to_ascii_lowercase().contains(&q)
                                    && !snap.short_id.to_ascii_lowercase().contains(&q)
                                {
                                    continue;
                                }
                                let mut on = self.selected_snapshot_ids.contains(&snap.id);
                                ui.horizontal(|ui| {
                                    if theme::term_toggle(ui, palette, &mut on, lbl, palette.focus)
                                        .changed()
                                    {
                                        if on {
                                            self.selected_snapshot_ids.insert(snap.id.clone());
                                        } else {
                                            self.selected_snapshot_ids.remove(&snap.id);
                                        }
                                    }
                                    ui.label(
                                        RichText::new(&snap.short_id)
                                            .monospace()
                                            .size(11.0)
                                            .color(palette.meta),
                                    );
                                    let short_time = snap.time.get(..19).unwrap_or(&snap.time);
                                    ui.label(
                                        RichText::new(short_time)
                                            .monospace()
                                            .size(10.5)
                                            .color(palette.ink_muted),
                                    );
                                });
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
                ui.horizontal(|ui| {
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
                    ui.radio_value(&mut self.rebuild_mode, RebuildModeChoice::Zip, "Export .zip");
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
                                self.cancel_flag = None;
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
                                        tools_dir, r_clone, src, sel_snaps, scope, target, staging,
                                        ptx,
                                    )
                                    .await;
                                    let _ = fwd.await;
                                    ctx_c.request_repaint();
                                });
                            }
                        }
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

    fn ui_console_drawer(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        actions: &mut Vec<ArchiveAction>,
    ) {
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let arrow = if self.console_drawer_open { "▼" } else { "▲" };
                if theme::term_button(
                    ui,
                    palette,
                    &format!("{arrow} LIVE CONSOLE ({})", self.job_logs.len()),
                    ButtonTone::Subtle,
                )
                .clicked()
                {
                    self.console_drawer_open = !self.console_drawer_open;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                        self.job_logs.clear();
                    }
                    if theme::term_button(ui, palette, "COPY LOG", ButtonTone::Secondary).clicked()
                    {
                        ctx.copy_text(self.console_text());
                        actions.push(ArchiveAction::Toast(
                            ToastTone::Focus,
                            "Copied archive console log to clipboard".into(),
                        ));
                    }
                });
            });

            if self.console_drawer_open {
                ui.add_space(4.0);
                let mut buf = self.console_text();
                egui::ScrollArea::vertical()
                    .id_salt("archive_console_drawer_scroll")
                    .max_height(120.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.add_sized(
                            [ui.available_width(), 116.0],
                            egui::TextEdit::multiline(&mut buf)
                                .font(egui::FontId::monospace(11.0))
                                .desired_width(f32::INFINITY),
                        );
                    });
            }
        });
    }

    fn ui_full_console_tab(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        actions: &mut Vec<ArchiveAction>,
    ) {
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::section_header(
                    ui,
                    palette,
                    &format!("LIVE ARCHIVE CONSOLE ({} lines)", self.job_logs.len()),
                    palette.focus,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                        self.job_logs.clear();
                    }
                    if theme::term_button(ui, palette, "COPY ALL", ButtonTone::Focus).clicked() {
                        ctx.copy_text(self.console_text());
                        actions.push(ArchiveAction::Toast(
                            ToastTone::Focus,
                            "Copied full console log to clipboard".into(),
                        ));
                    }
                });
            });
            ui.add_space(6.0);
            let avail_h = (ui.available_height() - 16.0).max(200.0);
            let mut buf = self.console_text();
            egui::ScrollArea::vertical()
                .id_salt("archive_full_console_scroll")
                .max_height(avail_h)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.add_sized(
                        [ui.available_width(), avail_h - 4.0],
                        egui::TextEdit::multiline(&mut buf)
                            .font(egui::FontId::monospace(11.5))
                            .desired_width(f32::INFINITY),
                    );
                });
        });
    }

    fn select_day_range(&mut self) {
        let raw = self.range_input.trim();
        let parts: Vec<&str> = raw.split(['-', '.', ',']).filter(|s| !s.is_empty()).collect();
        if parts.len() == 2
            && let (Ok(a), Ok(b)) = (
                parts[0].trim_start_matches("Day_").parse::<u64>(),
                parts[1].trim_start_matches("Day_").parse::<u64>(),
            )
        {
            let lo = a.min(b);
            let hi = a.max(b);
            for snap in &self.snapshots {
                if let Some(ref tag) = snap.day_tag
                    && let Some(num_str) = tag.strip_prefix("Day_")
                    && let Ok(n) = num_str.parse::<u64>()
                    && (lo..=hi).contains(&n)
                {
                    self.selected_snapshot_ids.insert(snap.id.clone());
                }
            }
        } else if !raw.is_empty() {
            let needle = raw.to_ascii_lowercase();
            for snap in &self.snapshots {
                if snap.display_label().to_ascii_lowercase().contains(&needle) {
                    self.selected_snapshot_ids.insert(snap.id.clone());
                }
            }
        }
    }

    fn open_new_repo_modal(&mut self, paths: &AppPaths) {
        self.editing_repo_id = None;
        self.form_engine = ArchiveEngine::Soho;
        self.form_soho_mode = SohoBackupMode::Zstd;
        self.form_soho_auto_index = true;
        self.form_name.clear();
        self.form_project_tag.clear();
        self.form_local_path = paths
            .root
            .join("soho_repos")
            .join("my_world")
            .display()
            .to_string();
        self.form_password.clear();
        self.form_password_confirm.clear();
        self.form_rclone_remote.clear();
        self.form_staging_dir.clear();
        self.form_min_free_gb = "50".to_string();
        self.form_source_folder.clear();
        self.show_password = false;
        self.modal_busy = false;
        self.show_new_repo_modal = true;
    }

    fn open_edit_repo_modal(&mut self, repo: &ArchiveRepoConfig) {
        self.editing_repo_id = Some(repo.id.clone());
        self.form_engine = repo.engine;
        self.form_soho_mode = repo.soho_mode;
        self.form_soho_auto_index = repo.soho_auto_index;
        self.form_name = repo.name.clone();
        self.form_project_tag = repo.project_tag.clone();
        self.form_local_path = repo
            .local_repo_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.form_password = repo.password.clone();
        self.form_password_confirm = repo.password.clone();
        self.form_rclone_remote = repo.rclone_remote.clone().unwrap_or_default();
        self.form_staging_dir = repo
            .staging_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.form_min_free_gb = format!("{}", repo.min_free_gb);
        self.form_source_folder = repo
            .source_world_folder
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.show_password = false;
        self.modal_busy = false;
        self.show_new_repo_modal = true;
    }

    fn render_password_pair(
        ui: &mut egui::Ui,
        palette: &Palette,
        label: &str,
        confirm_label: &str,
        pw: &mut String,
        pw_confirm: &mut String,
        show: &mut bool,
        width: f32,
    ) -> bool {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(label)
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_muted),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let eye_lbl = if *show { "HIDE" } else { "SHOW" };
                if theme::term_button(ui, palette, eye_lbl, ButtonTone::Subtle).clicked() {
                    *show = !*show;
                }
            });
        });
        ui.add_sized(
            [width, 24.0],
            egui::TextEdit::singleline(pw).password(!*show),
        );

        ui.label(
            RichText::new(confirm_label)
                .monospace()
                .size(11.0)
                .color(palette.ink_muted),
        );
        ui.add_sized(
            [width, 24.0],
            egui::TextEdit::singleline(pw_confirm).password(!*show),
        );

        let matches = !pw.is_empty() && pw == pw_confirm;
        if !pw.is_empty() || !pw_confirm.is_empty() {
            let (msg, col): (&str, Color32) = if pw.is_empty() {
                ("Enter a password", palette.warn)
            } else if pw == pw_confirm {
                ("✓ Passwords match", palette.mr)
            } else {
                ("✗ Passwords do not match", palette.danger)
            };
            ui.label(RichText::new(msg).monospace().size(11.0).color(col));
        }
        matches
    }

    fn ui_repo_modal(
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

                ui.label(RichText::new("NAME").monospace().size(11.0).color(palette.ink_muted));
                ui.add_sized([480.0, 24.0], egui::TextEdit::singleline(&mut self.form_name));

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
                    ui.add_sized([400.0, 24.0], egui::TextEdit::singleline(&mut self.form_local_path));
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
                        "RESTIC PASSWORD (required by Restic)",
                        "CONFIRM PASSWORD (type twice)",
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

                ui.label(
                    RichText::new("GOOGLE DRIVE RCLONE REMOTE (optional)")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                ui.add_sized(
                    [480.0, 24.0],
                    egui::TextEdit::singleline(&mut self.form_rclone_remote)
                        .hint_text("e.g. gdrive:Minecraft/Bestes_projekt/Timelapse/Worlds/restic_repo"),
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
                            .hint_text(r"e.g. D:\mc_world_archive\bestes_projekt_1_18\worlds"),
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
                                c
                            } else {
                                ArchiveRepoConfig::new(
                                    name,
                                    tag,
                                    local_opt.clone(),
                                    pass.clone(),
                                    remote_opt,
                                )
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
                                        .unwrap_or_else(|e| {
                                            Err(mub_core::MubError::Launch(e.to_string()))
                                        })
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

    fn ui_import_existing_modal(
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
                        self.import_modal_tab == ImportModalTab::FromSohoRepo,
                    )
                    .clicked()
                    {
                        self.import_modal_tab = ImportModalTab::FromSohoRepo;
                    }
                    ui.add_space(12.0);
                    if theme::term_tab(
                        ui,
                        palette,
                        "FROM RESTIC REPO (LOCAL / GDRIVE)",
                        self.import_modal_tab == ImportModalTab::FromResticRepo,
                    )
                    .clicked()
                    {
                        self.import_modal_tab = ImportModalTab::FromResticRepo;
                    }
                    ui.add_space(12.0);
                    if theme::term_tab(
                        ui,
                        palette,
                        "FROM EXISTING WORLD FOLDER",
                        self.import_modal_tab == ImportModalTab::FromWorldFolder,
                    )
                    .clicked()
                    {
                        self.import_modal_tab = ImportModalTab::FromWorldFolder;
                    }
                });
                theme::term_divider(ui, palette);
                ui.add_space(4.0);

                match self.import_modal_tab {
                    ImportModalTab::FromSohoRepo => {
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
                    ImportModalTab::FromResticRepo => {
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
                            "gdrive:Minecraft/Bestes_projekt/Timelapse/Worlds/restic_repo"
                        } else {
                            r"D:\mc_world_archive\bestes_projekt_1_18\restic_repo"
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
                    ImportModalTab::FromWorldFolder => {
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
                                    .hint_text(r"D:\mc_world_archive\bestes_projekt_1_18\worlds"),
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
                                .hint_text("bestes_projekt_1_18"),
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
                                r"D:\mc_world_archive\bestes_projekt_1_18\soho_repo"
                            } else {
                                r"D:\mc_world_archive\bestes_projekt_1_18\restic_repo"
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
                                "RESTIC PASSWORD (required by Restic):",
                                "CONFIRM PASSWORD (type twice):",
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
                                "gdrive:Minecraft/Bestes_projekt/Timelapse/Worlds/restic_repo",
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

    fn ui_connect_gdrive_modal(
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
                if theme::term_toggle(
                    ui,
                    palette,
                    &mut self.gdrive_show_advanced,
                    "Advanced: Use Own Google Cloud Client ID / Secret (optional)",
                    palette.focus,
                )
                .changed()
                {}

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

fn fmt_bytes(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GB {
        format!("{:.2} GB", bytes as f64 / GB)
    } else if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}
