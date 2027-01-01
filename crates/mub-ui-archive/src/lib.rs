mod activity;
mod export_dialog;
pub mod import_dedup;
mod map_build;
pub mod map_view;
pub mod modals;
pub mod sftp;
pub mod snapshots;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use map_view::MapViewState;
use mub_archive::{
    ArchiveEngine, ArchiveProgressEvent, ArchiveQueueItem, ArchiveRepoConfig, ArchiveRepoStore,
    ArchiveSnapshot, ImportedRepoInfo, IngestProgress, MapIngestSummary, NOT_ARCHIVED_NOTE,
    QuickMap, RebuildScope, RepoSource, SohoBackupMode, SohoIndexReport, SohoVerifyReport,
    ToolHealth, add_quick_map, check_repo, check_tool_health, index_soho_repo, install_rclone_tool,
    install_restic_tool, list_snapshots, mark_archived_items, measure_local_repo_bytes,
    repair_soho_repo, scan_dropped_paths, sync_repo_to_gdrive,
};
use mub_core::AppPaths;
use tokio::sync::mpsc;

use mub_ui::format::format_bytes as fmt_bytes;
use mub_ui::theme::{self, ButtonTone, Palette};
use mub_ui::{AppCtx, ToastTone};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveSubTab {
    ImportDedup,
    SnapshotsRebuild,
    Sftp,
    Console,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportModalTab {
    SohoRepo,
    ResticRepo,
    WorldFolder,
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
    MapStoreDir,
    SftpDownloadDest,
    ExportOut,
}

pub enum ArchiveAction {
    Toast(ToastTone, String),
    /// Show the Map page.
    OpenMap,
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
    LocalRepoBytesLoaded {
        repo_id: String,
        source: RepoSource,
        local_bytes: (u64, usize),
    },
    SnapshotsError {
        repo_id: String,
        error: String,
    },
    RepoCreated(ArchiveRepoConfig),
    ExistingResticImported {
        info: ImportedRepoInfo,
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
    MapJarPicked(PathBuf),
    MapPackPicked(PathBuf),
    QuickSourcePicked(PathBuf),
    QuickMapAdded(Result<QuickMap, String>),
    MapIngestProgress(IngestProgress),
    MapIngestFinished {
        repo_id: String,
        result: Result<MapIngestSummary, String>,
    },
    MapSweepProgress {
        done: usize,
        total: usize,
        msg: String,
    },
    MapSweepFinished(Result<u32, String>),
    MapCacheCleared(Result<u64, String>),
    SftpConnected {
        server_id: String,
        client: Arc<mub_archive::SftpClient>,
        path: String,
        entries: Result<Vec<mub_archive::SftpEntry>, String>,
    },
    SftpHostKeyPrompt(sftp::HostKeyPromptState),
    SftpDirLoaded {
        path: String,
        result: Result<Vec<mub_archive::SftpEntry>, String>,
    },
    SftpTreeDirLoaded {
        path: String,
        result: Result<Vec<mub_archive::SftpEntry>, String>,
    },
    SftpKeyFilePicked(PathBuf),
    SftpDownloadProgress(mub_archive::SftpProgressEvent),
    SftpDownloadFinished {
        dest_dir: PathBuf,
        result: Result<usize, String>,
    },
    SftpError(String),
    Progress(ArchiveProgressEvent),
    /// The area that changed over all days, for the export dialog.
    ExportArea(Result<Option<mub_archive::export::Area>, String>),
    /// `None` when the estimate was cancelled.
    ExportEstimate(Option<Result<mub_archive::export::Estimate, String>>),
    ExportProgress(mub_archive::export::Progress),
    ExportFinished(Result<mub_archive::export::Summary, String>),
    OpError(String),
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct CachedRepoIndex {
    snapshots: Vec<ArchiveSnapshot>,
    local_bytes: Option<(u64, usize)>,
}

fn cache_key(repo_id: &str, source: RepoSource) -> String {
    let s = match source {
        RepoSource::Local => "local",
        RepoSource::GoogleDrive => "gdrive",
    };
    format!("{repo_id}:{s}")
}

fn cache_file_path(paths: &AppPaths) -> PathBuf {
    paths.root.join("archives-index-cache.json")
}

fn load_snapshot_cache(paths: &AppPaths) -> HashMap<String, CachedRepoIndex> {
    std::fs::read_to_string(cache_file_path(paths))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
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
    snapshot_cache: HashMap<String, CachedRepoIndex>,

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
    /// Items of the running job that failed.
    job_failed_items: usize,
    pub console_drawer_open: bool,
    pub job_logs: VecDeque<String>,
    pause_flag: Option<Arc<AtomicBool>>,
    cancel_flag: Option<Arc<AtomicBool>>,
    /// The "Build full map" run in progress, if any.
    map_build: Option<map_build::MapBuild>,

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
    form_map_auto_ingest: bool,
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

    pub map_view: MapViewState,
    /// EXPORT was pressed; the dialog opens once the map is loaded.
    export_requested: bool,
    export: Option<export_dialog::ExportDialog>,
    /// What the last export wrote.
    last_export: Vec<PathBuf>,
    pub sftp: sftp::SftpViewState,

    tx: mpsc::UnboundedSender<ArchiveBgEvent>,
    rx: mpsc::UnboundedReceiver<ArchiveBgEvent>,
}

impl ArchiveViewState {
    pub fn new(paths: &AppPaths) -> Self {
        let store = ArchiveRepoStore::load(&paths.archives_file()).unwrap_or_default();
        let selected_repo_id = store.startup_repo().map(|r| r.id.clone());
        let snapshot_cache = load_snapshot_cache(paths);
        let initial_source = store
            .repos
            .first()
            .map(|r| {
                if r.has_local() {
                    RepoSource::Local
                } else {
                    RepoSource::GoogleDrive
                }
            })
            .unwrap_or(RepoSource::Local);
        let (initial_snapshots, initial_local_stats) = selected_repo_id
            .as_deref()
            .and_then(|id| snapshot_cache.get(&cache_key(id, initial_source)))
            .map(|c| (c.snapshots.clone(), c.local_bytes))
            .unwrap_or_default();
        let (tx, rx) = mpsc::unbounded_channel();

        Self {
            store,
            selected_repo_id,
            sub_tab: ArchiveSubTab::ImportDedup,
            tool_health: ToolHealth::default(),
            tool_health_requested: false,
            installing_tool: None,
            snapshot_source: initial_source,
            snapshots: initial_snapshots,
            loading_snapshots: false,
            local_repo_stats: initial_local_stats,
            loaded_repo_key: None,
            snapshot_cache,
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
            job_failed_items: 0,
            console_drawer_open: false,
            job_logs: VecDeque::with_capacity(500),
            pause_flag: None,
            cancel_flag: None,
            map_build: None,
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
            form_map_auto_ingest: true,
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
            import_modal_tab: ImportModalTab::SohoRepo,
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
            map_view: MapViewState::new(),
            export_requested: false,
            export: None,
            last_export: Vec::new(),
            sftp: sftp::SftpViewState::new(paths),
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

    /// What the Map tab shows: the selected archive repository, or the selected quick map
    /// dressed up as one (never saved to `archives.json`).
    fn map_target(&self, paths: &AppPaths) -> Option<ArchiveRepoConfig> {
        if !self.map_view.quick_mode {
            return self.active_repo().cloned();
        }
        let name = self.map_view.quick_selected.clone()?;
        let mut target = ArchiveRepoConfig::new_soho(
            name.as_str(),
            name.as_str(),
            None,
            SohoBackupMode::Zstd,
            None,
        );
        target.id = format!("quick:{name}");
        target.map_store_path = Some(paths.quick_maps_dir().join(&name));
        target.map_jar_path = self.map_view.quick_jar.clone();
        target.map_resource_packs = self.map_view.quick_packs.clone();
        Some(target)
    }

    fn spawn_add_quick_map(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        source: PathBuf,
        actions: &mut Vec<ArchiveAction>,
    ) {
        if self.job_running {
            actions.push(ArchiveAction::Toast(
                ToastTone::Warn,
                "Wait for the running job to finish first.".into(),
            ));
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(Arc::clone(&cancel));
        self.pause_flag = None;
        self.job_paused = false;
        self.job_running = true;
        self.job_done_items = 0;
        self.job_total_items = 1;
        self.job_progress = 0.05;
        self.job_label = "Creating quick map...".into();
        self.unzip_active.clear();
        self.restic_active = Some((
            "CLAUDIUS QUICK MAP".into(),
            0.05,
            source.display().to_string(),
        ));
        self.push_log(format!("Creating quick map from {}", source.display()));

        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        let paths = paths.clone();
        rt.spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                add_quick_map(&paths, &source, None, Some(&cancel)).map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|e| Err(format!("Quick map task panicked: {e}")));
            let _ = tx.send(ArchiveBgEvent::QuickMapAdded(result));
            ctx_c.request_repaint();
        });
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
        if let Some(engine) = self.active_repo().map(|r| r.engine) {
            mark_archived_items(&mut self.queue, engine, &existing);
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
        let engine = self.active_repo().map(|r| r.engine);
        let summary = if paths.len() == 1 {
            paths[0].display().to_string()
        } else {
            format!("{} dropped path(s)", paths.len())
        };
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let items = tokio::task::spawn_blocking(move || {
                let mut items = scan_dropped_paths(&paths, &existing);
                if let Some(engine) = engine {
                    mark_archived_items(&mut items, engine, &existing);
                }
                items
            })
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

    pub fn has_active_map_work(&self) -> bool {
        self.map_build.is_some()
    }

    pub fn clear_snapshot_cache_in_memory(&mut self) {
        self.snapshot_cache.clear();
        self.loaded_repo_key = None;
    }

    pub fn release_map_cache_handles(&mut self, archive_maps: bool, quick_maps: bool) {
        self.map_view
            .release_store_handles(archive_maps, quick_maps);
    }

    pub fn warm_default_repo(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
    ) {
        if !self.tool_health_requested {
            self.tool_health_requested = true;
            self.spawn_refresh_tool_health(rt, ctx, paths);
        }
        if let Some(repo) = self.active_repo().cloned() {
            let source = if repo.has_local() {
                RepoSource::Local
            } else {
                RepoSource::GoogleDrive
            };
            self.snapshot_source = source;
            if !self.loading_snapshots {
                self.spawn_refresh_snapshots(rt, ctx, paths, repo, source);
            }
        }
    }

    fn save_snapshot_cache(&self, paths: &AppPaths) {
        let path = cache_file_path(paths);
        if let Ok(json) = serde_json::to_string(&self.snapshot_cache) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(tmp, path);
            }
        }
    }

    fn apply_cached_index(&mut self, repo_id: &str, source: RepoSource) {
        if let Some(entry) = self.snapshot_cache.get(&cache_key(repo_id, source)) {
            self.snapshots = entry.snapshots.clone();
            self.local_repo_stats = entry.local_bytes;
        }
    }

    fn spawn_refresh_snapshots(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        repo: ArchiveRepoConfig,
        source: RepoSource,
    ) {
        self.apply_cached_index(&repo.id, source);
        self.loading_snapshots = true;
        self.loaded_repo_key = Some((repo.id.clone(), source));
        let tools_dir = paths.tools_dir();
        let tx = self.tx.clone();
        let ctx_list = ctx.clone();

        // Measure local disk usage concurrently so it never delays snapshot listing.
        if let Some(ref lp) = repo.local_repo_path {
            let p = lp.clone();
            let tx_sz = self.tx.clone();
            let ctx_sz = ctx.clone();
            let repo_id_sz = repo.id.clone();
            rt.spawn(async move {
                if let Ok(lb) =
                    tokio::task::spawn_blocking(move || measure_local_repo_bytes(&p)).await
                {
                    let _ = tx_sz.send(ArchiveBgEvent::LocalRepoBytesLoaded {
                        repo_id: repo_id_sz,
                        source,
                        local_bytes: lb,
                    });
                    ctx_sz.request_repaint();
                }
            });
        }

        rt.spawn(async move {
            match list_snapshots(&tools_dir, &repo, source).await {
                Ok(snaps) => {
                    let _ = tx.send(ArchiveBgEvent::SnapshotsLoaded {
                        repo_id: repo.id,
                        source,
                        snapshots: snaps,
                        local_bytes: None,
                    });
                }
                Err(e) => {
                    let _ = tx.send(ArchiveBgEvent::SnapshotsError {
                        repo_id: repo.id,
                        error: e.to_string(),
                    });
                }
            }
            ctx_list.request_repaint();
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

    pub fn drain_events(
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
                    let entry = self
                        .snapshot_cache
                        .entry(cache_key(&repo_id, source))
                        .or_default();
                    entry.snapshots = snapshots.clone();
                    if let Some(lb) = local_bytes {
                        entry.local_bytes = Some(lb);
                    }
                    self.save_snapshot_cache(paths);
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
                ArchiveBgEvent::LocalRepoBytesLoaded {
                    repo_id,
                    source,
                    local_bytes,
                } => {
                    let entry = self
                        .snapshot_cache
                        .entry(cache_key(&repo_id, source))
                        .or_default();
                    entry.local_bytes = Some(local_bytes);
                    self.save_snapshot_cache(paths);
                    if self.selected_repo_id.as_deref() == Some(&repo_id)
                        && self.snapshot_source == source
                    {
                        self.local_repo_stats = Some(local_bytes);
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
                    let left_out: Vec<String> = self
                        .queue
                        .iter()
                        .flat_map(|i| i.notes.iter().map(move |n| (&i.label, n)))
                        .filter(|(_, n)| n.starts_with(NOT_ARCHIVED_NOTE))
                        .map(|(label, n)| format!("{label}: {n}"))
                        .collect();
                    if let Some(first) = left_out.first() {
                        self.push_log(format!(
                            "Warning: {} item(s) have folders that will not be archived, e.g. {first}",
                            left_out.len()
                        ));
                    }
                }
                ArchiveBgEvent::CheckFinished(res) => {
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;
                    self.unzip_active.clear();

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
                        FolderPickTarget::MapStoreDir => {
                            if let Some(mut repo) = self.map_target(paths) {
                                repo.map_store_path = Some(path);
                                self.save_repo_map_config(&repo, paths);
                                self.map_view.stop_web_server();
                                self.map_view.on_cache_cleared();
                                self.map_view.clear_renderer_error();
                                self.map_view.refresh_status(rt, ctx, paths, &repo);
                            }
                        }
                        FolderPickTarget::SftpDownloadDest => {
                            self.spawn_sftp_download_to_folder(rt, ctx, path);
                        }
                        FolderPickTarget::ExportOut => self.set_export_folder(&path),
                    }
                }
                ArchiveBgEvent::MapJarPicked(path) => {
                    if let Some(mut repo) = self.map_target(paths) {
                        repo.map_jar_path = Some(path);
                        self.save_repo_map_config(&repo, paths);
                        self.map_view.clear_renderer_error();
                    }
                }
                ArchiveBgEvent::MapPackPicked(path) => {
                    if let Some(mut repo) = self.map_target(paths)
                        && !repo.map_resource_packs.contains(&path)
                    {
                        repo.map_resource_packs.push(path);
                        self.save_repo_map_config(&repo, paths);
                        self.map_view.clear_renderer_error();
                    }
                }
                ArchiveBgEvent::QuickSourcePicked(source) => {
                    self.spawn_add_quick_map(rt, ctx, paths, source, actions);
                }
                ArchiveBgEvent::QuickMapAdded(result) => {
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;

                    match result {
                        Ok(map) => {
                            self.job_progress = 1.0;
                            let msg = format!("Quick map '{}' created.", map.name);
                            self.push_log(&msg);
                            actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                            self.map_view.show_quick_map(paths, map.name);
                            actions.push(ArchiveAction::OpenMap);
                        }
                        Err(err) => {
                            self.push_log(format!("Quick map FAILED: {err}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                        }
                    }
                }
                ArchiveBgEvent::MapIngestProgress(progress) => {
                    let Some(build) = self.map_build.as_mut() else {
                        continue;
                    };
                    let now = Instant::now();
                    build.apply(&progress, now);
                    // Show finished days on the map while the rest is still being built.
                    let due = match progress {
                        IngestProgress::Paused => true,
                        IngestProgress::Day(_) => build
                            .view_refreshed
                            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(3)),
                        _ => false,
                    };
                    if due {
                        build.view_refreshed = Some(now);
                    }
                    let repo_id = build.repo_id.clone();
                    self.job_progress = build.fraction();
                    (self.job_done_items, self.job_total_items) = build.days_on_map();
                    if let IngestProgress::Day(report) = &progress {
                        let what = if report.decoded_chunks == 0 {
                            "unchanged".to_string()
                        } else {
                            format!(
                                "+{} sections in {:.2}s",
                                report.new_sections, report.seconds
                            )
                        };
                        self.push_log(format!(
                            "[claudius] day={} ({}) {what}",
                            report.day, report.snapshot
                        ));
                    }

                    if due
                        && !self.map_view.quick_mode
                        && self.selected_repo_id.as_deref() == Some(repo_id.as_str())
                        && let Some(repo) = self.store.get(&repo_id).cloned()
                    {
                        self.map_view.on_days_added(rt, ctx, paths, &repo);
                    }
                }
                ArchiveBgEvent::MapIngestFinished { repo_id, result } => {
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;
                    self.unzip_active.clear();
                    let planned_total = self.map_build.take().map(|b| b.days_on_map().1);
                    self.pause_flag = None;
                    self.cancel_flag = None;
                    // The snapshot list could not be read while the build held the repository.
                    self.loaded_repo_key = None;

                    match result {
                        Ok(summary) => {
                            self.job_progress = 1.0;
                            let msg = if summary.cancelled {
                                let of = planned_total
                                    .filter(|&t| t > 0)
                                    .map_or_else(String::new, |t| format!(" of {t}"));
                                format!(
                                    "Map build stopped: {}{of} day(s) are on the map. CONTINUE BUILD picks up from here.",
                                    summary.total_days
                                )
                            } else {
                                format!(
                                    "Claudius map ready: +{} day(s), {} total day(s), +{} sections ({}).",
                                    summary.days_added,
                                    summary.total_days,
                                    summary.new_sections,
                                    fmt_bytes(summary.new_section_bytes)
                                )
                            };
                            self.push_log(&msg);
                            actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                            if let Some(repo) = self.store.get(&repo_id).cloned()
                                && self.selected_repo_id.as_deref() == Some(&repo_id)
                                && !self.map_view.quick_mode
                            {
                                self.map_view.on_store_updated(rt, ctx, paths, &repo);
                            }
                        }
                        Err(err) => {
                            self.push_log(format!("Claudius map ingest FAILED: {err}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                        }
                    }
                }
                ArchiveBgEvent::MapSweepProgress { done, total, msg } => {
                    self.job_done_items = done;
                    self.job_total_items = total;
                    let pct = if total == 0 {
                        1.0
                    } else {
                        (done as f32 / total as f32).clamp(0.0, 0.99)
                    };
                    self.job_progress = pct;
                    self.restic_active = Some(("CLAUDIUS SWEEP".into(), pct, msg.clone()));
                    self.push_log(format!("[claudius sweep {done}/{total}] {msg}"));
                }
                ArchiveBgEvent::MapSweepFinished(res) => {
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;
                    self.unzip_active.clear();

                    match res {
                        Ok(drawn) => {
                            self.job_progress = 1.0;
                            let msg = format!("Pre-rendered {drawn} layer thumbnail slab(s).");
                            self.push_log(&msg);
                            actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                            if let Some(repo) = self.map_target(paths) {
                                self.map_view.on_store_updated(rt, ctx, paths, &repo);
                            }
                        }
                        Err(err) => {
                            self.push_log(format!("Claudius sweep FAILED: {err}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                        }
                    }
                }
                ArchiveBgEvent::MapCacheCleared(res) => match res {
                    Ok(freed) => {
                        self.map_view.on_cache_cleared();
                        if let Some(repo) = self.map_target(paths) {
                            self.map_view.refresh_status(rt, ctx, paths, &repo);
                        }
                        let msg =
                            format!("Cleared Claudius tile cache ({} freed).", fmt_bytes(freed));
                        self.push_log(&msg);
                        actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                    }
                    Err(err) => {
                        self.push_log(format!("Clear map cache FAILED: {err}"));
                        actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                    }
                },
                ArchiveBgEvent::SftpConnected {
                    server_id,
                    client,
                    path,
                    entries,
                } => {
                    self.sftp.connecting = false;
                    let host_desc =
                        format!("{}@{}:{}", client.username(), client.host(), client.port());
                    match entries {
                        Ok(list) => {
                            self.sftp
                                .on_connected(server_id, client, path.clone(), Some(list));
                            self.push_log(format!("SFTP connected to {host_desc} at {path}"));
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Mr,
                                format!("Connected to {host_desc}"),
                            ));
                        }
                        Err(err) => {
                            self.sftp.on_connected(server_id, client, path, None);
                            self.push_log(format!("SFTP connected, list error: {err}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Warn, err));
                        }
                    }
                }
                ArchiveBgEvent::SftpHostKeyPrompt(prompt) => {
                    self.sftp.connecting = false;
                    self.sftp.host_key_prompt = Some(prompt);
                }
                ArchiveBgEvent::SftpDirLoaded { path, result } => {
                    self.sftp.loading_dir = false;
                    match result {
                        Ok(list) => {
                            self.sftp.on_dir_loaded(path, list);
                        }
                        Err(err) => {
                            self.push_log(format!("SFTP list failed: {err}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Warn, err));
                        }
                    }
                }
                ArchiveBgEvent::SftpTreeDirLoaded { path, result } => {
                    let err_opt = result.as_ref().err().cloned();
                    self.sftp.on_tree_dir_loaded(path, result);
                    if let Some(err) = err_opt {
                        self.push_log(format!("SFTP tree list failed: {err}"));
                    }
                }
                ArchiveBgEvent::SftpKeyFilePicked(path) => {
                    self.sftp.form_key_path = path.display().to_string();
                }
                ArchiveBgEvent::SftpDownloadProgress(sev) => {
                    self.handle_sftp_progress(sev);
                }
                ArchiveBgEvent::SftpDownloadFinished { dest_dir, result } => {
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;
                    self.unzip_active.clear();

                    match result {
                        Ok(count) => {
                            self.job_progress = 1.0;
                            let msg = format!(
                                "SFTP downloaded {count} item(s) to {}",
                                dest_dir.display()
                            );
                            self.push_log(&msg);
                            actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                        }
                        Err(err) => {
                            self.push_log(format!("SFTP download ended: {err}"));
                            actions.push(ArchiveAction::Toast(ToastTone::Warn, err));
                        }
                    }
                }
                ArchiveBgEvent::SftpError(err) => {
                    self.sftp.connecting = false;
                    self.sftp.loading_dir = false;
                    self.push_log(format!("SFTP ERROR: {err}"));
                    actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                }
                ArchiveBgEvent::ExportArea(found) => self.on_export_area(found, actions),
                ArchiveBgEvent::ExportEstimate(result) => self.on_export_estimate(result),
                ArchiveBgEvent::ExportProgress(p) => self.on_export_progress(p),
                ArchiveBgEvent::ExportFinished(result) => {
                    self.on_export_finished(result, actions);
                }
                ArchiveBgEvent::OpError(err) => {
                    self.installing_tool = None;
                    self.gdrive_busy = false;
                    self.modal_busy = false;
                    self.job_running = false;
                    self.job_paused = false;
                    self.restic_active = None;
                    self.unzip_active.clear();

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
                                let base = self.job_done_items as f32 / self.job_total_items as f32;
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
                    ArchiveProgressEvent::ItemFailed {
                        index,
                        total,
                        label,
                        error,
                    } => {
                        // The queue goes on, so the job and a planned upload do as well.
                        self.unzip_active.remove(&label);
                        self.job_failed_items += 1;
                        self.job_done_items = self.job_done_items.max(index);
                        self.job_total_items = total;
                        self.push_log(format!("[{index}/{total}] {label} FAILED: {error}"));
                    }
                    ArchiveProgressEvent::SyncProgress { line } => {
                        self.job_label = format!("GDrive: {line}");
                        self.restic_active = Some(("RCLONE SYNC".to_string(), 0.5, line));
                    }
                    ArchiveProgressEvent::Paused(p) => {
                        self.job_paused = p;
                    }
                    ArchiveProgressEvent::Log(msg) => {
                        self.push_log(msg);
                    }
                    ArchiveProgressEvent::MapDayAdded { .. } => {
                        if let Some(target) = self.map_target(paths) {
                            self.map_view.on_days_added(rt, ctx, paths, &target);
                        }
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
                        let mut msg = if cancelled {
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
                        let failed = std::mem::take(&mut self.job_failed_items);
                        if failed > 0 {
                            msg.push_str(&format!(" {failed} item(s) FAILED, see the log."));
                            actions.push(ArchiveAction::Toast(ToastTone::Danger, msg.clone()));
                        }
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
                            if let Some(target) = self.map_target(paths) {
                                self.map_view.on_days_added(rt, ctx, paths, &target);
                            }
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

                        if failed == 0 {
                            actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                        }
                    }
                    ArchiveProgressEvent::SyncCompleted { cancelled } => {
                        self.job_running = false;
                        self.job_paused = false;
                        self.job_progress = 1.0;
                        self.restic_active = None;
                        self.unzip_active.clear();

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

                        self.last_rebuild_outputs = output_paths;
                        let msg = format!("Rebuilt {rebuilt} snapshot(s) successfully.");
                        self.push_log(msg.clone());
                        actions.push(ArchiveAction::Toast(ToastTone::Mr, msg));
                    }
                    ArchiveProgressEvent::Error(err) => {
                        self.job_failed_items = 0;
                        self.upload_pending_after_job = false;
                        self.job_running = false;
                        self.job_paused = false;
                        self.restic_active = None;
                        self.unzip_active.clear();

                        self.push_log(format!("ERROR: {err}"));
                        actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                    }
                },
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, app: &AppCtx<'_>) -> Vec<ArchiveAction> {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;

        let mut actions = Vec::new();

        self.prepare(ctx, app);

        // 1. Top Repository & Tool Bar
        self.ui_repo_header(ui, ctx, palette, rt, paths, &mut actions);
        ui.add_space(6.0);

        if self.active_repo().is_none() {
            self.ui_empty_state(ui, palette);
            ui.add_space(6.0);
            if theme::term_button(ui, palette, "QUICK MAPS", ButtonTone::Focus)
                .on_hover_text("Map a world folder or .zip without an archive repository")
                .clicked()
            {
                self.map_view.quick_mode = true;
                actions.push(ArchiveAction::OpenMap);
            }
        } else {
            self.ui_sub_tabs(ui, app, &mut actions);
        }

        self.ui_modals(ctx, app, &mut actions);

        actions
    }

    /// The Map page: the map of an archive or a quick map, with region selection and export.
    pub fn ui_map_page(&mut self, ui: &mut egui::Ui, app: &AppCtx<'_>) -> Vec<ArchiveAction> {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;

        let mut actions = Vec::new();
        self.prepare(ctx, app);

        self.ui_map_header(ui, palette);
        ui.add_space(6.0);
        if self.job_running {
            ui.label(
                RichText::new(&self.job_label)
                    .monospace()
                    .size(11.0)
                    .color(palette.focus),
            );
            ui.add_space(4.0);
        }
        self.ui_last_export(ui, palette);

        if self.active_repo().is_none() && !self.map_view.quick_mode {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("No world archive is set up yet. Add one under Archives, or map a single world.")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_dim),
                );
                if theme::term_button(ui, palette, "QUICK MAPS", ButtonTone::Focus).clicked() {
                    self.map_view.quick_mode = true;
                }
            });
        } else {
            if let Some(build) = &self.map_build {
                egui::CollapsingHeader::new("Map build regions").show(ui, |ui| {
                    build.draw_regions(ui, palette);
                });
            }
            self.ui_map_view_tab(ui, app, &mut actions);
        }

        self.ui_export_dialog(ctx, app, &mut actions);
        self.ui_modals(ctx, app, &mut actions);

        actions
    }

    /// Which map the page shows.
    fn ui_map_header(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("WORLD MAP")
                        .monospace()
                        .size(14.0)
                        .strong()
                        .color(palette.ink),
                );
                if !self.map_view.quick_mode && !self.store.repos.is_empty() {
                    ui.add_space(12.0);
                    self.ui_repo_picker(ui);
                }
            });
        });
    }

    fn ui_repo_picker(&mut self, ui: &mut egui::Ui) {
        let active_id = self.selected_repo_id.clone().unwrap_or_default();
        let active_name = self
            .active_repo()
            .map(|r| r.name.clone())
            .unwrap_or_else(|| "<select>".into());
        ui.add_enabled_ui(!self.job_running, |ui| {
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
                            self.map_view.invalidate_for_repo(Some(&repo.id));
                            self.map_view.quick_mode = false;
                        }
                    }
                });
        });
    }

    /// Tool health, the snapshots of the selected archive and the default folders.
    fn prepare(&mut self, ctx: &egui::Context, app: &AppCtx<'_>) {
        let rt = app.rt;
        let paths = app.paths;
        let profiles = app.profiles;

        if !self.tool_health_requested {
            self.tool_health_requested = true;
            self.spawn_refresh_tool_health(rt, ctx, paths);
        }

        if let Some(repo) = self.active_repo().cloned() {
            let desired_source = if self.snapshot_source == RepoSource::Local && !repo.has_local() {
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
    }

    fn ui_sub_tabs(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;
        ui.horizontal(|ui| {
            if theme::term_tab(
                ui,
                palette,
                "Import",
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
                &format!("Snapshots ({})", self.snapshots.len()),
                self.sub_tab == ArchiveSubTab::SnapshotsRebuild,
            )
            .clicked()
            {
                self.sub_tab = ArchiveSubTab::SnapshotsRebuild;
            }
            ui.add_space(12.0);
            if theme::term_tab(ui, palette, "SFTP", self.sub_tab == ArchiveSubTab::Sftp).clicked() {
                self.sub_tab = ArchiveSubTab::Sftp;
            }
            ui.add_space(12.0);
            if theme::term_tab(
                ui,
                palette,
                &format!("Logs ({})", self.job_logs.len()),
                self.sub_tab == ArchiveSubTab::Console,
            )
            .clicked()
            {
                self.sub_tab = ArchiveSubTab::Console;
            }
        });
        theme::term_divider(ui, palette);
        ui.add_space(4.0);

        match self.sub_tab {
            ArchiveSubTab::ImportDedup => {
                self.ui_import_dedup_tab(ui, ctx, palette, rt, paths, actions);
            }
            ArchiveSubTab::SnapshotsRebuild => {
                self.ui_snapshots_rebuild_tab(ui, app, actions);
            }
            ArchiveSubTab::Sftp => {
                self.ui_sftp_tab(ui, ctx, palette, rt, paths, actions);
            }
            ArchiveSubTab::Console => {
                self.ui_full_console_tab(ui, ctx, palette, actions);
            }
        }
    }

    fn ui_modals(
        &mut self,
        ctx: &egui::Context,
        app: &AppCtx<'_>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;
        if self.show_new_repo_modal {
            self.ui_repo_modal(ctx, palette, rt, paths, actions);
        }
        if self.show_import_modal {
            self.ui_import_existing_modal(ctx, palette, rt, paths, actions);
        }
        if self.show_gdrive_modal {
            self.ui_connect_gdrive_modal(ctx, palette, rt, paths, actions);
        }
        self.ui_sftp_modals(ctx, palette, rt, paths, actions);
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
                    if self.active_repo().is_some()
                        && theme::term_button(ui, palette, "EXPORT", ButtonTone::Cta)
                            .on_hover_text(
                                "Timelapse video and offline web view of this archive's map",
                            )
                            .clicked()
                    {
                        self.map_view.quick_mode = false;
                        self.export_requested = true;
                        actions.push(ArchiveAction::OpenMap);
                    }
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

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("ACTIVE REPO:")
                            .monospace()
                            .size(11.5)
                            .color(palette.ink_muted),
                    );
                    self.ui_repo_picker(ui);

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

                        let is_favorite = self.store.favorite_repo_id.as_deref() == Some(&repo.id);
                        if theme::term_button(ui, palette, if is_favorite { "★" } else { "☆" }, ButtonTone::Focus)
                            .on_hover_text(if is_favorite { "Clear startup favorite" } else { "Open this repository on startup" })
                            .clicked()
                        {
                            let previous = self.store.favorite_repo_id.take();
                            self.store.favorite_repo_id = (!is_favorite).then(|| repo.id.clone());
                            if let Err(error) = self.store.save(&paths.archives_file()) {
                                self.store.favorite_repo_id = previous;
                                actions.push(ArchiveAction::Toast(ToastTone::Danger, error.to_string()));
                            }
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
                        ui.menu_button(
                            RichText::new("ACTIONS ▾")
                                .monospace()
                                .size(11.5)
                                .color(palette.ink),
                            |ui| {
                        if theme::term_button(ui, palette, "VERIFY", ButtonTone::Secondary)
                            .clicked()
                            && !self.job_running
                        {
                            ui.close_menu();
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
                                ui.close_menu();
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
                                ui.close_menu();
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
                            ui.close_menu();
                            self.spawn_sync_gdrive(rt, ctx, paths, repo.clone());
                        }
                        if theme::term_button(ui, palette, "EDIT", ButtonTone::Subtle).clicked() {
                            ui.close_menu();
                            self.open_edit_repo_modal(&repo);
                        }
                        if theme::term_button(ui, palette, "UNLINK", ButtonTone::Danger)
                            .on_hover_text(
                                "Removes this repo from ModsUndBots config only. Never deletes files on disk.",
                            )
                            .clicked()
                        {
                            ui.close_menu();
                            self.store.remove(&repo.id);
                            let _ = self.store.save(&paths.archives_file());
                            self.selected_repo_id = self.store.startup_repo().map(|r| r.id.clone());
                            self.map_view
                                .invalidate_for_repo(self.selected_repo_id.as_deref());
                            self.loaded_repo_key = None;
                            self.snapshots.clear();
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                format!("Unlinked '{}' (disk files untouched)", repo.name),
                            ));
                        }
                        });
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
                let arrow = if self.console_drawer_open {
                    "▼"
                } else {
                    "▲"
                };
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
                    if theme::icon_button(ui, theme::ToolbarIcon::Trash, "Clear archive log", false)
                        .clicked()
                    {
                        self.job_logs.clear();
                    }
                    if theme::icon_button(ui, theme::ToolbarIcon::Copy, "Copy archive log", false)
                        .clicked()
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
                    if theme::icon_button(ui, theme::ToolbarIcon::Trash, "Clear archive log", false)
                        .clicked()
                    {
                        self.job_logs.clear();
                    }
                    if theme::icon_button(ui, theme::ToolbarIcon::Copy, "Copy archive log", false)
                        .clicked()
                    {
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
        let parts: Vec<&str> = raw
            .split(['-', '.', ','])
            .filter(|s| !s.is_empty())
            .collect();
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
                    && let Some(n) = mub_archive::parse_day_number(tag)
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
        self.form_map_auto_ingest = true;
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
        self.form_map_auto_ingest = repo.map_auto_ingest;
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
        labels: (&str, &str),
        pw: &mut String,
        pw_confirm: &mut String,
        show: &mut bool,
        width: f32,
    ) -> bool {
        let (label, confirm_label) = labels;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_item_does_not_end_the_job() {
        let root = std::env::temp_dir().join(format!("mub_gui_item_{}", std::process::id()));
        let paths = AppPaths::from_root(root.clone());
        let rt = Arc::new(tokio::runtime::Runtime::new().unwrap());
        let ctx = egui::Context::default();
        let mut view = ArchiveViewState::new(&paths);
        view.job_running = true;
        view.upload_pending_after_job = true;

        let send = |view: &ArchiveViewState, ev| {
            let _ = view.tx.send(ArchiveBgEvent::Progress(ev));
        };
        send(
            &view,
            ArchiveProgressEvent::ItemFailed {
                index: 1,
                total: 2,
                label: "Day_01".into(),
                error: "locked".into(),
            },
        );
        let mut actions = Vec::new();
        view.drain_events(&rt, &ctx, &paths, &mut actions);
        assert!(actions.is_empty());
        assert!(view.job_running && view.upload_pending_after_job);

        send(
            &view,
            ArchiveProgressEvent::Completed {
                processed: 1,
                total_raw: 0,
                total_packed_added: 0,
                cancelled: false,
            },
        );
        view.drain_events(&rt, &ctx, &paths, &mut actions);
        assert!(!view.job_running);
        assert!(matches!(
            &actions[..],
            [ArchiveAction::Toast(ToastTone::Danger, msg)] if msg.contains("1 item(s) FAILED")
        ));
        let _ = std::fs::remove_dir_all(&root);
    }
}
