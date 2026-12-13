pub mod browse;
pub mod detail;
pub mod github;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::{self, Color32, Margin, RichText};
use mub_core::{
    AppPaths, CatalogClient, CatalogDetail, CatalogHit, CatalogSort, CatalogVersion, ContentKind,
    ContentSource, DownloadProgress, InstalledContentMeta, LauncherSettings, ModLoader,
    ModpackImportResult, ModrinthEnvironment, MubError, Profile, ProfileKind, SourceFilter,
    install_modpack_from_catalog, list_installed_content,
};
use tokio::sync::{Semaphore, mpsc};

use crate::app::{AppCtx, ToastTone};
use crate::widgets::format::format_dl_progress;
use crate::widgets::markdown::MarkdownCache;
use crate::widgets::theme::{self, ButtonTone, Palette};

const PAGE_SIZE: u32 = 20;

const CATALOG_CATEGORIES: &[(&str, &str)] = &[
    ("optimization", "Optimization"),
    ("utility", "Utility"),
    ("technology", "Technology"),
    ("adventure", "Adventure"),
    ("worldgen", "Worldgen"),
    ("magic", "Magic"),
    ("library", "Library"),
    ("management", "Management"),
    ("equipment", "Equipment"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoaderFilter {
    Profile,
    Fabric,
    NeoForge,
    Quilt,
    Forge,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailTab {
    Overview,
    Versions,
    Dependencies,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionChannelFilter {
    All,
    Release,
    Beta,
    Alpha,
}

pub enum ModsAction {
    OpenConfig,
    ModpackCreated(Box<Profile>),
    ToggleGitHubRepo { repo: String, enabled: bool },
    AddGitHubRepo(String),
    Toast(ToastTone, String),
    TaskProgress(Option<(f32, String)>),
}

enum ModBgEvent {
    SearchResults {
        hits: Vec<CatalogHit>,
        total_hits: u64,
        append: bool,
    },
    ProjectDetail {
        detail: CatalogDetail,
        mr_versions: Vec<CatalogVersion>,
        cf_versions: Vec<CatalogVersion>,
        gh_versions: Vec<CatalogVersion>,
        dep_names: HashMap<(ContentSource, String), String>,
    },
    ImageLoaded {
        key: String,
        image: egui::ColorImage,
    },
    ImageFailed {
        key: String,
    },
    Installed {
        key: String,
        message: String,
        source: ContentSource,
    },
    InstallProgress {
        key: String,
        progress: DownloadProgress,
    },
    ModpackInstalled {
        key: String,
        result: ModpackImportResult,
    },
    DistributionRestricted {
        key: String,
        filename: String,
        website_url: String,
    },
    InstallError {
        key: String,
        error: String,
    },
    Error(String),
}

pub struct ModsViewState {
    pub selected_profile_id: Option<String>,
    pub install_all_bots: bool,

    pub content_kind: ContentKind,
    pub source_filter: SourceFilter,
    pub loader_filter: LoaderFilter,
    pub environment: ModrinthEnvironment,
    pub selected_categories: HashSet<String>,

    pub query: String,
    pub sort: CatalogSort,
    pub page: u32,
    pub total_hits: u64,
    pub results: Vec<CatalogHit>,
    pub loading: bool,
    pub loaded_once: bool,

    // Project detail view
    pub active_detail: Option<CatalogDetail>,
    pub mr_versions: Vec<CatalogVersion>,
    pub cf_versions: Vec<CatalogVersion>,
    pub gh_versions: Vec<CatalogVersion>,
    pub dep_names: HashMap<(ContentSource, String), String>,
    pub detail_tab: DetailTab,
    pub detail_loading: bool,
    pub channel_filter: VersionChannelFilter,
    pub detail_source_filter: SourceFilter,

    // Gallery lightbox modal
    lightbox: Option<(String, String)>, // (texture_key, caption)

    // Distribution restricted notice (filename, website_url)
    restricted_notice: Option<(String, String)>,

    // Per-item installing state & live download progress
    installing_keys: HashSet<String>,
    install_progress: HashMap<String, DownloadProgress>,

    // GitHub installer view filters & custom repo input
    gh_only_mc_mods: bool,
    gh_show_disabled: bool,
    gh_show_archived: bool,
    gh_add_repo_input: String,

    // Disk-cached texture loader + bounded concurrency
    textures: HashMap<String, egui::TextureHandle>,
    fetching_images: HashSet<String>,
    image_sem: Arc<Semaphore>,
    pub(super) md_cache: MarkdownCache,

    tx: mpsc::UnboundedSender<ModBgEvent>,
    rx: mpsc::UnboundedReceiver<ModBgEvent>,
}

impl ModsViewState {
    pub fn new(first_profile_id: Option<String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            selected_profile_id: first_profile_id,
            install_all_bots: false,
            content_kind: ContentKind::Mod,
            source_filter: SourceFilter::All,
            loader_filter: LoaderFilter::Profile,
            environment: ModrinthEnvironment::Any,
            selected_categories: HashSet::new(),
            query: String::new(),
            sort: CatalogSort::Downloads,
            page: 0,
            total_hits: 0,
            results: Vec::new(),
            loading: false,
            loaded_once: false,
            active_detail: None,
            mr_versions: Vec::new(),
            cf_versions: Vec::new(),
            gh_versions: Vec::new(),
            dep_names: HashMap::new(),
            detail_tab: DetailTab::Overview,
            detail_loading: false,
            channel_filter: VersionChannelFilter::All,
            detail_source_filter: SourceFilter::All,
            lightbox: None,
            restricted_notice: None,
            installing_keys: HashSet::new(),
            install_progress: HashMap::new(),
            gh_only_mc_mods: true,
            gh_show_disabled: false,
            gh_show_archived: false,
            gh_add_repo_input: String::new(),
            textures: HashMap::new(),
            fetching_images: HashSet::new(),
            image_sem: Arc::new(Semaphore::new(8)),
            md_cache: MarkdownCache::default(),
            tx,
            rx,
        }
    }

    pub fn lock_to_profile(&mut self, profile_id: String) {
        self.selected_profile_id = Some(profile_id);
        self.loaded_once = false;
        self.page = 0;
        self.active_detail = None;
        self.lightbox = None;
    }

    pub fn invalidate_catalog(&mut self) {
        self.loaded_once = false;
        self.page = 0;
    }

    fn drain_events(
        &mut self,
        ctx: &egui::Context,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ModsAction>,
    ) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                ModBgEvent::SearchResults {
                    hits,
                    total_hits,
                    append,
                } => {
                    self.loading = false;
                    self.total_hits = total_hits;
                    for h in &hits {
                        if let Some(url) = &h.icon_url {
                            let key = hit_icon_key(h);
                            self.spawn_image_fetch(rt, ctx, paths, &key, url);
                        }
                    }
                    if append {
                        for h in hits {
                            let dup = self.results.iter().any(|e| {
                                (h.modrinth_id.is_some() && e.modrinth_id == h.modrinth_id)
                                    || (h.curseforge_id.is_some()
                                        && e.curseforge_id == h.curseforge_id)
                            });
                            if !dup {
                                self.results.push(h);
                            }
                        }
                    } else {
                        self.results = hits;
                    }
                }
                ModBgEvent::ProjectDetail {
                    detail,
                    mr_versions,
                    cf_versions,
                    gh_versions,
                    dep_names,
                } => {
                    self.detail_loading = false;
                    if let Some(url) = &detail.icon_url {
                        let key = detail_icon_key(&detail);
                        self.spawn_image_fetch(rt, ctx, paths, &key, url);
                    }
                    for (idx, g) in detail.gallery.iter().take(8).enumerate() {
                        let key = format!("gallery_{}_{idx}", detail.slug);
                        self.spawn_image_fetch(rt, ctx, paths, &key, &g.url);
                    }
                    self.active_detail = Some(detail);
                    self.mr_versions = mr_versions;
                    self.cf_versions = cf_versions;
                    self.gh_versions = gh_versions;
                    self.dep_names = dep_names;
                }
                ModBgEvent::ImageLoaded { key, image } => {
                    self.fetching_images.remove(&key);
                    let tex = ctx.load_texture(
                        format!("mub_cat_tex_{key}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.textures.insert(key, tex);
                }
                ModBgEvent::ImageFailed { key } => {
                    self.fetching_images.remove(&key);
                }
                ModBgEvent::InstallProgress { key, progress } => {
                    let frac = progress.fraction().unwrap_or(0.35);
                    let msg = format_dl_progress(&progress);
                    self.install_progress.insert(key, progress);
                    actions.push(ModsAction::TaskProgress(Some((frac, msg))));
                }
                ModBgEvent::Installed {
                    key,
                    message,
                    source,
                } => {
                    self.installing_keys.remove(&key);
                    self.install_progress.remove(&key);
                    if self.installing_keys.is_empty() {
                        actions.push(ModsAction::TaskProgress(None));
                    }
                    let tone = match source {
                        ContentSource::Modrinth => ToastTone::Mr,
                        ContentSource::CurseForge => ToastTone::Cf,
                        ContentSource::GitHub => ToastTone::Meta,
                    };
                    actions.push(ModsAction::Toast(tone, message));
                }
                ModBgEvent::ModpackInstalled { key, result } => {
                    self.installing_keys.remove(&key);
                    self.install_progress.remove(&key);
                    if self.installing_keys.is_empty() {
                        actions.push(ModsAction::TaskProgress(None));
                    }
                    let restricted_count = result.restricted_files.len();
                    let name = result.profile.name.clone();
                    if let Some(first) = result.restricted_files.first() {
                        self.restricted_notice = Some((
                            format!(
                                "{} restricted file(s) in modpack (e.g. {})",
                                restricted_count, first.filename
                            ),
                            first.website_url.clone(),
                        ));
                    }
                    actions.push(ModsAction::ModpackCreated(Box::new(result.profile)));
                    actions.push(ModsAction::Toast(
                        if restricted_count > 0 {
                            ToastTone::Warn
                        } else {
                            ToastTone::Mr
                        },
                        format!(
                            "Created modpack profile '{name}' ({} files, {} overrides{})",
                            result.downloaded_files,
                            result.extracted_overrides,
                            if restricted_count > 0 {
                                format!(", {restricted_count} restricted")
                            } else {
                                String::new()
                            }
                        ),
                    ));
                }
                ModBgEvent::DistributionRestricted {
                    key,
                    filename,
                    website_url,
                } => {
                    self.installing_keys.remove(&key);
                    self.install_progress.remove(&key);
                    if self.installing_keys.is_empty() {
                        actions.push(ModsAction::TaskProgress(None));
                    }
                    self.restricted_notice = Some((filename.clone(), website_url));
                    actions.push(ModsAction::Toast(
                        ToastTone::Warn,
                        format!(
                            "'{filename}' has third-party CurseForge distribution disabled — open website link to download manually."
                        ),
                    ));
                }
                ModBgEvent::InstallError { key, error } => {
                    self.installing_keys.remove(&key);
                    self.install_progress.remove(&key);
                    if self.installing_keys.is_empty() {
                        actions.push(ModsAction::TaskProgress(None));
                    }
                    actions.push(ModsAction::Toast(ToastTone::Danger, error));
                }
                ModBgEvent::Error(e) => {
                    self.loading = false;
                    self.detail_loading = false;
                    actions.push(ModsAction::TaskProgress(None));
                    actions.push(ModsAction::Toast(ToastTone::Danger, e));
                }
            }
        }
    }

    fn spawn_image_fetch(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        key: &str,
        url: &str,
    ) {
        if url.is_empty() || self.textures.contains_key(key) || self.fetching_images.contains(key) {
            return;
        }
        self.fetching_images.insert(key.to_string());
        let key = key.to_string();
        let url = url.to_string();
        let cache_path = icon_cache_path(paths, &url);
        let sem = Arc::clone(&self.image_sem);
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            // Try disk cache first
            if let Ok(cached) = tokio::fs::read(&cache_path).await
                && let Some(img) = decode_color_image(&cached)
            {
                let _ = tx.send(ModBgEvent::ImageLoaded { key, image: img });
                ctx.request_repaint();
                return;
            }

            let Ok(_permit) = sem.acquire().await else {
                let _ = tx.send(ModBgEvent::ImageFailed { key });
                return;
            };

            let Ok(resp) = reqwest::get(&url).await else {
                let _ = tx.send(ModBgEvent::ImageFailed { key });
                return;
            };
            if !resp.status().is_success() {
                let _ = tx.send(ModBgEvent::ImageFailed { key });
                return;
            }
            let Ok(bytes) = resp.bytes().await else {
                let _ = tx.send(ModBgEvent::ImageFailed { key });
                return;
            };

            if let Some(img) = decode_color_image(&bytes) {
                if let Some(parent) = cache_path.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                let _ = tokio::fs::write(&cache_path, &bytes).await;
                let _ = tx.send(ModBgEvent::ImageLoaded { key, image: img });
            } else {
                let _ = tx.send(ModBgEvent::ImageFailed { key });
            }
            ctx.request_repaint();
        });
    }

    fn effective_loader(&self, profile: &Profile) -> Option<ModLoader> {
        match self.loader_filter {
            LoaderFilter::Profile => Some(profile.mod_loader.clone()),
            LoaderFilter::Fabric => Some(ModLoader::Fabric {
                loader_version: String::new(),
            }),
            LoaderFilter::NeoForge => Some(ModLoader::NeoForge {
                loader_version: String::new(),
            }),
            LoaderFilter::Quilt => Some(ModLoader::Quilt {
                loader_version: String::new(),
            }),
            LoaderFilter::Forge => Some(ModLoader::Forge {
                loader_version: String::new(),
            }),
            LoaderFilter::Any => None,
        }
    }

    fn fetch_catalog(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        settings: &LauncherSettings,
        profile: &Profile,
        append: bool,
    ) {
        self.loading = true;
        self.loaded_once = true;
        let catalog = CatalogClient::with_github(
            settings.effective_curseforge_api_key(),
            settings.effective_github_update_token(),
            settings.github_mod_repos.clone(),
        );
        let source_filter = self.source_filter;
        let kind = self.content_kind;
        let query = self.query.trim().to_string();
        let mc_version = profile.mc_version.clone();
        let loader = self.effective_loader(profile);
        let categories: Vec<String> = self.selected_categories.iter().cloned().collect();
        let sort = self.sort;
        let env = self.environment;
        let page_limit = if source_filter == SourceFilter::GitHub {
            100
        } else {
            PAGE_SIZE
        };
        let offset = self.page * page_limit;
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            let res = if env != ModrinthEnvironment::Any
                && (source_filter == SourceFilter::Modrinth
                    || (source_filter == SourceFilter::All && !catalog.has_curseforge()))
            {
                let mr_sort = match sort {
                    CatalogSort::Downloads => mub_core::ModrinthSort::Downloads,
                    CatalogSort::Relevance => mub_core::ModrinthSort::Relevance,
                    CatalogSort::Updated => mub_core::ModrinthSort::Updated,
                    CatalogSort::Newest => mub_core::ModrinthSort::Newest,
                };
                let effective_loader = match kind {
                    ContentKind::Mod | ContentKind::Modpack => loader.as_ref(),
                    _ => None,
                };
                catalog
                    .modrinth()
                    .search_projects_advanced(
                        kind.modrinth_project_type(),
                        &query,
                        Some(&mc_version),
                        effective_loader,
                        &categories,
                        env,
                        mr_sort,
                        offset,
                        PAGE_SIZE,
                    )
                    .await
                    .map(|r| {
                        let hits = r
                            .hits
                            .into_iter()
                            .map(|h| CatalogHit {
                                modrinth_id: Some(h.project_id),
                                curseforge_id: None,
                                github_repo: None,
                                sources: vec![ContentSource::Modrinth],
                                kind,
                                title: h.title,
                                slug: h.slug.clone(),
                                author: h.author,
                                description: h.description,
                                downloads: h.downloads,
                                follows: h.follows,
                                icon_url: h.icon_url,
                                categories: h.categories,
                                website_url: None,
                                is_minecraft_mod: None,
                                latest_version: None,
                                repo_language: None,
                                is_archived: false,
                                has_release_asset: false,
                            })
                            .collect();
                        mub_core::CatalogSearchResponse {
                            hits,
                            total_hits: r.total_hits,
                            offset: r.offset,
                            limit: r.limit,
                        }
                    })
            } else {
                catalog
                    .search(
                        source_filter,
                        kind,
                        &query,
                        Some(&mc_version),
                        loader.as_ref(),
                        &categories,
                        sort,
                        offset,
                        page_limit,
                    )
                    .await
            };

            match res {
                Ok(resp) => {
                    let _ = tx.send(ModBgEvent::SearchResults {
                        hits: resp.hits,
                        total_hits: resp.total_hits,
                        append,
                    });
                }
                Err(e) => {
                    let _ = tx.send(ModBgEvent::Error(format!("Catalog search failed: {e}")));
                }
            }
            ctx.request_repaint();
        });
    }

    fn open_project_detail(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        settings: &LauncherSettings,
        hit: &CatalogHit,
        profile: &Profile,
    ) {
        self.detail_loading = true;
        self.detail_tab = DetailTab::Overview;
        self.channel_filter = VersionChannelFilter::All;
        self.detail_source_filter = SourceFilter::All;
        self.active_detail = None;
        self.mr_versions.clear();
        self.cf_versions.clear();
        self.gh_versions.clear();
        self.dep_names.clear();
        self.lightbox = None;

        let catalog = CatalogClient::with_github(
            settings.effective_curseforge_api_key(),
            settings.effective_github_update_token(),
            settings.github_mod_repos.clone(),
        );
        let hit = hit.clone();
        let mc = profile.mc_version.clone();
        let loader = self.effective_loader(profile);
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            match catalog.get_detail(&hit).await {
                Ok(detail) => {
                    let mr_fut = async {
                        if let Some(mr_id) = &detail.modrinth_id {
                            catalog
                                .list_versions(
                                    ContentSource::Modrinth,
                                    mr_id,
                                    detail.kind,
                                    Some(&mc),
                                    loader.as_ref(),
                                )
                                .await
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    };
                    let cf_fut = async {
                        if let Some(cf_id) = detail.curseforge_id
                            && catalog.has_curseforge()
                        {
                            catalog
                                .list_versions(
                                    ContentSource::CurseForge,
                                    &cf_id.to_string(),
                                    detail.kind,
                                    Some(&mc),
                                    loader.as_ref(),
                                )
                                .await
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    };
                    let gh_fut = async {
                        if let Some(gh_repo) = &detail.github_repo {
                            catalog
                                .list_versions(
                                    ContentSource::GitHub,
                                    gh_repo,
                                    detail.kind,
                                    Some(&mc),
                                    loader.as_ref(),
                                )
                                .await
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        }
                    };
                    let (mr_versions, cf_versions, gh_versions) =
                        tokio::join!(mr_fut, cf_fut, gh_fut);

                    // Resolve human-readable dependency names for displayed dependencies
                    let mut mr_dep_ids = Vec::new();
                    let mut cf_dep_ids = Vec::new();
                    for v in mr_versions.iter().take(3).chain(cf_versions.iter().take(3)) {
                        for d in &v.dependencies {
                            if let Some(pid) = &d.project_id {
                                match d.source {
                                    ContentSource::Modrinth => {
                                        if !mr_dep_ids.contains(pid) {
                                            mr_dep_ids.push(pid.clone());
                                        }
                                    }
                                    ContentSource::CurseForge => {
                                        if let Ok(num) = pid.parse::<u64>()
                                            && !cf_dep_ids.contains(&num)
                                        {
                                            cf_dep_ids.push(num);
                                        }
                                    }
                                    ContentSource::GitHub => {}
                                }
                            }
                        }
                    }

                    let mut dep_names = HashMap::new();
                    if !mr_dep_ids.is_empty()
                        && let Ok(projs) = catalog.modrinth().get_projects(&mr_dep_ids).await
                    {
                        for p in projs {
                            dep_names.insert((ContentSource::Modrinth, p.id), p.title);
                        }
                    }
                    if !cf_dep_ids.is_empty()
                        && let Some(cf) = catalog.curseforge()
                        && let Ok(mods) = cf.get_mods(&cf_dep_ids).await
                    {
                        for m in mods {
                            dep_names.insert((ContentSource::CurseForge, m.id.to_string()), m.name);
                        }
                    }

                    let _ = tx.send(ModBgEvent::ProjectDetail {
                        detail,
                        mr_versions,
                        cf_versions,
                        gh_versions,
                        dep_names,
                    });
                }
                Err(e) => {
                    let _ = tx.send(ModBgEvent::Error(format!(
                        "Failed to load project '{}': {e}",
                        hit.title
                    )));
                }
            }
            ctx.request_repaint();
        });
    }

    pub(super) fn install_from_hit(
        &mut self,
        ctx: &egui::Context,
        app: &AppCtx<'_>,
        selected: &Profile,
        hit: &CatalogHit,
        source: ContentSource,
        actions: &mut Vec<ModsAction>,
    ) {
        let rt = app.rt;
        let paths = app.paths;
        let profiles = app.profiles;
        let settings = app.settings;
        let install_key = hit_install_key(hit, source);
        if self.installing_keys.contains(&install_key) {
            return;
        }
        let Some(pid) = (match source {
            ContentSource::Modrinth => hit.modrinth_id.clone(),
            ContentSource::CurseForge => hit.curseforge_id.map(|id| id.to_string()),
            ContentSource::GitHub => hit.github_repo.clone(),
        }) else {
            return;
        };

        self.installing_keys.insert(install_key.clone());
        let verb = if hit.github_repo.as_ref().is_some_and(|r| {
            installed_content_map_for_kind(paths, &selected.id, hit.kind)
                .contains_key(&r.to_ascii_lowercase())
        }) {
            "Updating"
        } else {
            "Installing"
        };
        self.install_progress.insert(
            install_key.clone(),
            DownloadProgress {
                filename: hit.title.clone(),
                downloaded_bytes: 0,
                total_bytes: None,
                stage: format!("{verb} {} — fetching releases...", hit.title),
            },
        );
        actions.push(ModsAction::TaskProgress(Some((
            0.05,
            format!("{verb} {} from {}...", hit.title, source),
        ))));

        let mut target_ids = vec![selected.id.clone()];
        if self.install_all_bots {
            for p in &profiles.profiles {
                if p.kind == ProfileKind::Bot && !target_ids.contains(&p.id) {
                    target_ids.push(p.id.clone());
                }
            }
        }

        let catalog = CatalogClient::with_github(
            settings.effective_curseforge_api_key(),
            settings.effective_github_update_token(),
            settings.github_mod_repos.clone(),
        );
        let paths = paths.clone();
        let title = hit.title.clone();
        let kind = hit.kind;
        let mc = selected.mc_version.clone();
        let loader = self.effective_loader(selected);
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            match catalog
                .list_versions(source, &pid, kind, Some(&mc), loader.as_ref())
                .await
            {
                Ok(versions) => {
                    let Some(latest) = versions.first() else {
                        let _ = tx.send(ModBgEvent::InstallError {
                            key: install_key,
                            error: format!("No compatible {source} version of '{title}' for MC {mc}"),
                        });
                        ctx.request_repaint();
                        return;
                    };
                    if kind == ContentKind::Modpack {
                        let tx_prog = tx.clone();
                        let res = install_modpack_from_catalog(
                            &paths,
                            &catalog,
                            latest,
                            None,
                            ProfileKind::Player,
                            16,
                            move |_msg| {
                                let _ = &tx_prog;
                            },
                        )
                        .await;
                        match res {
                            Ok(result) => {
                                let _ = tx.send(ModBgEvent::ModpackInstalled {
                                    key: install_key,
                                    result,
                                });
                            }
                            Err(MubError::CurseForgeDistributionRestricted {
                                filename,
                                website_url,
                            }) => {
                                let _ = tx.send(ModBgEvent::DistributionRestricted {
                                    key: install_key,
                                    filename,
                                    website_url,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(ModBgEvent::InstallError {
                                    key: install_key,
                                    error: format!("Modpack install failed: {e}"),
                                });
                            }
                        }
                    } else {
                        let tx_prog = tx.clone();
                        let ctx_prog = ctx.clone();
                        let key_prog = install_key.clone();
                        let mut last_emit = std::time::Instant::now()
                            .checked_sub(std::time::Duration::from_millis(200))
                            .unwrap_or_else(std::time::Instant::now);
                        match catalog
                            .install_with_dependencies_progress(
                                &paths,
                                &target_ids,
                                kind,
                                latest,
                                Some(&mc),
                                loader.as_ref(),
                                |prog| {
                                    let done = prog
                                        .total_bytes
                                        .is_some_and(|t| t > 0 && prog.downloaded_bytes >= t);
                                    let is_stage_change = !prog.stage.starts_with("Downloading ");
                                    if done
                                        || is_stage_change
                                        || last_emit.elapsed()
                                            >= std::time::Duration::from_millis(60)
                                    {
                                        last_emit = std::time::Instant::now();
                                        let _ = tx_prog.send(ModBgEvent::InstallProgress {
                                            key: key_prog.clone(),
                                            progress: prog,
                                        });
                                        ctx_prog.request_repaint();
                                    }
                                },
                            )
                            .await
                        {
                            Ok(files) => {
                                let extra = if files.len() > 1 {
                                    format!(" (+{} dep(s))", files.len() - 1)
                                } else {
                                    String::new()
                                };
                                let action_word = if verb == "Updating" {
                                    "Updated"
                                } else {
                                    "Installed"
                                };
                                let _ = tx.send(ModBgEvent::Installed {
                                    key: install_key,
                                    message: format!(
                                        "{action_word} {title} ({}){extra} via {source} to {} profile(s).",
                                        latest.version_number,
                                        target_ids.len()
                                    ),
                                    source,
                                });
                            }
                            Err(MubError::CurseForgeDistributionRestricted {
                                filename,
                                website_url,
                            }) => {
                                let _ = tx.send(ModBgEvent::DistributionRestricted {
                                    key: install_key,
                                    filename,
                                    website_url,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(ModBgEvent::InstallError {
                                    key: install_key,
                                    error: format!("Install failed for {title}: {e}"),
                                });
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(ModBgEvent::InstallError {
                        key: install_key,
                        error: format!("Failed to fetch versions for {title}: {e}"),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    pub(super) fn install_version(
        &mut self,
        ctx: &egui::Context,
        app: &AppCtx<'_>,
        selected: &Profile,
        item: (ContentKind, &CatalogVersion, &str),
        actions: &mut Vec<ModsAction>,
    ) {
        let (kind, version, title) = item;
        let rt = app.rt;
        let paths = app.paths;
        let profiles = app.profiles;
        let settings = app.settings;
        let install_key = format!("ver_{}_{}", version.source, version.id);
        if self.installing_keys.contains(&install_key) {
            return;
        }
        self.installing_keys.insert(install_key.clone());
        self.install_progress.insert(
            install_key.clone(),
            DownloadProgress {
                filename: title.to_string(),
                downloaded_bytes: 0,
                total_bytes: None,
                stage: format!("Starting {} {}...", title, version.version_number),
            },
        );
        actions.push(ModsAction::TaskProgress(Some((
            0.05,
            format!("Installing {} {}...", title, version.version_number),
        ))));

        let mut target_ids = vec![selected.id.clone()];
        if self.install_all_bots {
            for p in &profiles.profiles {
                if p.kind == ProfileKind::Bot && !target_ids.contains(&p.id) {
                    target_ids.push(p.id.clone());
                }
            }
        }

        let catalog = CatalogClient::with_github(
            settings.effective_curseforge_api_key(),
            settings.effective_github_update_token(),
            settings.github_mod_repos.clone(),
        );
        let paths = paths.clone();
        let version = version.clone();
        let title = title.to_string();
        let mc = selected.mc_version.clone();
        let loader = self.effective_loader(selected);
        let tx = self.tx.clone();
        let ctx = ctx.clone();

        rt.spawn(async move {
            if kind == ContentKind::Modpack {
                match install_modpack_from_catalog(
                    &paths,
                    &catalog,
                    &version,
                    None,
                    ProfileKind::Player,
                    16,
                    |_| {},
                )
                .await
                {
                    Ok(result) => {
                        let _ = tx.send(ModBgEvent::ModpackInstalled {
                            key: install_key,
                            result,
                        });
                    }
                    Err(MubError::CurseForgeDistributionRestricted {
                        filename,
                        website_url,
                    }) => {
                        let _ = tx.send(ModBgEvent::DistributionRestricted {
                            key: install_key,
                            filename,
                            website_url,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(ModBgEvent::InstallError {
                            key: install_key,
                            error: format!("Modpack install failed: {e}"),
                        });
                    }
                }
            } else {
                let tx_prog = tx.clone();
                let ctx_prog = ctx.clone();
                let key_prog = install_key.clone();
                let mut last_emit = std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_millis(200))
                    .unwrap_or_else(std::time::Instant::now);
                match catalog
                    .install_with_dependencies_progress(
                        &paths,
                        &target_ids,
                        kind,
                        &version,
                        Some(&mc),
                        loader.as_ref(),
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
                                let _ = tx_prog.send(ModBgEvent::InstallProgress {
                                    key: key_prog.clone(),
                                    progress: prog,
                                });
                                ctx_prog.request_repaint();
                            }
                        },
                    )
                    .await
                {
                    Ok(files) => {
                        let extra = if files.len() > 1 {
                            format!(" (+{} dep(s))", files.len() - 1)
                        } else {
                            String::new()
                        };
                        let _ = tx.send(ModBgEvent::Installed {
                            key: install_key,
                            message: format!(
                                "Installed {title} {}{extra} to {} profile(s).",
                                version.version_number,
                                target_ids.len()
                            ),
                            source: version.source,
                        });
                    }
                    Err(MubError::CurseForgeDistributionRestricted {
                        filename,
                        website_url,
                    }) => {
                        let _ = tx.send(ModBgEvent::DistributionRestricted {
                            key: install_key,
                            filename,
                            website_url,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(ModBgEvent::InstallError {
                            key: install_key,
                            error: format!("Install failed: {e}"),
                        });
                    }
                }
            }
            ctx.request_repaint();
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, app: &AppCtx<'_>) -> Vec<ModsAction> {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;
        let profiles = app.profiles;
        let settings = app.settings;
        let cf_api_key = settings.effective_curseforge_api_key();
        let mut actions = Vec::new();
        self.drain_events(ctx, rt, paths, &mut actions);

        if profiles.profiles.is_empty() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.add_space(24.0);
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
                            "Create a profile in 01 INSTANCES first (or install a Modpack directly once a target exists).",
                        )
                        .monospace()
                        .size(12.0)
                        .color(palette.ink_muted),
                    );
                    ui.add_space(24.0);
                });
            });
            return actions;
        }

        if self
            .selected_profile_id
            .as_deref()
            .and_then(|id| profiles.get(id))
            .is_none()
        {
            self.selected_profile_id = profiles.profiles.first().map(|p| p.id.clone());
        }

        let Some(selected) = self
            .selected_profile_id
            .as_deref()
            .and_then(|id| profiles.get(id))
            .cloned()
        else {
            return actions;
        };

        // Top Catalog Header
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - 410.0).max(200.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("DISCOVER CATALOG")
                            .monospace()
                            .size(16.0)
                            .strong()
                            .color(palette.ink),
                    );
                    theme::term_badge(ui, "MR", palette.mr, palette.mr_bg);
                    ui.label(RichText::new("+").monospace().color(palette.ink_muted));
                    theme::term_badge(ui, "CF", palette.cf, palette.cf_bg);
                    ui.label(RichText::new("+").monospace().color(palette.ink_muted));
                    theme::term_badge(ui, "GH", palette.meta, palette.meta_bg);
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Unified Modrinth, CurseForge & GitHub installer with mod detection, updates & dependency resolution.",
                        )
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                    )
                    .truncate(),
                );
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                theme::term_toggle(
                    ui,
                    palette,
                    &mut self.install_all_bots,
                    "SYNC BOTS",
                    palette.bot,
                );

                let prev = self.selected_profile_id.clone();
                egui::ComboBox::from_id_salt("discover_target_profile")
                    .width(210.0)
                    .selected_text(format!(
                        "{} · {} · {}",
                        selected.name, selected.mc_version, selected.mod_loader
                    ))
                    .show_ui(ui, |ui| {
                        for p in &profiles.profiles {
                            ui.selectable_value(
                                &mut self.selected_profile_id,
                                Some(p.id.clone()),
                                format!("{} · {} · {}", p.name, p.mc_version, p.mod_loader),
                            );
                        }
                    });
                ui.label(
                    RichText::new("TARGET:")
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_muted),
                );
                if self.selected_profile_id != prev {
                    self.loaded_once = false;
                    self.page = 0;
                    self.active_detail = None;
                }
            });
        });

        ui.add_space(6.0);

        // Restricted CurseForge distribution notice if triggered
        if let Some((filename, url)) = self.restricted_notice.clone() {
            theme::term_box(
                ui,
                palette.warn_bg,
                palette.warn,
                Margin::symmetric(10, 6),
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "! CurseForge distribution restricted for '{filename}'."
                            ))
                            .monospace()
                            .size(11.5)
                            .strong()
                            .color(palette.warn),
                        );
                        ui.hyperlink_to(
                            RichText::new("OPEN WEBSITE TO DOWNLOAD ->")
                                .monospace()
                                .size(11.5)
                                .strong()
                                .color(palette.player),
                            &url,
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::term_button(ui, palette, "DISMISS", ButtonTone::Subtle)
                                .clicked()
                            {
                                self.restricted_notice = None;
                            }
                        });
                    });
                },
            );
            ui.add_space(6.0);
        }

        // Content kind tabs + Source switcher
        let mut trigger_fetch = false;
        ui.horizontal(|ui| {
            for (kind, label) in [
                (ContentKind::Mod, "MODS"),
                (ContentKind::Modpack, "MODPACKS"),
                (ContentKind::ResourcePack, "RESOURCE PACKS"),
                (ContentKind::Shader, "SHADERS"),
                (ContentKind::DataPack, "DATA PACKS"),
            ] {
                if theme::term_tab(ui, palette, label, self.content_kind == kind).clicked()
                    && self.content_kind != kind
                {
                    self.content_kind = kind;
                    self.page = 0;
                    self.active_detail = None;
                    trigger_fetch = true;
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                for (sf, label, tone) in [
                    (SourceFilter::GitHub, "GITHUB", ButtonTone::GitHub),
                    (
                        SourceFilter::CurseForge,
                        "CURSEFORGE",
                        ButtonTone::CurseForge,
                    ),
                    (SourceFilter::Modrinth, "MODRINTH", ButtonTone::Modrinth),
                    (SourceFilter::All, "UNIFIED", ButtonTone::Focus),
                ] {
                    let active = self.source_filter == sf;
                    if theme::term_button(
                        ui,
                        palette,
                        label,
                        if active { tone } else { ButtonTone::Subtle },
                    )
                    .clicked()
                        && self.source_filter != sf
                    {
                        self.source_filter = sf;
                        self.page = 0;
                        trigger_fetch = true;
                    }
                }
            });
        });
        theme::term_divider(ui, palette);

        // Missing CurseForge API key notice
        if cf_api_key.is_none() && self.source_filter == SourceFilter::CurseForge {
            theme::term_box(
                ui,
                palette.warn_bg,
                palette.warn,
                Margin::symmetric(12, 8),
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(
                                "! CurseForge API v1 key is not set. Configure your key in 09 CONFIG (or set MUB_CURSEFORGE_API_KEY) to search CurseForge.",
                            )
                            .monospace()
                            .size(12.0)
                            .color(palette.warn),
                        );
                        if theme::term_button(ui, palette, "OPEN 09 CONFIG ->", ButtonTone::Warn)
                            .clicked()
                        {
                            actions.push(ModsAction::OpenConfig);
                        }
                    });
                },
            );
            ui.add_space(6.0);
        } else if cf_api_key.is_none() && self.source_filter == SourceFilter::All {
            theme::term_box(
                ui,
                palette.surface,
                palette.border_hi,
                Margin::symmetric(10, 5),
                |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(
                                "CurseForge API key not configured — showing Modrinth results only.",
                            )
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                        );
                        if theme::term_button(ui, palette, "SET CF KEY", ButtonTone::CurseForge)
                            .clicked()
                        {
                            actions.push(ModsAction::OpenConfig);
                        }
                    });
                },
            );
            ui.add_space(4.0);
        }

        // Detail loading / Project Detail
        if self.detail_loading {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("Loading project details & dependencies...")
                            .monospace()
                            .color(palette.ink_dim),
                    );
                });
            });
            return actions;
        }

        if let Some(detail) = self.active_detail.clone() {
            self.ui_project_detail(ui, app, &selected, &detail, &mut actions);
            return actions;
        }

        if (!self.loaded_once || trigger_fetch)
            && !self.loading
            && !(self.source_filter == SourceFilter::CurseForge && cf_api_key.is_none())
        {
            self.fetch_catalog(rt, ctx, settings, &selected, false);
        }

        self.ui_discover(ui, app, &selected, &mut actions);

        actions
    }
    fn render_icon(
        &self,
        ui: &mut egui::Ui,
        palette: &Palette,
        key: &str,
        title: &str,
        accent: Color32,
        size: f32,
    ) {
        if let Some(tex) = self.textures.get(key) {
            ui.add(egui::Image::new(tex).fit_to_exact_size(egui::vec2(size, size)));
        } else {
            theme::paint_icon_placeholder(ui, palette, title, accent, size);
        }
    }
}

fn hit_icon_key(hit: &CatalogHit) -> String {
    if let Some(mr) = &hit.modrinth_id {
        format!("mr_{mr}")
    } else if let Some(cf) = hit.curseforge_id {
        format!("cf_{cf}")
    } else {
        format!("slug_{}", hit.slug)
    }
}

fn detail_icon_key(detail: &CatalogDetail) -> String {
    if let Some(mr) = &detail.modrinth_id {
        format!("mr_{mr}")
    } else if let Some(cf) = detail.curseforge_id {
        format!("cf_{cf}")
    } else {
        format!("slug_{}", detail.slug)
    }
}

fn hit_install_key(hit: &CatalogHit, source: ContentSource) -> String {
    match source {
        ContentSource::Modrinth => {
            format!("mr_{}", hit.modrinth_id.as_deref().unwrap_or(&hit.slug))
        }
        ContentSource::CurseForge => format!(
            "cf_{}",
            hit.curseforge_id
                .map(|i| i.to_string())
                .unwrap_or_else(|| hit.slug.clone())
        ),
        ContentSource::GitHub => format!("gh_{}", hit.github_repo.as_deref().unwrap_or(&hit.slug)),
    }
}

fn installed_content_map_for_kind(
    paths: &AppPaths,
    profile_id: &str,
    kind: ContentKind,
) -> HashMap<String, InstalledContentMeta> {
    let mut map = HashMap::new();
    if let Ok(items) = list_installed_content(paths, profile_id, kind) {
        for item in items {
            if let Some(meta) = item.meta {
                map.insert(meta.project_id.to_ascii_lowercase(), meta);
            }
        }
    }
    map
}

fn render_inline_progress(ui: &mut egui::Ui, palette: &Palette, prog: &DownloadProgress) {
    ui.horizontal(|ui| {
        let frac = prog.fraction().unwrap_or_else(|| {
            // Smooth animated indeterminate progress when total size is unknown
            let t = ui.input(|i| i.time) as f32;
            0.15 + 0.7 * ((t * 1.4).sin().abs())
        });
        theme::term_progress_bar(ui, palette, frac, 150.0);
        if let Some(f) = prog.fraction() {
            ui.label(
                RichText::new(format!("{:.0}%", (f.clamp(0.0, 1.0)) * 100.0))
                    .monospace()
                    .size(11.0)
                    .strong()
                    .color(palette.focus),
            );
        } else {
            ui.spinner();
        }
        ui.add(
            egui::Label::new(
                RichText::new(format_dl_progress(prog))
                    .monospace()
                    .size(11.0)
                    .color(palette.ink_dim),
            )
            .truncate(),
        );
    });
}

fn icon_cache_path(paths: &AppPaths, url: &str) -> PathBuf {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    paths.icon_cache_dir().join(format!("{hash:016x}.img"))
}

fn decode_color_image(bytes: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(egui::ColorImage::from_rgba_unmultiplied(
        size,
        rgba.as_raw(),
    ))
}
