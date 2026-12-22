pub mod actions;
pub mod bg;
pub mod chrome;
mod fleet;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Color32};
use mub_core::manhattan_engine::ManhattanManager;
use mub_core::{
    Account, AccountRole, AccountStore, AppPaths, BotCollectionStore, ContentKind,
    DeviceCodeResponse, FleetUpdateReport, InstalledUpdateResult, InstanceManager, InstanceState,
    InstanceStatus, JavaInstallation, LauncherSettings, ModpackImportResult, ProfileKind,
    ProfileStore, ReplayWorkspaceScan, SpliceProgress, SpliceResult, SplicedReplayRecord,
    UpdateCheckResult, check_for_updates, cleanup_old_update_files, detect_java_installations,
    list_installed_content, load_or_recover, scan_replay_workspace,
};
use tokio::sync::mpsc;

use crate::views::archive::ArchiveViewState;
use crate::views::discover::ModsViewState;
use crate::views::instance_detail::{InstanceDetailState, InstanceSubTab};
use crate::views::manhattan::ManhattanViewState;
use crate::views::replays::ReplaysViewState;
use crate::views::servers::ServersView;
use crate::views::wall::WallState;
use crate::widgets::theme::{self, Palette, ThemePreset};
use crate::widgets::version_picker::{LoaderChoice, VersionPickerCache};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Focus,
    Mr,
    Cf,
    Bot,
    Player,
    Warn,
    Meta,
    Danger,
}

impl ToastTone {
    pub fn color(self, p: &Palette) -> Color32 {
        match self {
            ToastTone::Focus => p.focus,
            ToastTone::Mr => p.mr,
            ToastTone::Cf => p.cf,
            ToastTone::Bot => p.bot,
            ToastTone::Player => p.player,
            ToastTone::Warn => p.warn,
            ToastTone::Meta => p.meta,
            ToastTone::Danger => p.danger,
        }
    }

    pub fn is_sticky(self) -> bool {
        matches!(self, ToastTone::Danger)
    }
}

pub struct ToastItem {
    pub id: u64,
    pub tone: ToastTone,
    pub message: String,
    pub created_at: Instant,
    pub sticky: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Instances,
    InstanceDetail,
    Collections,
    Discover,
    Accounts,
    Wall,
    Replays,
    Archives,
    Manhattan,
    Servers,
    Config,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileFilter {
    All,
    Players,
    Bots,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CfKeyStatus {
    Unset,
    Untested,
    Testing,
    Valid,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AppTask {
    PackImport,
    ProfileCheck,
    FleetUpdate,
    AppUpdate,
}

pub enum BgEvent {
    DeviceCodeReady(DeviceCodeResponse, AccountRole),
    AccountAdded(Account),
    AccountRefreshed(Account),
    StatusSnapshot(Vec<InstanceStatus>),
    PackImported(ModpackImportResult),
    PackImportFailed(ToastTone, String),
    ProfileUpdatesChecked(HashMap<String, usize>),
    ProfileUpdatesFailed(String),
    FleetUpdateProgress {
        current: usize,
        total: usize,
        stage: String,
        detail: String,
    },
    FleetUpdateFinished(Result<FleetUpdateReport, String>),
    CfKeyTested(Result<bool, String>),
    AppUpdateChecked {
        silent: bool,
        res: Result<UpdateCheckResult, String>,
    },
    AppUpdateInstalled(Result<InstalledUpdateResult, String>),
    ManhattanViewerInstalled(Result<(), String>),
    JavasDetected(Vec<JavaInstallation>),
    ReplaysScanned(Result<ReplayWorkspaceScan, String>),
    ReplaySpliceProgress(SpliceProgress),
    ReplaySpliceFinished(
        Result<
            (
                SpliceResult,
                SplicedReplayRecord,
                Option<std::path::PathBuf>,
            ),
            String,
        >,
    ),
    ReplayRecovered(Result<String, String>),
    TaskProgress(Option<(f32, String)>),
    Toast(ToastTone, String),
}

/// Shared read/borrow bundle passed into extracted view modules to avoid long argument lists.
pub struct AppCtx<'a> {
    pub rt: &'a Arc<tokio::runtime::Runtime>,
    pub paths: &'a AppPaths,
    pub palette: &'a Palette,
    pub settings: &'a LauncherSettings,
    pub accounts: &'a AccountStore,
    pub profiles: &'a ProfileStore,
    pub statuses: &'a HashMap<String, InstanceStatus>,
    pub detected_javas: &'a [JavaInstallation],
    pub version_cache: &'a mut VersionPickerCache,
}

/// Which stores hold what is really in their file. One that could not be read must not be saved,
/// or the placeholder in memory would replace the user's data.
#[derive(Debug, Clone, Copy)]
pub struct CanSave {
    pub settings: bool,
    pub accounts: bool,
    pub profiles: bool,
    pub collections: bool,
}

pub struct MubApp {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub paths: AppPaths,
    pub settings: LauncherSettings,
    pub accounts: AccountStore,
    pub profiles: ProfileStore,
    pub collections: BotCollectionStore,
    pub manager: InstanceManager,

    // External-change sync (e.g. from MCP server or CLI)
    pub last_store_check: Instant,
    pub accounts_mtime: Option<SystemTime>,
    pub profiles_mtime: Option<SystemTime>,
    pub collections_mtime: Option<SystemTime>,
    pub settings_mtime: Option<SystemTime>,
    pub can_save: CanSave,

    // Bot Collections UI state
    pub show_new_collection: bool,
    pub new_col_name: String,
    pub new_col_desc: String,
    pub new_col_stagger: String,
    pub new_col_include_all_bots: bool,
    pub editing_collection_id: Option<String>,
    pub edit_col_name: String,
    pub edit_col_desc: String,
    pub edit_col_stagger: String,

    pub theme_preset: ThemePreset,
    pub active_view: ActiveView,
    pub target_profile_id: Option<String>,
    pub profile_filter: ProfileFilter,
    pub search_query: String,
    pub selected_profiles: HashSet<String>,
    pub mod_count_cache: HashMap<String, usize>,

    // Bulk Edit & Clone-with-Content state on Instances tab
    pub show_bulk_edit: bool,
    pub bulk_clone_with_content: bool,
    pub bulk_group: String,
    pub bulk_mem_min: u32,
    pub bulk_mem_max: u32,
    pub bulk_quick_connect: String,
    pub bulk_mc_version: String,
    pub bulk_show_snapshots: bool,
    pub bulk_mc_search: String,
    pub bulk_loader_choice: LoaderChoice,
    pub bulk_loader_ver: String,

    // Live statuses + playtime tracking
    pub statuses: HashMap<String, InstanceStatus>,
    pub running_sessions: HashSet<String>,
    pub profile_update_counts: HashMap<String, usize>,
    pub checking_all_updates: bool,
    pub fleet_updating: bool,

    // Toast queue & background progress
    pub toasts: VecDeque<ToastItem>,
    pub next_toast_id: u64,
    pub tasks: std::collections::BTreeMap<AppTask, (f32, String)>,
    pub instance_task: Option<(f32, String)>,
    pub discover_task: Option<(f32, String)>,

    // Command Palette overlay (Ctrl+K)
    pub show_cmd_palette: bool,
    pub cmd_query: String,

    // Shared Mojang & Loader live picker cache
    pub version_cache: VersionPickerCache,

    // Inline New Profile drawer
    pub show_new_profile: bool,
    pub new_prof_name: String,
    pub new_prof_kind: ProfileKind,
    pub new_prof_group: String,
    pub new_prof_mc_version: String,
    pub new_prof_show_snapshots: bool,
    pub new_prof_mc_search: String,
    pub new_prof_loader_choice: LoaderChoice,
    pub new_prof_loader_ver: String,
    pub new_prof_account_id: Option<String>,
    pub new_prof_server: String,
    pub new_prof_ram_max: u32,

    // Inline Import Pack drawer
    pub show_import_pack: bool,
    pub import_pack_path: String,
    pub import_pack_name: String,
    pub import_pack_kind: ProfileKind,
    pub importing_pack: bool,

    // Extracted views
    pub instance_detail: InstanceDetailState,
    pub mods_view: ModsViewState,
    pub wall: WallState,
    pub replays: ReplaysViewState,
    pub archive: ArchiveViewState,
    pub manhattan_mgr: ManhattanManager,
    pub viewers: mub_core::viewer::Viewers,
    pub manhattan_view: ManhattanViewState,
    pub servers_view: ServersView,

    // Accounts state
    pub new_offline_name: String,
    pub new_offline_role: AccountRole,
    pub fleet_import_server: String,
    pub pending_device_code: Option<(DeviceCodeResponse, AccountRole)>,
    pub pending_live_auth: Option<AccountRole>,
    pub live_auth_code_input: String,
    pub confirm_delete_account: Option<String>,

    // Replays auto-splice tracking
    pub last_replay_scan: Instant,
    pub auto_spliced_sessions: HashSet<String>,

    // Console state
    pub window_state: crate::widgets::window_state::WindowState,

    // Config & Self-update state
    pub show_cf_key: bool,
    pub cf_key_status: CfKeyStatus,
    pub show_gh_token: bool,
    pub app_update_check: Option<UpdateCheckResult>,
    pub app_update_error: Option<String>,
    pub installing_manhattan_viewer: bool,
    pub manhattan_viewer_install_error: Option<String>,
    pub checking_app_update: bool,
    pub installing_app_update: bool,
    pub app_update_installed: Option<InstalledUpdateResult>,
    pub show_restart_confirm: bool,
    pub detected_javas: Vec<JavaInstallation>,
    pub detecting_javas: bool,

    pub tx: mpsc::UnboundedSender<BgEvent>,
    pub rx: mpsc::UnboundedReceiver<BgEvent>,
}

impl MubApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let rt = Arc::new(tokio::runtime::Runtime::new().expect("Failed to create Tokio runtime"));
        let paths = AppPaths::default_root().expect("Failed to resolve app data dir");
        let _ = paths.ensure_dirs();
        cleanup_old_update_files();

        let settings = load_or_recover::<LauncherSettings>(&paths.settings_file());
        let accounts = load_or_recover::<AccountStore>(&paths.accounts_file());
        let profiles = load_or_recover::<ProfileStore>(&paths.profiles_file());
        let collections = load_or_recover::<BotCollectionStore>(&paths.collections_file());
        let can_save = CanSave {
            settings: settings.can_save,
            accounts: accounts.can_save,
            profiles: profiles.can_save,
            collections: collections.can_save,
        };
        let load_problems = [
            settings.problem,
            accounts.problem,
            profiles.problem,
            collections.problem,
        ];
        let (settings, accounts) = (settings.value, accounts.value);
        let (profiles, collections) = (profiles.value, collections.value);

        let accounts_mtime = file_mtime(&paths.accounts_file());
        let profiles_mtime = file_mtime(&paths.profiles_file());
        let collections_mtime = file_mtime(&paths.collections_file());
        let settings_mtime = file_mtime(&paths.settings_file());

        let theme_preset = ThemePreset::from_id(&settings.theme_palette);
        theme::apply_appearance(&cc.egui_ctx, theme_preset, &settings);

        let first_profile_id = profiles.profiles.first().map(|p| p.id.clone());
        let manager = InstanceManager::new();
        let (tx, rx) = mpsc::unbounded_channel();
        for problem in load_problems.into_iter().flatten() {
            let _ = tx.send(BgEvent::Toast(ToastTone::Danger, problem));
        }

        // Adaptive status poller: 350ms when active, 1500ms when completely idle.
        let mgr_clone = manager.clone();
        let tx_clone = tx.clone();
        let ctx_clone = cc.egui_ctx.clone();
        rt.spawn(async move {
            let mut prev_active = false;
            let mut prev_sig: Vec<(String, u8, usize)> = Vec::new();
            loop {
                let delay_ms = if prev_active { 350 } else { 1500 };
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let list = mgr_clone.list_statuses().await;
                let any_active = list.iter().any(|s| s.state.is_active());
                let sig: Vec<(String, u8, usize)> = list
                    .iter()
                    .map(|s| {
                        let code = match s.state {
                            InstanceState::Preparing => 1,
                            InstanceState::Running => 2,
                            InstanceState::Restarting { .. } => 3,
                            InstanceState::Stopped { .. } => 4,
                            InstanceState::Failed { .. } => 5,
                        };
                        (s.profile_id.clone(), code, s.logs.len())
                    })
                    .collect();
                let changed = any_active || prev_active || sig != prev_sig;
                prev_active = any_active;
                prev_sig = sig;
                if tx_clone.send(BgEvent::StatusSnapshot(list)).is_err() {
                    break;
                }
                if changed {
                    ctx_clone.request_repaint();
                }
            }
        });

        // Re-attach to games started externally (CLI/MCP or previous session).
        let mgr_adopt = manager.clone();
        let paths_adopt = paths.clone();
        let tx_adopt = tx.clone();
        let ctx_adopt = cc.egui_ctx.clone();
        rt.spawn(async move {
            let mut first = true;
            loop {
                let n = mgr_adopt.adopt_running(&paths_adopt).await;
                if n > 0 {
                    let msg = if first {
                        format!("Re-attached to {n} running instance(s)")
                    } else {
                        format!("Picked up {n} instance(s) started outside the GUI")
                    };
                    let _ = tx_adopt.send(BgEvent::Toast(ToastTone::Bot, msg));
                    ctx_adopt.request_repaint();
                }
                first = false;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        // Initial background Java detection.
        let tx_java = tx.clone();
        let ctx_java = cc.egui_ctx.clone();
        rt.spawn(async move {
            let javas = tokio::task::spawn_blocking(detect_java_installations)
                .await
                .unwrap_or_default();
            let _ = tx_java.send(BgEvent::JavasDetected(javas));
            ctx_java.request_repaint();
        });

        let cf_key_status = if settings.effective_curseforge_api_key().is_some() {
            CfKeyStatus::Untested
        } else {
            CfKeyStatus::Unset
        };

        // Optional silent startup update check.
        if settings.check_updates_on_startup {
            let tx_upd = tx.clone();
            let ctx_upd = cc.egui_ctx.clone();
            let gh_tok = settings.effective_github_update_token();
            rt.spawn(async move {
                let res = check_for_updates(gh_tok.as_deref())
                    .await
                    .map_err(|e| e.to_string());
                let _ = tx_upd.send(BgEvent::AppUpdateChecked { silent: true, res });
                ctx_upd.request_repaint();
            });
        }

        // Initial background replay scan.
        let paths_rep = paths.clone();
        let profs_rep = profiles.profiles.clone();
        let tx_rep = tx.clone();
        let ctx_rep = cc.egui_ctx.clone();
        rt.spawn(async move {
            let res =
                tokio::task::spawn_blocking(move || scan_replay_workspace(&paths_rep, &profs_rep))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = tx_rep.send(BgEvent::ReplaysScanned(res));
            ctx_rep.request_repaint();
        });

        let mut archive = ArchiveViewState::new(&paths);
        archive.warm_default_repo(&rt, &cc.egui_ctx, &paths);
        let wall = WallState::new(&cc.egui_ctx, paths.clone());
        let manhattan_mgr = ManhattanManager::new();
        let manhattan_view = ManhattanViewState::load(&paths);
        let servers_view = ServersView::load(&paths);

        let window_state = crate::widgets::window_state::WindowState::load(&paths);
        Self {
            rt,
            paths,
            settings,
            accounts,
            profiles,
            collections,
            manager,
            last_store_check: Instant::now(),
            accounts_mtime,
            profiles_mtime,
            collections_mtime,
            settings_mtime,
            can_save,
            show_new_collection: false,
            new_col_name: String::new(),
            new_col_desc: String::new(),
            new_col_stagger: String::new(),
            new_col_include_all_bots: true,
            editing_collection_id: None,
            edit_col_name: String::new(),
            edit_col_desc: String::new(),
            edit_col_stagger: String::new(),
            theme_preset,
            active_view: match std::env::var("MUB_START_VIEW").as_deref() {
                Ok("wall") => ActiveView::Wall,
                Ok("replays") => ActiveView::Replays,
                Ok("archives") => ActiveView::Archives,
                Ok("manhattan") => ActiveView::Manhattan,
                Ok("servers") => ActiveView::Servers,
                _ => ActiveView::Instances,
            },
            target_profile_id: first_profile_id.clone(),
            profile_filter: ProfileFilter::All,
            search_query: String::new(),
            selected_profiles: HashSet::new(),
            mod_count_cache: HashMap::new(),
            show_bulk_edit: false,
            bulk_clone_with_content: true,
            bulk_group: String::new(),
            bulk_mem_min: 512,
            bulk_mem_max: 1024,
            bulk_quick_connect: String::new(),
            bulk_mc_version: "1.21.4".to_string(),
            bulk_show_snapshots: false,
            bulk_mc_search: String::new(),
            bulk_loader_choice: LoaderChoice::Fabric,
            bulk_loader_ver: String::new(),
            statuses: HashMap::new(),
            running_sessions: HashSet::new(),
            profile_update_counts: HashMap::new(),
            checking_all_updates: false,
            fleet_updating: false,
            toasts: VecDeque::new(),
            next_toast_id: 1,
            tasks: Default::default(),
            instance_task: None,
            discover_task: None,
            show_cmd_palette: false,
            cmd_query: String::new(),
            version_cache: VersionPickerCache::new(),
            show_new_profile: false,
            new_prof_name: String::new(),
            new_prof_kind: ProfileKind::Bot,
            new_prof_group: String::new(),
            new_prof_mc_version: "1.21.4".to_string(),
            new_prof_show_snapshots: false,
            new_prof_mc_search: String::new(),
            new_prof_loader_choice: LoaderChoice::Fabric,
            new_prof_loader_ver: String::new(),
            new_prof_account_id: None,
            new_prof_server: String::new(),
            new_prof_ram_max: 1024,
            show_import_pack: false,
            import_pack_path: String::new(),
            import_pack_name: String::new(),
            import_pack_kind: ProfileKind::Player,
            importing_pack: false,
            instance_detail: InstanceDetailState::new(first_profile_id.clone().unwrap_or_default()),
            mods_view: ModsViewState::new(first_profile_id.clone()),
            wall,
            replays: ReplaysViewState::new(),
            archive,
            manhattan_mgr,
            viewers: Default::default(),
            manhattan_view,
            servers_view,
            new_offline_name: String::new(),
            new_offline_role: AccountRole::Bot,
            fleet_import_server: String::new(),
            pending_device_code: None,
            pending_live_auth: None,
            live_auth_code_input: String::new(),
            confirm_delete_account: None,
            last_replay_scan: Instant::now(),
            auto_spliced_sessions: HashSet::new(),
            window_state,
            show_cf_key: false,
            cf_key_status,
            show_gh_token: false,
            app_update_check: None,
            app_update_error: None,
            installing_manhattan_viewer: false,
            manhattan_viewer_install_error: None,
            checking_app_update: false,
            installing_app_update: false,
            app_update_installed: None,
            show_restart_confirm: false,
            detected_javas: Vec::new(),
            detecting_javas: true,
            tx,
            rx,
        }
    }

    /// Apply a change to the accounts file and take over the result. The file is re-read under a
    /// lock, so logins refreshed meanwhile by auto-restart, the CLI or MCP are kept.
    pub fn update_accounts(&mut self, change: impl Fn(&mut AccountStore)) {
        let p = self.paths.accounts_file();
        let result = AccountStore::update(&p, &change).map(|(store, ())| store);
        self.adopt_accounts(result, change);
    }

    pub fn save_refreshed_account(&mut self, acc: Account) {
        let result = AccountStore::save_refreshed(&self.paths.accounts_file(), &acc);
        self.adopt_accounts(result, |store| store.upsert(acc.clone()));
    }

    fn adopt_accounts(
        &mut self,
        result: mub_core::Result<AccountStore>,
        change: impl Fn(&mut AccountStore),
    ) {
        match result {
            Ok(store) => {
                self.accounts = store;
                self.accounts_mtime = file_mtime(&self.paths.accounts_file());
                self.can_save.accounts = true;
            }
            Err(e) => {
                // Keep it for this session at least.
                change(&mut self.accounts);
                self.report_save_error("accounts", &e.to_string());
            }
        }
    }

    pub fn save_profiles(&mut self) {
        let p = self.paths.profiles_file();
        match guarded_save(self.can_save.profiles, || self.profiles.save(&p)) {
            Ok(()) => self.profiles_mtime = file_mtime(&p),
            Err(e) => self.report_save_error("profiles", &e),
        }
    }

    pub fn save_collections(&mut self) {
        let p = self.paths.collections_file();
        match guarded_save(self.can_save.collections, || self.collections.save(&p)) {
            Ok(()) => self.collections_mtime = file_mtime(&p),
            Err(e) => self.report_save_error("collections", &e),
        }
    }

    pub fn try_save_settings(&mut self) -> Result<(), String> {
        let p = self.paths.settings_file();
        guarded_save(self.can_save.settings, || self.settings.save(&p))?;
        self.settings_mtime = file_mtime(&p);
        Ok(())
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = self.try_save_settings() {
            self.report_save_error("settings", &e);
        }
    }

    fn report_save_error(&mut self, what: &str, error: &str) {
        let message = format!("Could not save {what}: {error}");
        if !self.toasts.iter().any(|t| t.message == message) {
            self.push_toast(ToastTone::Danger, message);
        }
    }

    pub fn cached_mod_count(&mut self, profile_id: &str) -> usize {
        if let Some(&n) = self.mod_count_cache.get(profile_id) {
            return n;
        }
        let n = list_installed_content(&self.paths, profile_id, ContentKind::Mod)
            .map(|v| v.len())
            .unwrap_or(0);
        self.mod_count_cache.insert(profile_id.to_string(), n);
        n
    }

    pub fn push_toast(&mut self, tone: ToastTone, message: impl Into<String>) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        self.toasts.push_back(ToastItem {
            id,
            tone,
            message: message.into(),
            created_at: Instant::now(),
            sticky: tone.is_sticky(),
        });
        while self.toasts.len() > 8 {
            self.toasts.pop_front();
        }
    }

    pub fn prune_expired_toasts(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.toasts
            .retain(|t| t.sticky || now.duration_since(t.created_at) < Duration::from_secs(6));
        if self.toasts.iter().any(|t| !t.sticky) {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    pub fn set_theme_preset(&mut self, ctx: &egui::Context, preset: ThemePreset) {
        self.theme_preset = preset;
        theme::apply_appearance(ctx, preset, &self.settings);
        self.settings.theme_palette = preset.id().to_string();
        if let Err(e) = self.try_save_settings() {
            self.push_toast(
                ToastTone::Danger,
                format!("Failed to save theme to settings.json: {e}"),
            );
        } else {
            self.push_toast(
                ToastTone::Focus,
                format!("Palette switched -> {}", preset.name()),
            );
        }
    }

    pub fn open_instance_detail(&mut self, profile_id: &str) {
        self.target_profile_id = Some(profile_id.to_string());
        if let Some(p) = self.profiles.get(profile_id).cloned() {
            self.instance_detail.open_profile(&p, &self.paths);
        } else {
            self.instance_detail.profile_id = profile_id.to_string();
        }
        self.active_view = ActiveView::InstanceDetail;
    }

    pub fn open_instance_console(&mut self, profile_id: &str) {
        self.open_instance_detail(profile_id);
        self.instance_detail.sub_tab = InstanceSubTab::Logs;
    }

    pub fn active_action_descriptions(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.archive.job_running {
            let label = self.archive.job_label.trim();
            if label.is_empty() {
                out.push("Archive / SFTP transfer job".to_string());
            } else {
                out.push(label.to_string());
            }
        }
        if self.importing_pack {
            out.push("Modpack import".to_string());
        }
        if self.fleet_updating {
            out.push("Fleet mod update".to_string());
        }
        if self.checking_all_updates {
            out.push("Profile update check".to_string());
        }
        if self.replays.splicing {
            out.push("Replay splicing".to_string());
        }
        if self.replays.scanning {
            out.push("Replay scan".to_string());
        }
        for (_, message) in self
            .tasks
            .values()
            .chain(self.instance_task.iter())
            .chain(self.discover_task.iter())
        {
            if !out.contains(message) {
                out.push(message.clone());
            }
        }
        let active_mc = self
            .statuses
            .values()
            .filter(|s| s.state.is_active())
            .count();
        if active_mc > 0 {
            out.push(format!("{active_mc} running Minecraft / bot instance(s)"));
        }
        let rust_bots = self.manhattan_mgr.running_count();
        if rust_bots > 0 {
            out.push(format!("{rust_bots} running Manhattan bot(s)"));
        }
        out
    }

    pub fn has_active_background_work(&self) -> bool {
        self.statuses.values().any(|s| s.state.is_active())
            || !self.tasks.is_empty()
            || self.instance_task.is_some()
            || self.discover_task.is_some()
            || self.importing_pack
            || self.checking_all_updates
            || self.fleet_updating
            || self.replays.splicing
            || self.replays.scanning
            || self.archive.job_running
            || self.manhattan_mgr.running_count() > 0
    }

    pub fn current_breadcrumb(&self) -> String {
        match self.active_view {
            ActiveView::Instances => "~/instances".to_string(),
            ActiveView::Collections => "~/collections".to_string(),
            ActiveView::InstanceDetail => {
                let name = self
                    .profiles
                    .get(&self.instance_detail.profile_id)
                    .map(|p| p.name.to_lowercase())
                    .unwrap_or_else(|| "unknown".to_string());
                let sub = match self.instance_detail.sub_tab {
                    crate::views::instance_detail::InstanceSubTab::Content => "content",
                    crate::views::instance_detail::InstanceSubTab::WorldsFiles => "worlds",
                    crate::views::instance_detail::InstanceSubTab::Logs => "logs",
                    crate::views::instance_detail::InstanceSubTab::Settings => "settings",
                };
                format!("~/instances/{name}/{sub}")
            }
            ActiveView::Discover => {
                if let Some(d) = &self.mods_view.active_detail {
                    format!(
                        "~/discover/{}/{}",
                        self.mods_view.content_kind.label().to_lowercase(),
                        d.slug
                    )
                } else {
                    format!(
                        "~/discover/{}",
                        self.mods_view
                            .content_kind
                            .label()
                            .to_lowercase()
                            .replace(' ', "-")
                    )
                }
            }
            ActiveView::Accounts => "~/accounts".to_string(),
            ActiveView::Wall => "~/wall".to_string(),
            ActiveView::Replays => "~/replays".to_string(),
            ActiveView::Archives => "~/archives".to_string(),
            ActiveView::Manhattan => "~/manhattan".to_string(),
            ActiveView::Servers => "~/servers".to_string(),
            ActiveView::Config => "~/config".to_string(),
        }
    }

    pub fn fleet_stats(&self) -> (usize, usize, usize, usize, usize, u32, u32, usize) {
        let mut running_count = 0usize;
        let mut players_run = 0usize;
        let mut players_tot = 0usize;
        let mut bots_run = 0usize;
        let mut bots_tot = 0usize;
        let mut player_ram_mb = 0u32;
        let mut bot_ram_mb = 0u32;

        for p in &self.profiles.profiles {
            let is_run = self
                .statuses
                .get(&p.id)
                .is_some_and(|s| s.state.is_active());
            match p.kind {
                ProfileKind::Player => {
                    players_tot += 1;
                    if is_run {
                        running_count += 1;
                        players_run += 1;
                        player_ram_mb = player_ram_mb.saturating_add(p.memory_max_mb);
                    }
                }
                ProfileKind::Bot => {
                    bots_tot += 1;
                    if is_run {
                        running_count += 1;
                        bots_run += 1;
                        bot_ram_mb = bot_ram_mb.saturating_add(p.memory_max_mb);
                    }
                }
            }
        }
        let rust_bots_run = self.manhattan_mgr.running_count();
        running_count += rust_bots_run;
        bots_run += rust_bots_run;
        let upd_tot: usize = self.profile_update_counts.values().sum();
        (
            running_count,
            players_run,
            players_tot,
            bots_run,
            bots_tot,
            player_ram_mb,
            bot_ram_mb,
            upd_tot,
        )
    }
}

pub fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

fn guarded_save(can_save: bool, save: impl FnOnce() -> mub_core::Result<()>) -> Result<(), String> {
    if !can_save {
        return Err("the file could not be read, so it is not being overwritten".into());
    }
    save().map_err(|e| e.to_string())
}

#[cfg(test)]
mod save_guard_tests {
    use super::guarded_save;

    #[test]
    fn a_store_that_failed_to_load_is_not_written() {
        let mut written = false;
        let blocked = guarded_save(false, || {
            written = true;
            Ok(())
        });
        assert!(blocked.is_err() && !written);
        assert!(guarded_save(true, || Ok(())).is_ok());
    }
}
