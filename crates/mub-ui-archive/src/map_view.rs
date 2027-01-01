use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, ColorImage, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, TextureHandle, TextureOptions, Vec2,
};
use mub_archive::export::Area;
use mub_archive::{
    ArchiveEngine, ArchiveRepoConfig, DimBounds, MapRenderer, MapStoreStatus, MapTileOutcome,
    MapView, MapWebServer, ProbeHit, QuickMap, StoreDay, clear_map_tile_cache,
    ingest_soho_to_map_with_progress, inspect_map_store, list_quick_maps, open_map_renderer,
    remove_quick_map, resolve_client_jar, start_map_web_server, sweep_map_thumbs,
};
use mub_core::{
    AppPaths, VersionManager, list_installed_client_jars, open_in_file_manager, open_url_in_browser,
};
use tokio::sync::mpsc;

use super::export_dialog::MapSource;
use super::{ArchiveAction, ArchiveBgEvent, ArchiveViewState, FolderPickTarget};
use mub_ui::format::format_bytes as fmt_bytes;
use mub_ui::theme::{self, ButtonTone, Palette};
use mub_ui::{AppCtx, ToastTone};

const MAX_IN_FLIGHT_TILES: usize = 6;
const MAX_CACHED_TEXTURES: usize = 420;
const TILE_PX: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MapLayerMode {
    #[default]
    Range,
    SingleLayer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MapCompareMode {
    #[default]
    DiffOverlay,
    SplitWipe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapPlayKind {
    Days,
    Layers,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TileKey {
    day: u32,
    base: Option<u32>,
    dim: String,
    lo: i32,
    hi: i32,
    ghost: bool,
    level: i32,
    x: i32,
    y: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RendererKey {
    store_dir: PathBuf,
    jar_path: PathBuf,
    packs: Vec<PathBuf>,
}

struct CachedTile {
    tex: Option<TextureHandle>,
    last_used: u64,
}

struct TileDrawTarget<'a> {
    painter: &'a egui::Painter,
    rect: Rect,
    renderer: &'a Arc<MapRenderer>,
}

enum TileFetchOutcome {
    Image(Vec<u8>),
    Empty,
    Cancelled,
    Error(String),
}

enum MapBgEvent {
    StatusLoaded {
        repo_id: String,
        status: MapStoreStatus,
    },
    RendererReady {
        repo_id: String,
        key: RendererKey,
        renderer: Arc<MapRenderer>,
        days: Vec<StoreDay>,
        dims: Vec<DimBounds>,
    },
    RendererError {
        repo_id: String,
        key: RendererKey,
        error: String,
    },
    DimsLoaded {
        repo_id: String,
        day: u32,
        dims: Vec<DimBounds>,
    },
    TileReady {
        epoch: u64,
        view_gen: u64,
        key: TileKey,
        outcome: TileFetchOutcome,
    },
    ProbeReady {
        seq: u64,
        x: i32,
        z: i32,
        current: Option<ProbeHit>,
        base: Option<ProbeHit>,
        base_label: Option<String>,
    },
    WebServerStarted {
        repo_id: String,
        url: String,
        port: u16,
        server: MapWebServer,
        open_browser: bool,
    },
    WebServerError(String),
    JarDownloaded {
        repo_id: String,
        version: String,
        jar_path: PathBuf,
    },
    JarDownloadError(String),
}

struct LastProbe {
    x: i32,
    z: i32,
    current: Option<ProbeHit>,
    base: Option<ProbeHit>,
    base_label: Option<String>,
}

pub struct MapViewState {
    /// Showing the Quick maps library instead of the selected repository.
    pub(super) quick_mode: bool,
    pub(super) quick_selected: Option<String>,
    pub(super) quick_jar: Option<PathBuf>,
    pub(super) quick_packs: Vec<PathBuf>,
    quick_maps: Vec<QuickMap>,
    quick_listed: bool,
    quick_confirm_delete: bool,
    open_web_when_ready: bool,
    /// Bumped whenever the shown store changes, so late tiles of the old one are dropped.
    epoch: u64,

    active_repo_id: Option<String>,
    status: Option<MapStoreStatus>,
    status_loading: bool,

    renderer_key: Option<RendererKey>,
    loading_renderer_key: Option<RendererKey>,
    renderer: Option<Arc<MapRenderer>>,
    renderer_error: Option<String>,

    days: Vec<StoreDay>,
    dims: Vec<DimBounds>,
    selected_day_idx: usize,
    compare_day: Option<u32>,
    compare_mode: MapCompareMode,
    split_ratio: f32,
    dragging_split: bool,

    dim: String,
    layer_mode: MapLayerMode,
    lo: i32,
    hi: i32,
    ghost: bool,

    cx: f64,
    cz: f64,
    scale: f64,
    fitted_dim: Option<String>,

    tiles: HashMap<TileKey, CachedTile>,
    tile_clock: u64,
    in_flight: HashSet<TileKey>,
    last_complete_view: Option<(MapView, i32)>,
    view_gen: u64,
    active_cancel: Arc<AtomicBool>,
    active_view_sig: Option<(MapView, Option<u32>, MapCompareMode, i32)>,
    dims_loading: bool,
    loading_started_at: Option<Instant>,
    last_tile_error: Option<String>,
    slider_debounce_until: Option<Instant>,
    cache_dirty: bool,
    last_cache_refresh: Option<Instant>,

    playing: Option<MapPlayKind>,
    last_play_step: Instant,
    last_missing_count: usize,

    /// Dragging on the map selects instead of panning.
    select_mode: bool,
    selection: Option<Area>,
    /// Block where the running selection drag began.
    drag_from: Option<(i32, i32)>,

    hover_world: Option<(i32, i32)>,
    hover_changed_at: Instant,
    pending_probe_pos: Option<(i32, i32)>,
    probe_seq: u64,
    last_probe: Option<LastProbe>,

    web_server: Option<MapWebServer>,
    web_server_repo_id: Option<String>,
    web_server_url: Option<String>,
    web_server_port: Option<u16>,
    web_starting: bool,

    downloading_jar: bool,
    pending_jump_day: Option<String>,
    pending_jump_base: Option<String>,
    installed_jars_cache: Vec<(String, PathBuf)>,
    installed_jars_checked_at: Option<Instant>,

    tx: mpsc::UnboundedSender<MapBgEvent>,
    rx: mpsc::UnboundedReceiver<MapBgEvent>,
}

impl Default for MapViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MapViewState {
    fn drop(&mut self) {
        self.stop_web_server();
    }
}

impl MapViewState {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            quick_mode: false,
            quick_selected: None,
            quick_jar: None,
            quick_packs: Vec::new(),
            quick_maps: Vec::new(),
            quick_listed: false,
            quick_confirm_delete: false,
            open_web_when_ready: false,
            epoch: 0,
            active_repo_id: None,
            status: None,
            status_loading: false,
            renderer_key: None,
            loading_renderer_key: None,
            renderer: None,
            renderer_error: None,
            days: Vec::new(),
            dims: Vec::new(),
            selected_day_idx: 0,
            compare_day: None,
            compare_mode: MapCompareMode::DiffOverlay,
            split_ratio: 0.5,
            dragging_split: false,
            dim: "minecraft:overworld".to_string(),
            layer_mode: MapLayerMode::Range,
            lo: -64,
            hi: 319,
            ghost: true,
            cx: 0.0,
            cz: 0.0,
            scale: 0.5,
            fitted_dim: None,
            tiles: HashMap::new(),
            tile_clock: 0,
            in_flight: HashSet::new(),
            last_complete_view: None,
            view_gen: 0,
            active_cancel: Arc::new(AtomicBool::new(false)),
            active_view_sig: None,
            dims_loading: false,
            loading_started_at: None,
            last_tile_error: None,
            slider_debounce_until: None,
            cache_dirty: false,
            last_cache_refresh: None,
            playing: None,
            last_play_step: Instant::now(),
            last_missing_count: 1,
            select_mode: false,
            selection: None,
            drag_from: None,
            hover_world: None,
            hover_changed_at: Instant::now(),
            pending_probe_pos: None,
            probe_seq: 0,
            last_probe: None,
            web_server: None,
            web_server_repo_id: None,
            web_server_url: None,
            web_server_port: None,
            web_starting: false,
            downloading_jar: false,
            pending_jump_day: None,
            pending_jump_base: None,
            installed_jars_cache: Vec::new(),
            installed_jars_checked_at: None,
            tx,
            rx,
        }
    }

    pub fn stop_web_server(&mut self) {
        if let Some(mut srv) = self.web_server.take() {
            srv.stop();
        }
        self.web_server_repo_id = None;
        self.web_server_url = None;
        self.web_server_port = None;
        self.web_starting = false;
    }

    /// Release open block-store handles so cached map directories can be removed on Windows.
    pub fn release_store_handles(&mut self, archive_maps: bool, quick_maps: bool) {
        let drop_loaded = (archive_maps && !self.quick_mode) || (quick_maps && self.quick_mode);
        if quick_maps {
            self.quick_maps.clear();
            self.quick_listed = false;
            self.quick_selected = None;
            self.quick_confirm_delete = false;
        }
        if drop_loaded {
            if self.active_repo_id.is_none() {
                self.active_repo_id = Some(String::new());
            }
            self.invalidate_for_repo(None);
        }
    }

    pub fn invalidate_for_repo(&mut self, repo_id: Option<&str>) {
        if self.active_repo_id.as_deref() == repo_id {
            return;
        }
        self.stop_web_server();
        self.active_cancel.store(true, Ordering::Relaxed);
        self.active_cancel = Arc::new(AtomicBool::new(false));
        self.view_gen += 1;
        self.epoch += 1;
        self.probe_seq += 1;
        self.active_repo_id = repo_id.map(str::to_string);
        self.status = None;
        self.status_loading = false;
        self.renderer_key = None;
        self.loading_renderer_key = None;
        self.renderer = None;
        self.renderer_error = None;
        self.days.clear();
        self.dims.clear();
        self.dims_loading = false;
        self.selected_day_idx = 0;
        self.compare_day = None;
        self.tiles.clear();
        self.in_flight.clear();
        self.last_complete_view = None;
        self.active_view_sig = None;
        self.loading_started_at = None;
        self.last_tile_error = None;
        self.slider_debounce_until = None;
        self.cache_dirty = false;
        self.fitted_dim = None;
        self.last_probe = None;
        self.playing = None;
        self.selection = None;
        self.select_mode = false;
        self.drag_from = None;
    }

    pub fn refresh_status(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        repo: &ArchiveRepoConfig,
    ) {
        if self.status_loading {
            return;
        }
        self.status_loading = true;
        let repo_id = repo.id.clone();
        let store_dir = repo.effective_map_store_dir(paths);
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let status = tokio::task::spawn_blocking(move || inspect_map_store(&store_dir))
                .await
                .unwrap_or_else(|_| MapStoreStatus {
                    store_dir: PathBuf::new(),
                    exists: false,
                    days: Vec::new(),
                    db_bytes: 0,
                    cache_bytes: 0,
                });
            let _ = tx.send(MapBgEvent::StatusLoaded { repo_id, status });
            ctx_c.request_repaint();
        });
    }

    pub fn on_store_updated(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        repo: &ArchiveRepoConfig,
    ) {
        self.active_cancel.store(true, Ordering::Relaxed);
        self.active_cancel = Arc::new(AtomicBool::new(false));
        self.view_gen += 1;
        self.tiles.clear();
        self.in_flight.clear();
        self.last_complete_view = None;
        self.active_view_sig = None;
        self.last_tile_error = None;
        if let Some(renderer) = self.renderer.clone() {
            renderer.reload_sources();
            if let Ok(days) = renderer.days() {
                let prev_day = self.current_day_num();
                self.days = days;
                if let Some(prev) = prev_day
                    && let Some(idx) = self.days.iter().position(|d| d.day == prev)
                {
                    self.selected_day_idx = idx;
                } else {
                    self.selected_day_idx = self.days.len().saturating_sub(1);
                }
                self.apply_pending_jump();
                if let Some(day) = self.current_day_num() {
                    self.spawn_load_dims(rt, ctx, &repo.id, renderer, day);
                }
            }
        }
        self.status_loading = false;
        self.refresh_status(rt, ctx, paths, repo);
    }

    /// Select a freshly made quick map and open its web view.
    pub(super) fn show_quick_map(&mut self, paths: &AppPaths, name: String) {
        self.quick_mode = true;
        self.quick_maps = list_quick_maps(paths);
        self.quick_listed = true;
        self.quick_selected = Some(name);
        self.open_web_when_ready = true;
    }

    /// Days were appended to the store. Loaded tiles stay valid.
    pub(super) fn on_days_added(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        paths: &AppPaths,
        repo: &ArchiveRepoConfig,
    ) {
        if let Some(renderer) = self.renderer.clone()
            && let Ok(days) = renderer.days()
        {
            let follow = self.selected_day_idx + 1 >= self.days.len();
            let previous = self.current_day_num();
            self.days = days;
            let kept = previous.and_then(|p| self.days.iter().position(|d| d.day == p));
            self.selected_day_idx = match kept {
                Some(idx) if !follow => idx,
                _ => self.days.len().saturating_sub(1),
            };
            if let Some(day) = self.current_day_num() {
                self.spawn_load_dims(rt, ctx, &repo.id, renderer, day);
            }
        }
        self.refresh_status(rt, ctx, paths, repo);
    }

    pub fn jump_to_compare(&mut self, day_snap: &str, base_snap: Option<&str>) {
        self.pending_jump_day = Some(day_snap.to_string());
        self.pending_jump_base = base_snap.map(str::to_string);
        self.apply_pending_jump();
    }

    fn apply_pending_jump(&mut self) {
        if self.days.is_empty() {
            return;
        }
        if let Some(target_snap) = self.pending_jump_day.take()
            && let Some(idx) = self
                .days
                .iter()
                .position(|d| d.snapshot.eq_ignore_ascii_case(&target_snap))
        {
            self.selected_day_idx = idx;
        }
        if let Some(base_snap) = self.pending_jump_base.take() {
            self.compare_day = self
                .days
                .iter()
                .find(|d| d.snapshot.eq_ignore_ascii_case(&base_snap))
                .map(|d| d.day);
        }
    }

    fn current_day(&self) -> Option<&StoreDay> {
        self.days.get(self.selected_day_idx)
    }

    fn current_day_num(&self) -> Option<u32> {
        self.current_day().map(|d| d.day)
    }

    fn current_view(&self) -> Option<MapView> {
        let day = self.current_day_num()?;
        let hi = self.hi;
        let lo = if self.layer_mode == MapLayerMode::SingleLayer {
            hi
        } else {
            self.lo.min(hi)
        };
        Some(MapView {
            day,
            base: None,
            dim: self.dim.clone(),
            lo,
            hi,
            ghost: self.layer_mode == MapLayerMode::SingleLayer && self.ghost,
        })
    }

    /// The block under a point of the canvas.
    fn block_at(&self, canvas: Rect, pos: Pos2) -> (i32, i32) {
        let at = |c: f64, from_middle: f32| (c + from_middle as f64 / self.scale).floor() as i32;
        (
            at(self.cx, pos.x - canvas.center().x),
            at(self.cz, pos.y - canvas.center().y),
        )
    }

    fn screen_rect(&self, canvas: Rect, area: Area) -> Rect {
        let at = |x: i32, z: i32| {
            canvas.center()
                + Vec2::new(
                    ((x as f64 - self.cx) * self.scale) as f32,
                    ((z as f64 - self.cz) * self.scale) as f32,
                )
        };
        Rect::from_min_max(at(area.x0, area.z0), at(area.x1 + 1, area.z1 + 1))
    }

    fn default_heights_for_dim(dim: &str) -> (i32, i32, i32) {
        if dim == "minecraft:overworld" {
            (-64, 319, 319)
        } else if dim == "minecraft:the_nether" {
            (0, 255, 120)
        } else {
            (0, 255, 255)
        }
    }

    fn reset_heights_for_dim(&mut self) {
        let (min_y, max_y, default_hi) = Self::default_heights_for_dim(&self.dim);
        self.lo = min_y;
        self.hi = if self.layer_mode == MapLayerMode::SingleLayer {
            63.clamp(min_y, max_y)
        } else {
            default_hi
        };
    }

    fn fit_current_dim(&mut self, canvas_size: Vec2) {
        let Some(bounds) = self.dims.iter().find(|d| d.dim == self.dim) else {
            return;
        };
        self.cx = (bounds.min_rx + bounds.max_rx + 1) as f64 * 256.0;
        self.cz = (bounds.min_rz + bounds.max_rz + 1) as f64 * 256.0;
        let span_x = ((bounds.max_rx - bounds.min_rx + 1).max(1) as f64) * 512.0;
        let span_z = ((bounds.max_rz - bounds.min_rz + 1).max(1) as f64) * 512.0;
        let w = (canvas_size.x as f64).max(200.0);
        let h = (canvas_size.y as f64).max(200.0);
        self.scale = (w / span_x).min(h / span_z).clamp(1.0 / 128.0, 16.0);
        self.fitted_dim = Some(self.dim.clone());
    }

    fn deep_link_url(&self) -> Option<String> {
        let base_url = self.web_server_url.as_deref()?;
        let v = self.current_view()?;
        let mode = if self.layer_mode == MapLayerMode::SingleLayer {
            "layer"
        } else {
            "range"
        };
        let dim_enc = v.dim.replace(':', "%3A");
        let mut qs = format!(
            "{base_url}?d={}&dim={dim_enc}&mode={mode}&lo={}&hi={}&g={}&cx={:.1}&cz={:.1}&scale={:.4}",
            v.day,
            v.lo,
            v.hi,
            i32::from(v.ghost),
            self.cx,
            self.cz,
            self.scale,
        );
        if let Some(base) = self.compare_day
            && base != v.day
        {
            qs.push_str(&format!("&base={base}"));
            if self.compare_mode == MapCompareMode::SplitWipe {
                qs.push_str("&cmp=split");
            }
        }
        Some(qs)
    }

    fn spawn_load_renderer(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        repo_id: &str,
        key: RendererKey,
    ) {
        if self.loading_renderer_key.as_ref() == Some(&key) {
            return;
        }
        self.loading_renderer_key = Some(key.clone());
        self.renderer_error = None;
        let repo_id = repo_id.to_string();
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let key_c = key.clone();
            let res = tokio::task::spawn_blocking(move || {
                let renderer = open_map_renderer(&key_c.store_dir, &key_c.jar_path, &key_c.packs)
                    .map_err(|e| e.to_string())?;
                let days = renderer.days().map_err(|e| e.to_string())?;
                let dims = if let Some(last) = days.last() {
                    renderer.dims(last.day).unwrap_or_default()
                } else {
                    Vec::new()
                };
                Ok::<_, String>((renderer, days, dims))
            })
            .await;

            match res {
                Ok(Ok((renderer, days, dims))) => {
                    let _ = tx.send(MapBgEvent::RendererReady {
                        repo_id,
                        key,
                        renderer,
                        days,
                        dims,
                    });
                }
                Ok(Err(err)) => {
                    let _ = tx.send(MapBgEvent::RendererError {
                        repo_id,
                        key,
                        error: err,
                    });
                }
                Err(e) => {
                    let _ = tx.send(MapBgEvent::RendererError {
                        repo_id,
                        key,
                        error: format!("Map renderer task panicked: {e}"),
                    });
                }
            }
            ctx_c.request_repaint();
        });
    }

    fn spawn_load_dims(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        repo_id: &str,
        renderer: Arc<MapRenderer>,
        day: u32,
    ) {
        self.dims_loading = true;
        let repo_id = repo_id.to_string();
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let dims = tokio::task::spawn_blocking(move || renderer.dims(day).unwrap_or_default())
                .await
                .unwrap_or_default();
            let _ = tx.send(MapBgEvent::DimsLoaded { repo_id, day, dims });
            ctx_c.request_repaint();
        });
    }

    fn spawn_start_web_server(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        repo_id: &str,
        renderer: Arc<MapRenderer>,
        store_dir: PathBuf,
        open_browser: bool,
    ) {
        if self.web_starting {
            return;
        }
        self.web_starting = true;
        let repo_id = repo_id.to_string();
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let store_c = store_dir.clone();
            let res = tokio::task::spawn_blocking(move || {
                start_map_web_server(renderer, store_c, Some(8123), 10)
            })
            .await;
            match res {
                Ok(Ok(srv)) => {
                    let url = srv.url();
                    let port = srv.port();
                    let _ = tx.send(MapBgEvent::WebServerStarted {
                        repo_id,
                        url,
                        port,
                        server: srv,
                        open_browser,
                    });
                }
                Ok(Err(e)) => {
                    let _ = tx.send(MapBgEvent::WebServerError(e.to_string()));
                }
                Err(e) => {
                    let _ = tx.send(MapBgEvent::WebServerError(format!(
                        "Web view server task panicked: {e}"
                    )));
                }
            }
            ctx_c.request_repaint();
        });
    }

    fn drain_events(
        &mut self,
        ctx: &egui::Context,
        repo_id: &str,
        actions: &mut Vec<ArchiveAction>,
    ) -> Option<PathBuf> {
        let mut downloaded_jar: Option<PathBuf> = None;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                MapBgEvent::StatusLoaded {
                    repo_id: ev_repo,
                    status,
                } => {
                    if ev_repo == repo_id {
                        self.status_loading = false;
                        self.status = Some(status);
                    }
                }
                MapBgEvent::RendererReady {
                    repo_id: ev_repo,
                    key,
                    renderer,
                    days,
                    dims,
                } => {
                    if ev_repo != repo_id {
                        continue;
                    }
                    self.loading_renderer_key = None;
                    self.renderer_key = Some(key);
                    self.renderer = Some(renderer);
                    self.renderer_error = None;
                    self.days = days;
                    self.selected_day_idx = self.days.len().saturating_sub(1);
                    self.dims = dims;
                    if !self.dims.iter().any(|d| d.dim == self.dim) {
                        if let Some(ow) = self.dims.iter().find(|d| d.dim == "minecraft:overworld")
                        {
                            self.dim = ow.dim.clone();
                        } else if let Some(first) = self.dims.first() {
                            self.dim = first.dim.clone();
                        }
                        self.reset_heights_for_dim();
                    }
                    self.fitted_dim = None;
                    self.tiles.clear();
                    self.in_flight.clear();
                    self.last_complete_view = None;
                    self.apply_pending_jump();
                }
                MapBgEvent::RendererError {
                    repo_id: ev_repo,
                    key,
                    error,
                } => {
                    if ev_repo != repo_id {
                        continue;
                    }
                    if self.loading_renderer_key.as_ref() == Some(&key) {
                        self.loading_renderer_key = None;
                    }
                    self.renderer = None;
                    self.renderer_key = None;
                    self.renderer_error = Some(error);
                }
                MapBgEvent::DimsLoaded {
                    repo_id: ev_repo,
                    day,
                    dims,
                } => {
                    if ev_repo == repo_id && self.current_day_num() == Some(day) {
                        self.dims_loading = false;
                        if !dims.is_empty() {
                            self.dims = dims;
                            if !self.dims.iter().any(|d| d.dim == self.dim)
                                && let Some(first) = self.dims.first()
                            {
                                self.dim = first.dim.clone();
                                self.reset_heights_for_dim();
                                self.fitted_dim = None;
                            }
                        }
                    }
                }
                MapBgEvent::TileReady {
                    epoch,
                    view_gen,
                    key,
                    outcome,
                } => {
                    if epoch != self.epoch {
                        continue;
                    }
                    if view_gen == self.view_gen {
                        self.in_flight.remove(&key);
                    }
                    let rgba = match outcome {
                        TileFetchOutcome::Cancelled => continue,
                        TileFetchOutcome::Error(err) => {
                            if view_gen == self.view_gen {
                                self.last_tile_error = Some(err);
                            }
                            continue;
                        }
                        TileFetchOutcome::Empty => None,
                        TileFetchOutcome::Image(bytes) => {
                            self.cache_dirty = true;
                            Some(bytes)
                        }
                    };
                    let tex = rgba.and_then(|bytes| {
                        if bytes.len() != TILE_PX * TILE_PX * 4 {
                            return None;
                        }
                        let image = ColorImage::from_rgba_unmultiplied([TILE_PX, TILE_PX], &bytes);
                        let name = format!(
                            "claudius_{}_{}_{}_{}_{}_{}_{}_{}_{}",
                            key.dim,
                            key.day,
                            key.base.unwrap_or(0),
                            key.lo,
                            key.hi,
                            u8::from(key.ghost),
                            key.level,
                            key.x,
                            key.y
                        );
                        Some(ctx.load_texture(name, image, TextureOptions::NEAREST))
                    });
                    self.tile_clock += 1;
                    self.tiles.insert(
                        key,
                        CachedTile {
                            tex,
                            last_used: self.tile_clock,
                        },
                    );
                    while self.tiles.len() > MAX_CACHED_TEXTURES {
                        if let Some(oldest) = self
                            .tiles
                            .iter()
                            .min_by_key(|(_, v)| v.last_used)
                            .map(|(k, _)| k.clone())
                        {
                            self.tiles.remove(&oldest);
                        } else {
                            break;
                        }
                    }
                }
                MapBgEvent::ProbeReady {
                    seq,
                    x,
                    z,
                    current,
                    base,
                    base_label,
                } => {
                    if seq == self.probe_seq {
                        self.last_probe = Some(LastProbe {
                            x,
                            z,
                            current,
                            base,
                            base_label,
                        });
                    }
                }
                MapBgEvent::WebServerStarted {
                    repo_id: ev_repo,
                    url,
                    port,
                    mut server,
                    open_browser,
                } => {
                    self.web_starting = false;
                    if ev_repo != repo_id {
                        server.stop();
                        continue;
                    }
                    self.stop_web_server();
                    self.web_server = Some(server);
                    self.web_server_repo_id = Some(ev_repo);
                    self.web_server_url = Some(url.clone());
                    self.web_server_port = Some(port);
                    let target = self.deep_link_url().unwrap_or(url);
                    if open_browser {
                        if let Err(e) = open_url_in_browser(&target) {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                format!("Web view running at {target}, but browser failed: {e}"),
                            ));
                        } else {
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Mr,
                                format!("Opened Claudius Web View at {target}"),
                            ));
                        }
                    }
                }
                MapBgEvent::WebServerError(err) => {
                    self.web_starting = false;
                    actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                }
                MapBgEvent::JarDownloaded {
                    repo_id: ev_repo,
                    version,
                    jar_path,
                } => {
                    self.downloading_jar = false;
                    self.installed_jars_checked_at = None;
                    if ev_repo == repo_id {
                        downloaded_jar = Some(jar_path.clone());
                        actions.push(ArchiveAction::Toast(
                            ToastTone::Mr,
                            format!(
                                "Downloaded Minecraft {version} client JAR ({})",
                                jar_path.display()
                            ),
                        ));
                    }
                }
                MapBgEvent::JarDownloadError(err) => {
                    self.downloading_jar = false;
                    actions.push(ArchiveAction::Toast(ToastTone::Danger, err));
                }
            }
        }
        downloaded_jar
    }

    fn request_tile(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        renderer: &Arc<MapRenderer>,
        key: TileKey,
    ) -> Option<&TextureHandle> {
        if let Some(entry) = self.tiles.get_mut(&key) {
            self.tile_clock += 1;
            entry.last_used = self.tile_clock;
            return entry.tex.as_ref();
        }
        if self.in_flight.contains(&key) || self.in_flight.len() >= MAX_IN_FLIGHT_TILES {
            return None;
        }
        self.in_flight.insert(key.clone());
        let view = MapView {
            day: key.day,
            base: key.base,
            dim: key.dim.clone(),
            lo: key.lo,
            hi: key.hi,
            ghost: key.ghost,
        };
        let r = Arc::clone(renderer);
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        let level = key.level;
        let epoch = self.epoch;
        let view_gen = self.view_gen;
        let cancel = Arc::clone(&self.active_cancel);
        let x = key.x;
        let y = key.y;
        rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                r.tile_rgba_cancellable(&view, level, x, y, &cancel)
                    .map_err(|e| e.to_string())
            })
            .await;
            let outcome = match res {
                Ok(Ok(MapTileOutcome::Ready(Some(bytes)))) => TileFetchOutcome::Image(bytes),
                Ok(Ok(MapTileOutcome::Ready(None))) => TileFetchOutcome::Empty,
                Ok(Ok(MapTileOutcome::Cancelled)) => TileFetchOutcome::Cancelled,
                Ok(Err(err)) => TileFetchOutcome::Error(err),
                Err(e) => TileFetchOutcome::Error(format!("Tile render task panicked: {e}")),
            };
            let _ = tx.send(MapBgEvent::TileReady {
                epoch,
                view_gen,
                key,
                outcome,
            });
            ctx_c.request_repaint();
        });
        None
    }

    fn tile_level(scale: f64, max_level: i32) -> i32 {
        let z = scale.log2();
        if z >= 1.5 && max_level >= 2 {
            (z.round() as i32).clamp(2, max_level.min(4))
        } else {
            ((z - 0.25).ceil() as i32).clamp(-7, 0)
        }
    }

    fn visible_tile_coords(&self, rect: Rect, level: i32) -> (f64, f64, f64, f32, Vec<(i32, i32)>) {
        let blocks = 512.0 * 2.0_f64.powi(-level);
        let size_px = (blocks * self.scale) as f32;
        let left_w = self.cx - (rect.width() as f64 * 0.5) / self.scale;
        let top_w = self.cz - (rect.height() as f64 * 0.5) / self.scale;
        let right_w = left_w + (rect.width() as f64) / self.scale;
        let bottom_w = top_w + (rect.height() as f64) / self.scale;

        let ty0 = (top_w / blocks).floor() as i32;
        let ty1 = (bottom_w / blocks).ceil() as i32;
        let tx0 = (left_w / blocks).floor() as i32;
        let tx1 = (right_w / blocks).ceil() as i32;

        let mut list: Vec<(i32, i32, f64)> = Vec::new();
        for ty in ty0..ty1 {
            for tx in tx0..tx1 {
                if tx.abs() > 100_000 || ty.abs() > 100_000 {
                    continue;
                }
                let dist = ((tx as f64 + 0.5) * blocks - self.cx)
                    .hypot((ty as f64 + 0.5) * blocks - self.cz);
                list.push((tx, ty, dist));
            }
        }
        list.sort_by(|a, b| a.2.total_cmp(&b.2));
        let coords = list.into_iter().map(|(tx, ty, _)| (tx, ty)).collect();
        (blocks, left_w, top_w, size_px, coords)
    }

    /// Paint cached tiles only — never schedules new background renders (used for previous-day underlay).
    fn draw_cached_tiles_only(
        &mut self,
        painter: &egui::Painter,
        rect: Rect,
        view: &MapView,
        level: i32,
    ) {
        let (blocks, left_w, top_w, size_px, coords) = self.visible_tile_coords(rect, level);
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        for (tx, ty) in coords {
            let key = TileKey {
                day: view.day,
                base: view.base,
                dim: view.dim.clone(),
                lo: view.lo,
                hi: view.hi,
                ghost: view.ghost,
                level,
                x: tx,
                y: ty,
            };
            if let Some(entry) = self.tiles.get_mut(&key) {
                self.tile_clock += 1;
                entry.last_used = self.tile_clock;
                if let Some(ref tex) = entry.tex {
                    let screen_x =
                        rect.left() + ((tx as f64 * blocks - left_w) * self.scale).floor() as f32;
                    let screen_y =
                        rect.top() + ((ty as f64 * blocks - top_w) * self.scale).floor() as f32;
                    let tile_rect = Rect::from_min_size(
                        Pos2::new(screen_x, screen_y),
                        Vec2::splat(size_px.ceil().max(1.0)),
                    );
                    painter.image(tex.id(), tile_rect, uv, Color32::WHITE);
                }
            }
        }
    }

    fn draw_tile_layer(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        target: TileDrawTarget<'_>,
        view: &MapView,
        level: i32,
        paint_placeholder: bool,
    ) -> (usize, usize, usize) {
        let (blocks, left_w, top_w, size_px, coords) = self.visible_tile_coords(target.rect, level);
        let TileDrawTarget {
            painter,
            rect,
            renderer,
        } = target;

        let total = coords.len();
        let mut ready = 0usize;
        let mut missing = 0usize;
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        for (tx, ty) in coords {
            let key = TileKey {
                day: view.day,
                base: view.base,
                dim: view.dim.clone(),
                lo: view.lo,
                hi: view.hi,
                ghost: view.ghost,
                level,
                x: tx,
                y: ty,
            };
            let screen_x =
                rect.left() + ((tx as f64 * blocks - left_w) * self.scale).floor() as f32;
            let screen_y = rect.top() + ((ty as f64 * blocks - top_w) * self.scale).floor() as f32;
            let tile_rect = Rect::from_min_size(
                Pos2::new(screen_x, screen_y),
                Vec2::splat(size_px.ceil().max(1.0)),
            );

            let already_done = self.tiles.contains_key(&key);
            if let Some(tex) = self.request_tile(rt, ctx, renderer, key) {
                painter.image(tex.id(), tile_rect, uv, Color32::WHITE);
                ready += 1;
            } else if already_done {
                ready += 1;
            } else {
                missing += 1;
                if paint_placeholder {
                    painter.rect_stroke(
                        tile_rect,
                        CornerRadius::ZERO,
                        Stroke::new(1.0_f32, Color32::from_white_alpha(18)),
                        StrokeKind::Inside,
                    );
                }
            }
        }
        (total, ready, missing)
    }

    pub(super) fn on_cache_cleared(&mut self) {
        self.active_cancel.store(true, Ordering::Relaxed);
        self.active_cancel = Arc::new(AtomicBool::new(false));
        self.view_gen += 1;
        self.tiles.clear();
        self.in_flight.clear();
        self.last_complete_view = None;
        self.active_view_sig = None;
        self.last_tile_error = None;
        self.cache_dirty = false;
        self.status = None;
    }

    pub(super) fn clear_renderer_error(&mut self) {
        self.renderer_error = None;
    }
}

impl ArchiveViewState {
    pub(super) fn ui_map_view_tab(
        &mut self,
        ui: &mut egui::Ui,
        app: &AppCtx<'_>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let ctx = &ui.ctx().clone();
        let palette = app.palette;
        let rt = app.rt;
        let paths = app.paths;

        self.ui_map_source_row(ui, ctx, palette, rt, paths, actions);

        let Some(mut repo) = self.map_target(paths) else {
            self.map_view.invalidate_for_repo(None);
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(
                        "No quick map selected. Add a world folder or .zip to make a web map of it.",
                    )
                    .monospace()
                    .size(11.5)
                    .color(palette.ink_dim),
                );
            });
            return;
        };
        // Only a Soho repository can be backfilled from its backups.
        let can_build = !self.map_view.quick_mode && repo.engine == ArchiveEngine::Soho;

        let shown = self.map_view.active_repo_id.as_deref() == Some(repo.id.as_str());
        self.map_view.invalidate_for_repo(Some(&repo.id));
        if !shown {
            self.map_view.selection = repo
                .map_selection
                .map(|[x0, z0, x1, z1]| Area::new(x0, z0, x1, z1));
        }
        if let Some(jar_path) = self.map_view.drain_events(ctx, &repo.id, actions) {
            repo.map_jar_path = Some(jar_path);
            self.save_repo_map_config(&repo, paths);
            self.map_view.clear_renderer_error();
        }

        if self.map_view.status.is_none() && !self.map_view.status_loading {
            self.map_view.refresh_status(rt, ctx, paths, &repo);
        }

        // Refresh installed client JAR list periodically (every 3 seconds).
        let should_scan_jars = self
            .map_view
            .installed_jars_checked_at
            .is_none_or(|t| t.elapsed() > Duration::from_secs(3));
        if should_scan_jars {
            self.map_view.installed_jars_cache = list_installed_client_jars(paths);
            self.map_view.installed_jars_checked_at = Some(Instant::now());
        }

        let store_dir = repo.effective_map_store_dir(paths);
        let status = self.map_view.status.clone();
        let stored_days_count = status.as_ref().map(|s| s.days.len()).unwrap_or(0);
        let stored_snaps: HashSet<String> = status
            .as_ref()
            .map(|s| s.days.iter().map(|d| d.snapshot.clone()).collect())
            .unwrap_or_default();
        let pending_new_count = if can_build {
            self.snapshots
                .iter()
                .filter(|s| !stored_snaps.contains(&s.id))
                .count()
        } else {
            0
        };

        let resolved_jar = resolve_client_jar(paths, repo.map_jar_path.as_deref());

        // Auto-save newly detected JAR if repo has none configured yet.
        if repo.map_jar_path.is_none()
            && let Some(first_jar) = self
                .map_view
                .installed_jars_cache
                .first()
                .map(|(_, p)| p.clone())
        {
            repo.map_jar_path = Some(first_jar);
            self.save_repo_map_config(&repo, paths);
        }

        // Ensure Renderer is loaded when store has >= 1 day and we have a client JAR.
        if stored_days_count > 0
            && let Some(ref jar_path) = resolved_jar
        {
            let desired_key = RendererKey {
                store_dir: store_dir.clone(),
                jar_path: jar_path.clone(),
                packs: repo.map_resource_packs.clone(),
            };
            if self.map_view.renderer_key.as_ref() != Some(&desired_key)
                && self.map_view.renderer_error.is_none()
            {
                self.map_view
                    .spawn_load_renderer(rt, ctx, &repo.id, desired_key);
            }
        }

        if self.map_view.open_web_when_ready
            && self.map_view.web_server.is_none()
            && let Some(renderer) = self.map_view.renderer.clone()
        {
            self.map_view.open_web_when_ready = false;
            self.map_view.spawn_start_web_server(
                rt,
                ctx,
                &repo.id,
                renderer,
                store_dir.clone(),
                true,
            );
        }

        self.open_requested_export(app, ctx, &repo, resolved_jar.as_deref(), actions);

        // 1. Top Control Strip: Store Status + Build/Update + JAR + Web View
        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                theme::section_header(ui, palette, "CLAUDIUS MAP & COMPARE", palette.focus);

                if let Some(ref st) = status {
                    theme::term_badge_bordered(
                        ui,
                        &format!("{} DAY(S)", st.days.len()),
                        palette.mr,
                        palette.bg,
                        palette.mr,
                    );
                    if st.exists {
                        theme::term_badge_bordered(
                            ui,
                            &format!(
                                "DB {} · CACHE {}",
                                fmt_bytes(st.db_bytes),
                                fmt_bytes(st.cache_bytes)
                            ),
                            palette.ink_dim,
                            palette.bg,
                            palette.border_hi,
                        );
                    }
                }

                if pending_new_count > 0 {
                    theme::term_badge(
                        ui,
                        &format!("+{pending_new_count} NEW"),
                        palette.on_focus,
                        palette.warn,
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Web View controls
                    if self.map_view.web_server.is_some() {
                        if theme::term_button(ui, palette, "STOP WEB", ButtonTone::Danger).clicked()
                        {
                            self.map_view.stop_web_server();
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Warn,
                                "Stopped Claudius web view server".into(),
                            ));
                        }
                        if theme::term_button(ui, palette, "COPY URL", ButtonTone::Secondary)
                            .clicked()
                            && let Some(url) = self.map_view.deep_link_url()
                        {
                            ctx.copy_text(url.clone());
                            actions.push(ArchiveAction::Toast(
                                ToastTone::Focus,
                                format!("Copied {url}"),
                            ));
                        }
                        let port_lbl = format!(
                            "OPEN WEB VIEW :{}",
                            self.map_view.web_server_port.unwrap_or(8123)
                        );
                        if theme::term_button(ui, palette, &port_lbl, ButtonTone::Cta).clicked()
                            && let Some(url) = self.map_view.deep_link_url()
                        {
                            let _ = open_url_in_browser(&url);
                        }
                    } else {
                        let can_web =
                            self.map_view.renderer.is_some() && !self.map_view.web_starting;
                        let lbl = if self.map_view.web_starting {
                            "STARTING WEB..."
                        } else {
                            "OPEN WEB VIEW"
                        };
                        let btn = theme::term_button(
                            ui,
                            palette,
                            lbl,
                            if can_web {
                                ButtonTone::Cta
                            } else {
                                ButtonTone::Subtle
                            },
                        )
                        .on_hover_text("Start local Claudius HTTP viewer and open in browser");
                        if btn.clicked()
                            && can_web
                            && let Some(ref renderer) = self.map_view.renderer
                        {
                            self.map_view.spawn_start_web_server(
                                rt,
                                ctx,
                                &repo.id,
                                Arc::clone(renderer),
                                store_dir.clone(),
                                true,
                            );
                        }
                    }

                    // Backfill every Soho backup into the map
                    // A map file with days still missing was started before, even with no day finished.
                    let started = status.as_ref().is_some_and(|s| s.exists);
                    let build_label = if started && pending_new_count > 0 {
                        "CONTINUE BUILD"
                    } else {
                        "BUILD FULL MAP"
                    };
                    if can_build
                        && theme::term_button(ui, palette, build_label, ButtonTone::Focus)
                            .on_hover_text(
                                "Add every Soho backup that is not on the map yet. It can be paused or stopped and continued later.",
                            )
                            .clicked()
                        && !self.job_running
                    {
                        self.spawn_map_ingest(rt, ctx, &repo, store_dir.clone(), actions);
                    }

                    // Pre-render thumbs
                    if stored_days_count > 0
                        && resolved_jar.is_some()
                        && theme::term_button(
                            ui,
                            palette,
                            "PRE-RENDER THUMBS",
                            ButtonTone::Secondary,
                        )
                        .on_hover_text(
                            "Pre-render single-layer overview thumbnails for faster Y scrubbing",
                        )
                        .clicked()
                        && !self.job_running
                        && let Some(ref jar) = resolved_jar
                    {
                        self.spawn_map_sweep(
                            rt,
                            ctx,
                            store_dir.clone(),
                            jar.clone(),
                            repo.map_resource_packs.clone(),
                        );
                    }
                });
            });

            ui.add_space(4.0);

            // Row 2: Client JAR selector, resource packs, store path, cache clear
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("CLIENT JAR:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                let jar_display = resolved_jar
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("<none — select or download>");
                let mut jar_changed = false;
                egui::ComboBox::from_id_salt("claudius_jar_select")
                    .selected_text(RichText::new(jar_display).monospace().size(11.0))
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for (ver, path) in &self.map_view.installed_jars_cache {
                            let selected = repo.map_jar_path.as_deref() == Some(path.as_path())
                                || (repo.map_jar_path.is_none()
                                    && resolved_jar.as_deref() == Some(path.as_path()));
                            if ui
                                .selectable_label(selected, format!("MC {ver} ({})", path.display()))
                                .clicked()
                            {
                                repo.map_jar_path = Some(path.clone());
                                jar_changed = true;
                            }
                        }
                    });
                if jar_changed {
                    self.save_repo_map_config(&repo, paths);
                    self.map_view.renderer_error = None;
                }

                if theme::term_button(ui, palette, "BROWSE JAR", ButtonTone::Secondary).clicked() {
                    self.spawn_pick_map_jar(rt, ctx, resolved_jar.as_deref());
                }

                let dl_lbl = if self.map_view.downloading_jar {
                    "DOWNLOADING..."
                } else {
                    "DOWNLOAD LATEST JAR"
                };
                if theme::term_button(
                    ui,
                    palette,
                    dl_lbl,
                    if resolved_jar.is_none() {
                        ButtonTone::Warn
                    } else {
                        ButtonTone::Subtle
                    },
                )
                .on_hover_text("Download only the latest vanilla Minecraft client .jar for block colors & textures")
                .clicked()
                    && !self.map_view.downloading_jar
                {
                    self.map_view.downloading_jar = true;
                    let tx = self.map_view.tx.clone();
                    let ctx_c = ctx.clone();
                    let paths_c = paths.clone();
                    let repo_id = repo.id.clone();
                    rt.spawn(async move {
                        let vm = VersionManager::new();
                        let res = async {
                            let manifest = vm.fetch_manifest().await?;
                            let ver = manifest.latest.release;
                            let jar = vm.ensure_client_jar(&paths_c, &ver).await?;
                            Ok::<_, mub_core::MubError>((ver, jar))
                        }
                        .await;
                        match res {
                            Ok((ver, jar)) => {
                                let _ = tx.send(MapBgEvent::JarDownloaded {
                                    repo_id,
                                    version: ver,
                                    jar_path: jar,
                                });
                            }
                            Err(e) => {
                                let _ = tx.send(MapBgEvent::JarDownloadError(e.to_string()));
                            }
                        }
                        ctx_c.request_repaint();
                    });
                }

                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("PACKS: {}", repo.map_resource_packs.len()))
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                if theme::term_button(ui, palette, "+ PACK", ButtonTone::Subtle)
                    .on_hover_text("Add a resource pack .zip overlay")
                    .clicked()
                {
                    self.spawn_pick_map_pack(rt, ctx);
                }
                if !repo.map_resource_packs.is_empty()
                    && theme::term_button(ui, palette, "CLEAR PACKS", ButtonTone::Subtle).clicked()
                {
                    repo.map_resource_packs.clear();
                    self.save_repo_map_config(&repo, paths);
                    self.map_view.renderer_error = None;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if status.as_ref().is_some_and(|s| s.exists)
                        && theme::term_button(ui, palette, "CLEAR CACHE", ButtonTone::Subtle)
                            .on_hover_text("Delete cached PNG tiles & thumbnails (keeps block store DB)")
                            .clicked()
                        && !self.job_running
                    {
                        self.spawn_clear_map_cache(rt, ctx, store_dir.clone());
                    }
                    if theme::term_button(ui, palette, "OPEN STORE", ButtonTone::Subtle)
                        .on_hover_text(format!("Open {}", store_dir.display()))
                        .clicked()
                    {
                        let _ = open_in_file_manager(&store_dir);
                    }
                    if !self.map_view.quick_mode
                        && theme::term_button(ui, palette, "STORE DIR", ButtonTone::Subtle).clicked() {
                        self.spawn_pick_folder(
                            rt,
                            ctx,
                            FolderPickTarget::MapStoreDir,
                            &store_dir.display().to_string(),
                        );
                    }
                });
            });
        });

        ui.add_space(6.0);

        // Empty / setup / loading / error states before showing the interactive canvas
        if stored_days_count == 0 {
            let how = if self.map_view.quick_mode {
                "This quick map is empty. Delete it and add the world again."
            } else if can_build {
                "Archive a world to start the map, or build it from the existing backups."
            } else {
                "Archive a world to start the map."
            };
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("NO CLAUDIUS MAP HERE YET")
                            .monospace()
                            .size(13.5)
                            .strong()
                            .color(palette.focus),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(how)
                            .monospace()
                            .size(11.5)
                            .color(palette.ink_dim),
                    );
                    ui.add_space(12.0);
                    if can_build
                        && !self.snapshots.is_empty()
                        && theme::term_button(ui, palette, "BUILD FULL MAP", ButtonTone::Cta)
                            .clicked()
                        && !self.job_running
                    {
                        self.spawn_map_ingest(rt, ctx, &repo, store_dir.clone(), actions);
                    }
                });
                ui.add_space(24.0);
            });
            return;
        }

        if resolved_jar.is_none() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(20.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("MINECRAFT CLIENT .JAR REQUIRED TO RENDER BLOCK COLORS")
                            .monospace()
                            .size(13.0)
                            .strong()
                            .color(palette.warn),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "Click 'DOWNLOAD LATEST JAR' above or browse to any vanilla client .jar.",
                        )
                        .monospace()
                        .size(11.5)
                        .color(palette.ink_dim),
                    );
                });
                ui.add_space(20.0);
            });
            return;
        }

        if let Some(err) = self.map_view.renderer_error.clone() {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(format!("Map renderer error: {err}"))
                        .monospace()
                        .size(12.0)
                        .color(palette.danger),
                );
                if theme::term_button(ui, palette, "RETRY", ButtonTone::Secondary).clicked() {
                    self.map_view.clear_renderer_error();
                }
            });
            return;
        }

        let Some(renderer) = self.map_view.renderer.clone() else {
            theme::term_surface(ui, palette, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Loading Minecraft block palette & Claudius map renderer...")
                            .monospace()
                            .size(12.5)
                            .color(palette.focus),
                    );
                });
                ui.add_space(24.0);
            });
            return;
        };

        if self.map_view.days.is_empty() {
            return;
        }

        // 2. Interactive Map Navigation & Comparison Bar
        let mut day_changed = false;
        let mut dim_changed = false;
        let mut fit_requested = false;

        theme::term_surface(ui, palette, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                // Backup / Day selector + step buttons + slider
                ui.label(
                    RichText::new("BACKUP:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                let max_idx = self.map_view.days.len().saturating_sub(1);
                self.map_view.selected_day_idx = self.map_view.selected_day_idx.min(max_idx);
                let cur_label = self
                    .map_view
                    .current_day()
                    .map(|d| d.snapshot.clone())
                    .unwrap_or_default();

                if ui
                    .add_enabled(
                        self.map_view.selected_day_idx > 0,
                        egui::Button::new(RichText::new("◀").monospace().size(11.0)),
                    )
                    .on_hover_text("Previous backup")
                    .clicked()
                {
                    self.map_view.selected_day_idx -= 1;
                    self.map_view.slider_debounce_until = None;
                    day_changed = true;
                }

                egui::ComboBox::from_id_salt("map_day_select")
                    .selected_text(RichText::new(&cur_label).monospace().size(11.0))
                    .width(135.0)
                    .show_ui(ui, |ui| {
                        for (idx, d) in self.map_view.days.iter().enumerate() {
                            if ui
                                .selectable_label(
                                    idx == self.map_view.selected_day_idx,
                                    format!("{} (#{})", d.snapshot, d.day),
                                )
                                .clicked()
                            {
                                self.map_view.selected_day_idx = idx;
                                self.map_view.slider_debounce_until = None;
                                day_changed = true;
                            }
                        }
                    });

                if ui
                    .add_enabled(
                        self.map_view.selected_day_idx < max_idx,
                        egui::Button::new(RichText::new("▶").monospace().size(11.0)),
                    )
                    .on_hover_text("Next backup")
                    .clicked()
                {
                    self.map_view.selected_day_idx += 1;
                    self.map_view.slider_debounce_until = None;
                    day_changed = true;
                }

                if self.map_view.days.len() > 1 {
                    let slider = egui::Slider::new(&mut self.map_view.selected_day_idx, 0..=max_idx)
                        .show_value(false);
                    let slider_resp = ui.add_sized([110.0, 20.0], slider);
                    if slider_resp.dragged() {
                        if slider_resp.changed() {
                            self.map_view.slider_debounce_until =
                                Some(Instant::now() + Duration::from_millis(85));
                        }
                    } else if slider_resp.changed() || slider_resp.drag_stopped() {
                        self.map_view.slider_debounce_until = None;
                        day_changed = true;
                    }
                }

                ui.add_space(6.0);
                // Dimension selector
                ui.label(
                    RichText::new("WORLD:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                let dim_short = self.map_view.dim.strip_prefix("minecraft:").unwrap_or(&self.map_view.dim);
                egui::ComboBox::from_id_salt("map_dim_select")
                    .selected_text(RichText::new(dim_short).monospace().size(11.0))
                    .width(120.0)
                    .show_ui(ui, |ui| {
                        for d in &self.map_view.dims {
                            let lbl = d.dim.strip_prefix("minecraft:").unwrap_or(&d.dim);
                            if ui
                                .selectable_label(self.map_view.dim == d.dim, lbl)
                                .clicked()
                            {
                                self.map_view.dim = d.dim.clone();
                                dim_changed = true;
                            }
                        }
                    });

                ui.add_space(6.0);
                // Compare dropdown
                ui.label(
                    RichText::new("COMPARE:")
                        .monospace()
                        .size(11.0)
                        .color(palette.ink_muted),
                );
                let cur_day_num = self.map_view.current_day_num().unwrap_or(0);
                let cmp_label = self
                    .map_view
                    .compare_day
                    .and_then(|b| self.map_view.days.iter().find(|d| d.day == b))
                    .map(|d| d.snapshot.clone())
                    .unwrap_or_else(|| "off".to_string());
                egui::ComboBox::from_id_salt("map_compare_select")
                    .selected_text(RichText::new(cmp_label).monospace().size(11.0))
                    .width(135.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.map_view.compare_day.is_none(), "Off (no compare)")
                            .clicked()
                        {
                            self.map_view.compare_day = None;
                        }
                        for d in &self.map_view.days {
                            if d.day == cur_day_num {
                                continue;
                            }
                            if ui
                                .selectable_label(
                                    self.map_view.compare_day == Some(d.day),
                                    format!("vs {} (#{})", d.snapshot, d.day),
                                )
                                .clicked()
                            {
                                self.map_view.compare_day = Some(d.day);
                            }
                        }
                    });

                if self.map_view.compare_day.is_some_and(|b| b != cur_day_num) {
                    let is_split = self.map_view.compare_mode == MapCompareMode::SplitWipe;
                    if theme::term_button(
                        ui,
                        palette,
                        if is_split { "SPLIT WIPE" } else { "DIFF HIGHLIGHT" },
                        ButtonTone::Warn,
                    )
                    .on_hover_text("Toggle between magenta change highlight and draggable split-wipe comparison")
                    .clicked()
                    {
                        self.map_view.compare_mode = if is_split {
                            MapCompareMode::DiffOverlay
                        } else {
                            MapCompareMode::SplitWipe
                        };
                    }
                }
            });

            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                // Layer mode + Y bounds
                let is_single = self.map_view.layer_mode == MapLayerMode::SingleLayer;
                if theme::term_button(
                    ui,
                    palette,
                    if is_single { "SINGLE LAYER" } else { "Y RANGE" },
                    ButtonTone::Secondary,
                )
                .clicked()
                {
                    self.map_view.layer_mode = if is_single {
                        MapLayerMode::Range
                    } else {
                        MapLayerMode::SingleLayer
                    };
                    self.map_view.reset_heights_for_dim();
                }

                let (min_y, max_y, _) = MapViewState::default_heights_for_dim(&self.map_view.dim);
                if self.map_view.layer_mode == MapLayerMode::Range {
                    ui.label(
                        RichText::new("FROM Y:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add_sized(
                        [110.0, 20.0],
                        egui::Slider::new(&mut self.map_view.lo, min_y..=max_y),
                    );
                    ui.label(
                        RichText::new("TO Y:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add_sized(
                        [110.0, 20.0],
                        egui::Slider::new(&mut self.map_view.hi, min_y..=max_y),
                    );
                    if self.map_view.lo > self.map_view.hi {
                        self.map_view.lo = self.map_view.hi;
                    }
                } else {
                    ui.label(
                        RichText::new("LAYER Y:")
                            .monospace()
                            .size(11.0)
                            .color(palette.ink_muted),
                    );
                    ui.add_sized(
                        [150.0, 20.0],
                        egui::Slider::new(&mut self.map_view.hi, min_y..=max_y),
                    );
                    ui.checkbox(&mut self.map_view.ghost, "dimmed blocks below");
                }

                ui.add_space(6.0);
                let play_days = self.map_view.playing == Some(MapPlayKind::Days);
                if theme::term_button(
                    ui,
                    palette,
                    if play_days { "STOP DAYS" } else { "PLAY DAYS" },
                    if play_days {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Subtle
                    },
                )
                .clicked()
                {
                    self.map_view.playing = if play_days {
                        None
                    } else {
                        Some(MapPlayKind::Days)
                    };
                    self.map_view.last_missing_count = 1;
                }

                let play_layers = self.map_view.playing == Some(MapPlayKind::Layers);
                if theme::term_button(
                    ui,
                    palette,
                    if play_layers { "STOP Y" } else { "PLAY LAYERS" },
                    if play_layers {
                        ButtonTone::Focus
                    } else {
                        ButtonTone::Subtle
                    },
                )
                .clicked()
                {
                    self.map_view.playing = if play_layers {
                        None
                    } else {
                        Some(MapPlayKind::Layers)
                    };
                    self.map_view.last_missing_count = 1;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::term_button(ui, palette, "FIT", ButtonTone::Secondary).clicked() {
                        fit_requested = true;
                    }
                    let lv = MapViewState::tile_level(self.map_view.scale, 4);
                    let mode_badge = if lv >= 2 {
                        format!("TEXTURED · {:.1}x", self.map_view.scale)
                    } else {
                        format!("FLAT · {:.2}x", self.map_view.scale)
                    };
                    theme::term_badge_bordered(
                        ui,
                        &mode_badge,
                        palette.ink_dim,
                        palette.bg,
                        palette.border_hi,
                    );
                });
            });
        });

        if let Some(until) = self.map_view.slider_debounce_until {
            if Instant::now() >= until {
                self.map_view.slider_debounce_until = None;
                day_changed = true;
            } else {
                ctx.request_repaint_after(Duration::from_millis(30));
            }
        }
        if day_changed && let Some(day) = self.map_view.current_day_num() {
            self.map_view
                .spawn_load_dims(rt, ctx, &repo.id, Arc::clone(&renderer), day);
        }
        if dim_changed {
            self.map_view.last_complete_view = None;
            self.map_view.reset_heights_for_dim();
            self.map_view.fitted_dim = None;
        }

        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            let tone = if self.map_view.select_mode {
                ButtonTone::Focus
            } else {
                ButtonTone::Secondary
            };
            if theme::term_button(ui, palette, "SELECT AREA", tone)
                .on_hover_text("Drag a rectangle on the map. Press again to pan.")
                .clicked()
            {
                self.map_view.select_mode = !self.map_view.select_mode;
            }
            if let Some(mut a) = self.map_view.selection {
                let mut changed = false;
                for (axis, value) in [("x ", &mut a.x0), ("z ", &mut a.z0)] {
                    changed |= ui.add(egui::DragValue::new(value).prefix(axis)).changed();
                }
                ui.label("to");
                for (axis, value) in [("x ", &mut a.x1), ("z ", &mut a.z1)] {
                    changed |= ui.add(egui::DragValue::new(value).prefix(axis)).changed();
                }
                let a = Area::new(a.x0, a.z0, a.x1, a.z1);
                ui.label(format!("{} x {} blocks", a.width(), a.height()));
                if changed {
                    self.map_view.selection = Some(a);
                    self.save_selection(&mut repo, paths);
                }
                if theme::term_button(ui, palette, "CLEAR", ButtonTone::Subtle).clicked() {
                    self.map_view.selection = None;
                    self.save_selection(&mut repo, paths);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::term_button(ui, palette, "EXPORT...", ButtonTone::Cta)
                    .on_hover_text("Video, image sequence or web view of the selected area")
                    .clicked()
                {
                    self.export_requested = true;
                    ctx.request_repaint();
                }
            });
        });
        ui.add_space(4.0);

        // 3. Interactive Map Canvas
        let avail_h = (ui.available_height() - 8.0).max(280.0);
        let desired_size = Vec2::new(ui.available_width().max(280.0), avail_h);
        let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click_and_drag());

        if fit_requested || self.map_view.fitted_dim.as_deref() != Some(self.map_view.dim.as_str())
        {
            self.map_view.fit_current_dim(rect.size());
        }

        let active_compare_base = self
            .map_view
            .compare_day
            .filter(|&b| Some(b) != self.map_view.current_day_num());
        let is_split = active_compare_base.is_some()
            && self.map_view.compare_mode == MapCompareMode::SplitWipe;

        // Pointer drag: a selection, the split-wipe divider or map pan
        let mut selected = false;
        if response.drag_started() && self.map_view.select_mode {
            self.map_view.drag_from = ui
                .input(|i| i.pointer.press_origin())
                .map(|pos| self.map_view.block_at(rect, pos));
        }
        if self.map_view.drag_from.is_some() {
            if let Some(((x, z), pos)) =
                self.map_view.drag_from.zip(response.interact_pointer_pos())
            {
                let (x1, z1) = self.map_view.block_at(rect, pos);
                self.map_view.selection = Some(Area::new(x, z, x1, z1));
            }
            if response.drag_stopped() {
                self.map_view.drag_from = None;
                selected = true;
            }
        } else if response.drag_started() {
            if is_split && let Some(pos) = response.interact_pointer_pos() {
                let split_x = rect.left() + rect.width() * self.map_view.split_ratio;
                self.map_view.dragging_split = (pos.x - split_x).abs() <= 12.0;
            } else {
                self.map_view.dragging_split = false;
            }
        }
        if response.dragged() && self.map_view.drag_from.is_none() && !selected {
            if self.map_view.dragging_split && is_split {
                if let Some(pos) = response.interact_pointer_pos() {
                    self.map_view.split_ratio =
                        ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.05, 0.95);
                }
            } else {
                let delta = response.drag_delta();
                self.map_view.cx -= delta.x as f64 / self.map_view.scale;
                self.map_view.cz -= delta.y as f64 / self.map_view.scale;
            }
        }
        if response.drag_stopped() {
            self.map_view.dragging_split = false;
        }

        // Scroll wheel zoom anchored on cursor
        if response.hovered() {
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll.abs() > 0.1 {
                let anchor = response.hover_pos().unwrap_or(rect.center());
                let rel_x = (anchor.x - rect.center().x) as f64;
                let rel_y = (anchor.y - rect.center().y) as f64;
                let next =
                    (self.map_view.scale * (scroll as f64 * 0.004).exp()).clamp(1.0 / 128.0, 32.0);
                self.map_view.cx += rel_x / self.map_view.scale - rel_x / next;
                self.map_view.cz += rel_y / self.map_view.scale - rel_y / next;
                self.map_view.scale = next;
            }
        }

        // Hover block probe (debounced 100ms)
        if let Some(pos) = response.hover_pos() {
            let wx = (self.map_view.cx + (pos.x - rect.center().x) as f64 / self.map_view.scale)
                .floor() as i32;
            let wz = (self.map_view.cz + (pos.y - rect.center().y) as f64 / self.map_view.scale)
                .floor() as i32;
            if self.map_view.hover_world != Some((wx, wz)) {
                self.map_view.hover_world = Some((wx, wz));
                self.map_view.hover_changed_at = Instant::now();
            }
            if self.map_view.pending_probe_pos != Some((wx, wz))
                && self.map_view.hover_changed_at.elapsed() >= Duration::from_millis(100)
                && let Some(view) = self.map_view.current_view()
            {
                self.map_view.pending_probe_pos = Some((wx, wz));
                self.map_view.probe_seq += 1;
                let seq = self.map_view.probe_seq;
                let r = Arc::clone(&renderer);
                let tx = self.map_view.tx.clone();
                let ctx_c = ctx.clone();
                let base_day = active_compare_base;
                let base_label = base_day.and_then(|bd| {
                    self.map_view
                        .days
                        .iter()
                        .find(|d| d.day == bd)
                        .map(|d| d.snapshot.clone())
                });
                rt.spawn(async move {
                    let (current, base) = tokio::task::spawn_blocking(move || {
                        let cur = r.probe(&view, wx, wz).ok().flatten();
                        let b = base_day.and_then(|bd| {
                            let bv = MapView {
                                day: bd,
                                ..view.clone()
                            };
                            r.probe(&bv, wx, wz).ok().flatten()
                        });
                        (cur, b)
                    })
                    .await
                    .unwrap_or((None, None));
                    let _ = tx.send(MapBgEvent::ProbeReady {
                        seq,
                        x: wx,
                        z: wz,
                        current,
                        base,
                        base_label,
                    });
                    ctx_c.request_repaint();
                });
            } else if self.map_view.pending_probe_pos != Some((wx, wz)) {
                ctx.request_repaint_after(Duration::from_millis(110));
            }
        }

        // Paint tiles
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, Color32::from_rgb(20, 22, 26));

        let mut total_tiles = 0usize;
        let mut ready_tiles = 0usize;
        let mut missing = 0usize;
        let debouncing = self.map_view.slider_debounce_until.is_some();

        if let Some(view) = self.map_view.current_view() {
            let lv = MapViewState::tile_level(self.map_view.scale, 4);
            if debouncing {
                if let Some((ref prev_v, prev_lv)) = self.map_view.last_complete_view.clone() {
                    self.map_view
                        .draw_cached_tiles_only(&painter, rect, prev_v, prev_lv);
                }
            } else {
                let sig = (
                    view.clone(),
                    active_compare_base,
                    self.map_view.compare_mode,
                    lv,
                );
                if self.map_view.active_view_sig.as_ref() != Some(&sig) {
                    self.map_view.active_cancel.store(true, Ordering::Relaxed);
                    self.map_view.active_cancel = Arc::new(AtomicBool::new(false));
                    self.map_view.view_gen += 1;
                    self.map_view.in_flight.clear();
                    self.map_view.last_tile_error = None;
                    self.map_view.loading_started_at = Some(Instant::now());
                    self.map_view.active_view_sig = Some(sig);
                }

                if is_split && let Some(base_day) = active_compare_base {
                    let split_x = rect.left() + rect.width() * self.map_view.split_ratio;
                    let left_rect = Rect::from_min_max(rect.min, Pos2::new(split_x, rect.bottom()));
                    let right_rect = Rect::from_min_max(Pos2::new(split_x, rect.top()), rect.max);

                    let base_view = MapView {
                        day: base_day,
                        ..view.clone()
                    };
                    let left_painter = painter.with_clip_rect(left_rect);
                    let (t1, r1, m1) = self.map_view.draw_tile_layer(
                        rt,
                        ctx,
                        TileDrawTarget {
                            painter: &left_painter,
                            rect,
                            renderer: &renderer,
                        },
                        &base_view,
                        lv,
                        true,
                    );
                    total_tiles += t1;
                    ready_tiles += r1;
                    missing += m1;

                    let right_painter = painter.with_clip_rect(right_rect);
                    let (t2, r2, m2) = self.map_view.draw_tile_layer(
                        rt,
                        ctx,
                        TileDrawTarget {
                            painter: &right_painter,
                            rect,
                            renderer: &renderer,
                        },
                        &view,
                        lv,
                        true,
                    );
                    total_tiles += t2;
                    ready_tiles += r2;
                    missing += m2;

                    painter.line_segment(
                        [
                            Pos2::new(split_x, rect.top()),
                            Pos2::new(split_x, rect.bottom()),
                        ],
                        Stroke::new(2.0_f32, palette.focus),
                    );
                    let handle = Rect::from_center_size(
                        Pos2::new(split_x, rect.center().y),
                        Vec2::new(14.0, 34.0),
                    );
                    painter.rect_filled(handle, CornerRadius::same(3), palette.focus);
                } else {
                    let has_underlay = self
                        .map_view
                        .last_complete_view
                        .as_ref()
                        .is_some_and(|(prev_v, prev_lv)| prev_v != &view || *prev_lv != lv);
                    if let Some((ref prev_v, prev_lv)) = self.map_view.last_complete_view.clone()
                        && (prev_v != &view || prev_lv != lv)
                    {
                        self.map_view
                            .draw_cached_tiles_only(&painter, rect, prev_v, prev_lv);
                    }

                    let (t1, r1, m1) = self.map_view.draw_tile_layer(
                        rt,
                        ctx,
                        TileDrawTarget {
                            painter: &painter,
                            rect,
                            renderer: &renderer,
                        },
                        &view,
                        lv,
                        !has_underlay,
                    );
                    total_tiles += t1;
                    ready_tiles += r1;
                    missing += m1;

                    if let Some(base_day) = active_compare_base {
                        painter.rect_filled(
                            rect,
                            CornerRadius::ZERO,
                            Color32::from_black_alpha(136),
                        );
                        let diff_view = MapView {
                            base: Some(base_day),
                            ..view.clone()
                        };
                        let (t2, r2, m2) = self.map_view.draw_tile_layer(
                            rt,
                            ctx,
                            TileDrawTarget {
                                painter: &painter,
                                rect,
                                renderer: &renderer,
                            },
                            &diff_view,
                            lv.min(0),
                            false,
                        );
                        total_tiles += t2;
                        ready_tiles += r2;
                        missing += m2;
                    } else if missing == 0 && self.map_view.last_tile_error.is_none() {
                        self.map_view.last_complete_view = Some((view.clone(), lv));
                    }
                }
            }
        }

        self.map_view.last_missing_count = missing;
        let is_loading = missing > 0 || self.map_view.dims_loading || debouncing;
        if is_loading {
            if self.map_view.loading_started_at.is_none() {
                self.map_view.loading_started_at = Some(Instant::now());
            }
            ctx.request_repaint_after(Duration::from_millis(33));
        } else {
            self.map_view.loading_started_at = None;
            if self.map_view.cache_dirty
                && self
                    .map_view
                    .last_cache_refresh
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
            {
                self.map_view.cache_dirty = false;
                self.map_view.last_cache_refresh = Some(Instant::now());
                self.map_view.refresh_status(rt, ctx, paths, &repo);
            }
        }

        // Playback stepper
        if let Some(play_kind) = self.map_view.playing {
            ctx.request_repaint_after(Duration::from_millis(90));
            if self.map_view.last_missing_count == 0
                && self.map_view.last_play_step.elapsed() >= Duration::from_millis(250)
            {
                self.map_view.last_play_step = Instant::now();
                self.map_view.last_missing_count = 1;
                match play_kind {
                    MapPlayKind::Days => {
                        let next = if self.map_view.selected_day_idx + 1 >= self.map_view.days.len()
                        {
                            0
                        } else {
                            self.map_view.selected_day_idx + 1
                        };
                        self.map_view.selected_day_idx = next;
                        if let Some(day) = self.map_view.current_day_num() {
                            self.map_view.spawn_load_dims(
                                rt,
                                ctx,
                                &repo.id,
                                Arc::clone(&renderer),
                                day,
                            );
                        }
                    }
                    MapPlayKind::Layers => {
                        let (min_y, max_y, _) =
                            MapViewState::default_heights_for_dim(&self.map_view.dim);
                        self.map_view.hi = if self.map_view.hi >= max_y {
                            min_y
                        } else {
                            self.map_view.hi + 1
                        };
                    }
                }
            }
        }

        if let Some(area) = self.map_view.selection {
            let shown = self.map_view.screen_rect(rect, area);
            painter.rect_filled(
                shown,
                CornerRadius::ZERO,
                palette.focus.gamma_multiply(0.12),
            );
            painter.rect_stroke(
                shown,
                CornerRadius::ZERO,
                Stroke::new(2.0_f32, palette.focus),
                StrokeKind::Outside,
            );
        }
        if selected {
            self.save_selection(&mut repo, paths);
        }

        // Canvas border + top progress bar + HUD overlays
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, palette.border_hi),
            StrokeKind::Inside,
        );

        if is_loading {
            let track_rect =
                Rect::from_min_max(rect.min, Pos2::new(rect.right(), rect.top() + 3.0));
            painter.rect_filled(track_rect, CornerRadius::ZERO, palette.border);
            if total_tiles > 0 && ready_tiles > 0 && !debouncing {
                let frac = (ready_tiles as f32 / total_tiles as f32).clamp(0.05, 1.0);
                let fill_rect = Rect::from_min_max(
                    rect.min,
                    Pos2::new(rect.left() + rect.width() * frac, rect.top() + 3.0),
                );
                painter.rect_filled(fill_rect, CornerRadius::ZERO, palette.focus);
            } else {
                let t = ui.input(|i| i.time) as f32;
                let phase = (t * 0.9).fract();
                let bar_w = rect.width() * 0.28;
                let x0 = (rect.left() - bar_w + phase * (rect.width() + bar_w)).max(rect.left());
                let x1 = (x0 + bar_w).min(rect.right());
                if x1 > x0 {
                    let pulse_rect = Rect::from_min_max(
                        Pos2::new(x0, rect.top()),
                        Pos2::new(x1, rect.top() + 3.0),
                    );
                    painter.rect_filled(pulse_rect, CornerRadius::ZERO, palette.focus);
                }
            }

            const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let spin_idx = ((ui.input(|i| i.time) * 12.0) as usize) % SPINNER.len();
            let cur_lbl = self
                .map_view
                .current_day()
                .map(|d| d.snapshot.as_str())
                .unwrap_or("day");
            let elapsed = self
                .map_view
                .loading_started_at
                .map_or(0.0, |t| t.elapsed().as_secs_f32());
            let mut status_msg = if debouncing {
                format!("{} SELECTING {cur_lbl}...", SPINNER[spin_idx])
            } else if self.map_view.dims_loading && total_tiles == 0 {
                format!(
                    "{} LOADING {cur_lbl} DIMENSIONS · {elapsed:.1}s",
                    SPINNER[spin_idx]
                )
            } else {
                format!(
                    "{} LOADING {cur_lbl} · {ready_tiles}/{total_tiles} TILES · {elapsed:.1}s",
                    SPINNER[spin_idx]
                )
            };
            if let Some((ref prev_v, _)) = self.map_view.last_complete_view
                && Some(prev_v.day) != self.map_view.current_day_num()
            {
                let prev_lbl = self
                    .map_view
                    .days
                    .iter()
                    .find(|d| d.day == prev_v.day)
                    .map(|d| d.snapshot.as_str())
                    .unwrap_or("prev");
                status_msg.push_str(&format!(" · preview: {prev_lbl}"));
            }
            paint_hud_pill(
                &painter,
                Pos2::new(rect.center().x, rect.top() + 10.0),
                Align2::CENTER_TOP,
                &status_msg,
                palette,
            );
        } else if let Some(err) = self.map_view.last_tile_error.clone() {
            let msg = format!("TILE ERROR: {err}");
            let font = FontId::monospace(11.0);
            let galley = painter.layout_no_wrap(msg, font.clone(), palette.danger);
            let btn_galley = painter.layout_no_wrap("RETRY".to_string(), font, palette.on_solid());
            let pad = Vec2::new(8.0, 4.0);
            let btn_w = btn_galley.size().x + 14.0;
            let total_size = Vec2::new(
                galley.size().x + btn_w + pad.x * 3.0,
                galley.size().y.max(btn_galley.size().y) + pad.y * 2.0,
            );
            let pill_rect = Align2::CENTER_TOP
                .anchor_size(Pos2::new(rect.center().x, rect.top() + 10.0), total_size);
            painter.rect_filled(
                pill_rect,
                CornerRadius::same(3),
                Color32::from_black_alpha(215),
            );
            painter.rect_stroke(
                pill_rect,
                CornerRadius::same(3),
                Stroke::new(1.0_f32, palette.danger),
                StrokeKind::Inside,
            );
            painter.galley(
                Pos2::new(
                    pill_rect.left() + pad.x,
                    pill_rect.center().y - galley.size().y * 0.5,
                ),
                galley,
                palette.danger,
            );
            let btn_rect = Rect::from_min_size(
                Pos2::new(pill_rect.right() - pad.x - btn_w, pill_rect.top() + 2.0),
                Vec2::new(btn_w, pill_rect.height() - 4.0),
            );
            let btn_resp = ui.interact(btn_rect, ui.id().with("map_tile_retry"), Sense::click());
            painter.rect_filled(
                btn_rect,
                CornerRadius::same(2),
                if btn_resp.hovered() {
                    palette.focus
                } else {
                    palette.danger
                },
            );
            painter.galley(
                Pos2::new(
                    btn_rect.center().x - btn_galley.size().x * 0.5,
                    btn_rect.center().y - btn_galley.size().y * 0.5,
                ),
                btn_galley,
                palette.on_solid(),
            );
            if btn_resp.clicked() {
                self.map_view.last_tile_error = None;
                self.map_view.active_view_sig = None;
            }
        }

        if is_split && let Some(base_day) = active_compare_base {
            let base_lbl = self
                .map_view
                .days
                .iter()
                .find(|d| d.day == base_day)
                .map(|d| d.snapshot.as_str())
                .unwrap_or("base");
            let cur_lbl = self
                .map_view
                .current_day()
                .map(|d| d.snapshot.as_str())
                .unwrap_or("current");
            paint_hud_pill(
                &painter,
                Pos2::new(rect.left() + 8.0, rect.top() + 8.0),
                Align2::LEFT_TOP,
                &format!("BASE: {base_lbl}"),
                palette,
            );
            paint_hud_pill(
                &painter,
                Pos2::new(rect.right() - 8.0, rect.top() + 8.0),
                Align2::RIGHT_TOP,
                &format!("CURRENT: {cur_lbl}"),
                palette,
            );
        }

        let probe_text = if let Some((hx, hz)) = self.map_view.hover_world {
            if let Some(ref lp) = self.map_view.last_probe
                && lp.x == hx
                && lp.z == hz
            {
                let mut s = match &lp.current {
                    Some(hit) if hit.state.is_empty() => {
                        format!("x {hx}  z {hz}  y {}  |  {}", hit.y, hit.block)
                    }
                    Some(hit) => {
                        format!(
                            "x {hx}  z {hz}  y {}  |  {} [{}]",
                            hit.y, hit.block, hit.state
                        )
                    }
                    None => format!("x {hx}  z {hz}  |  air"),
                };
                if let Some(ref bl) = lp.base_label {
                    let prev = lp
                        .base
                        .as_ref()
                        .map(|b| format!("{} (y {})", b.block, b.y))
                        .unwrap_or_else(|| "air".to_string());
                    s.push_str(&format!("  |  base ({bl}): {prev}"));
                }
                s
            } else {
                format!("x {hx}  z {hz}")
            }
        } else {
            if self.map_view.select_mode {
                "Drag to select · Wheel to zoom".to_string()
            } else {
                "Drag to pan · Wheel to zoom · Hover to inspect blocks".to_string()
            }
        };
        paint_hud_pill(
            &painter,
            Pos2::new(rect.left() + 8.0, rect.bottom() - 8.0),
            Align2::LEFT_BOTTOM,
            &probe_text,
            palette,
        );

        if missing > 0 {
            paint_hud_pill(
                &painter,
                Pos2::new(rect.right() - 8.0, rect.bottom() - 8.0),
                Align2::RIGHT_BOTTOM,
                &format!("rendering {missing} tile(s)..."),
                palette,
            );
        }
    }

    fn ui_map_source_row(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        palette: &Palette,
        rt: &Arc<tokio::runtime::Runtime>,
        paths: &AppPaths,
        actions: &mut Vec<ArchiveAction>,
    ) {
        if self.map_view.quick_mode && !self.map_view.quick_listed {
            self.map_view.quick_maps = list_quick_maps(paths);
            self.map_view.quick_listed = true;
            if self.map_view.quick_selected.is_none() {
                self.map_view.quick_selected =
                    self.map_view.quick_maps.first().map(|m| m.name.clone());
            }
        }

        ui.horizontal_wrapped(|ui| {
            let quick = self.map_view.quick_mode;
            let tone = |on: bool| {
                if on {
                    ButtonTone::Focus
                } else {
                    ButtonTone::Subtle
                }
            };
            if theme::term_button(ui, palette, "ARCHIVE REPO", tone(!quick)).clicked() {
                self.map_view.quick_mode = false;
            }
            if theme::term_button(ui, palette, "QUICK MAPS", tone(quick)).clicked() {
                self.map_view.quick_mode = true;
                self.map_view.quick_listed = false;
            }
            if !quick {
                return;
            }
            ui.add_space(8.0);

            let selected = self.map_view.quick_selected.clone();
            egui::ComboBox::from_id_salt("claudius_quick_map")
                .selected_text(
                    RichText::new(selected.as_deref().unwrap_or("<none>"))
                        .monospace()
                        .size(11.0),
                )
                .width(220.0)
                .show_ui(ui, |ui| {
                    for map in &self.map_view.quick_maps {
                        let on = selected.as_deref() == Some(map.name.as_str());
                        if ui.selectable_label(on, &map.name).clicked() {
                            self.map_view.quick_selected = Some(map.name.clone());
                            self.map_view.quick_confirm_delete = false;
                        }
                    }
                });

            if theme::term_button(ui, palette, "ADD WORLD FOLDER", ButtonTone::Cta).clicked() {
                self.spawn_pick_quick_source(rt, ctx, false);
            }
            if theme::term_button(ui, palette, "ADD WORLD ZIP", ButtonTone::Cta).clicked() {
                self.spawn_pick_quick_source(rt, ctx, true);
            }

            let Some(name) = self.map_view.quick_selected.clone() else {
                return;
            };
            let confirm = self.map_view.quick_confirm_delete;
            let label = if confirm {
                "CONFIRM DELETE MAP"
            } else {
                "DELETE MAP"
            };
            if theme::term_button(ui, palette, label, ButtonTone::Danger)
                .on_hover_text("Deletes only the map. The world it was made from is not touched.")
                .clicked()
                && !self.job_running
            {
                if !confirm {
                    self.map_view.quick_confirm_delete = true;
                    return;
                }
                self.map_view.quick_confirm_delete = false;
                // Close the store's files before deleting them.
                self.map_view.invalidate_for_repo(None);
                match remove_quick_map(paths, &name) {
                    Ok(()) => {
                        self.map_view.quick_selected = None;
                        actions.push(ArchiveAction::Toast(
                            ToastTone::Warn,
                            format!("Deleted quick map '{name}'"),
                        ));
                    }
                    Err(e) => {
                        actions.push(ArchiveAction::Toast(ToastTone::Danger, e.to_string()));
                    }
                }
                self.map_view.quick_listed = false;
            }
        });
        ui.add_space(4.0);
    }

    fn spawn_pick_quick_source(
        &self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        zip: bool,
    ) {
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let picked = tokio::task::spawn_blocking(move || {
                let dialog = rfd::FileDialog::new();
                if zip {
                    dialog
                        .set_title("Select a world .zip")
                        .add_filter("World zip", &["zip"])
                        .pick_file()
                } else {
                    dialog.set_title("Select a world folder").pick_folder()
                }
            })
            .await
            .ok()
            .flatten();
            if let Some(path) = picked {
                let _ = tx.send(ArchiveBgEvent::QuickSourcePicked(path));
                ctx_c.request_repaint();
            }
        });
    }

    /// Keep the selection with the archive. A quick map forgets it.
    fn save_selection(&mut self, repo: &mut ArchiveRepoConfig, paths: &AppPaths) {
        repo.map_selection = self.map_view.selection.map(|a| [a.x0, a.z0, a.x1, a.z1]);
        if !repo.id.starts_with("quick:") {
            self.save_repo_map_config(repo, paths);
        }
    }

    /// Open the export dialog once the map it is about is loaded, or say why it cannot.
    fn open_requested_export(
        &mut self,
        app: &AppCtx<'_>,
        ctx: &egui::Context,
        repo: &ArchiveRepoConfig,
        jar: Option<&Path>,
        actions: &mut Vec<ArchiveAction>,
    ) {
        if !self.export_requested {
            return;
        }
        let Some(status) = &self.map_view.status else {
            return;
        };
        let why = if status.days.is_empty() {
            Some("There is no map to export yet; build it first")
        } else if jar.is_none() {
            Some("Choose a client .jar first")
        } else if self.map_view.renderer_error.is_some() {
            Some("The map could not be loaded")
        } else {
            None
        };
        if let Some(why) = why {
            self.export_requested = false;
            actions.push(ArchiveAction::Toast(ToastTone::Warn, why.into()));
            return;
        }
        let (Some(view), Some(jar)) = (self.map_view.current_view(), jar) else {
            return;
        };
        self.export_requested = false;
        let name = if self.map_view.quick_mode {
            self.map_view.quick_selected.clone().unwrap_or_default()
        } else {
            repo.name.clone()
        };
        let source = MapSource {
            store_dir: repo.effective_map_store_dir(app.paths),
            jar: jar.to_path_buf(),
            packs: repo.map_resource_packs.clone(),
        };
        let (days, selection) = (self.map_view.days.clone(), self.map_view.selection);
        self.open_export_dialog(app.rt, ctx, app.paths, &name, source, view, days, selection);
    }

    pub(super) fn save_repo_map_config(&mut self, updated: &ArchiveRepoConfig, paths: &AppPaths) {
        if updated.id.starts_with("quick:") {
            self.map_view.quick_jar = updated.map_jar_path.clone();
            self.map_view.quick_packs = updated.map_resource_packs.clone();
            return;
        }
        self.store.upsert(updated.clone());
        let _ = self.store.save(&paths.archives_file());
    }

    fn spawn_pick_map_jar(
        &self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        initial: Option<&Path>,
    ) {
        let start = initial.and_then(|p| p.parent()).map(Path::to_path_buf);
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let picked = tokio::task::spawn_blocking(move || {
                let mut dlg = rfd::FileDialog::new()
                    .set_title("Select Minecraft Client JAR")
                    .add_filter("Minecraft Client JAR", &["jar"]);
                if let Some(dir) = start
                    && dir.is_dir()
                {
                    dlg = dlg.set_directory(dir);
                }
                dlg.pick_file()
            })
            .await
            .ok()
            .flatten();
            if let Some(path) = picked {
                let _ = tx.send(ArchiveBgEvent::MapJarPicked(path));
                ctx_c.request_repaint();
            }
        });
    }

    fn spawn_pick_map_pack(&self, rt: &Arc<tokio::runtime::Runtime>, ctx: &egui::Context) {
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let picked = tokio::task::spawn_blocking(move || {
                rfd::FileDialog::new()
                    .set_title("Select Resource Pack (.zip)")
                    .add_filter("Resource Pack", &["zip"])
                    .pick_file()
            })
            .await
            .ok()
            .flatten();
            if let Some(path) = picked {
                let _ = tx.send(ArchiveBgEvent::MapPackPicked(path));
                ctx_c.request_repaint();
            }
        });
    }

    fn spawn_map_ingest(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        repo: &ArchiveRepoConfig,
        store_dir: PathBuf,
        actions: &mut Vec<ArchiveAction>,
    ) {
        let Some(soho_repo) = repo.local_repo_path.clone() else {
            actions.push(ArchiveAction::Toast(
                ToastTone::Warn,
                "Soho repository has no local path configured.".into(),
            ));
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(Arc::clone(&cancel));
        self.pause_flag = Some(Arc::clone(&pause));
        self.job_paused = false;
        self.job_running = true;
        self.job_done_items = 0;
        self.job_total_items = 0;
        self.job_progress = 0.0;
        self.job_label = "Building the map from Soho backups".into();
        self.unzip_active.clear();
        self.restic_active = None;
        self.map_build = Some(super::map_build::MapBuild::new(repo.id.clone()));
        self.push_log(format!(
            "Claudius map ingest started: {} -> {}",
            soho_repo.display(),
            store_dir.display()
        ));

        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        let repo_id = repo.id.clone();
        rt.spawn(async move {
            let tx_step = tx.clone();
            let ctx_step = ctx_c.clone();
            let res = tokio::task::spawn_blocking(move || {
                ingest_soho_to_map_with_progress(
                    &soho_repo,
                    &store_dir,
                    None,
                    Some(&cancel),
                    Some(&pause),
                    |progress| {
                        let _ = tx_step.send(ArchiveBgEvent::MapIngestProgress(progress));
                        ctx_step.request_repaint();
                    },
                )
            })
            .await;

            let ev = match res {
                Ok(Ok(summary)) => ArchiveBgEvent::MapIngestFinished {
                    repo_id,
                    result: Ok(summary),
                },
                Ok(Err(e)) => ArchiveBgEvent::MapIngestFinished {
                    repo_id,
                    result: Err(e.to_string()),
                },
                Err(e) => ArchiveBgEvent::MapIngestFinished {
                    repo_id,
                    result: Err(format!("Map ingest task panicked: {e}")),
                },
            };
            let _ = tx.send(ev);
            ctx_c.request_repaint();
        });
    }

    fn spawn_map_sweep(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        store_dir: PathBuf,
        jar_path: PathBuf,
        packs: Vec<PathBuf>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(Arc::clone(&cancel));
        self.pause_flag = None;
        self.job_paused = false;
        self.job_running = true;
        self.job_done_items = 0;
        self.job_total_items = self.map_view.days.len();
        self.job_progress = 0.05;
        self.job_label = "Pre-rendering Claudius layer thumbnails...".into();
        self.unzip_active.clear();
        self.restic_active = Some((
            "CLAUDIUS SWEEP".into(),
            0.05,
            "Building block palette...".into(),
        ));
        self.push_log("Pre-rendering Claudius single-layer thumbnails...");

        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let tx_p = tx.clone();
            let ctx_p = ctx_c.clone();
            let res = tokio::task::spawn_blocking(move || {
                sweep_map_thumbs(
                    &store_dir,
                    &jar_path,
                    &packs,
                    None,
                    Some(&cancel),
                    |done, total, msg| {
                        let _ = tx_p.send(ArchiveBgEvent::MapSweepProgress {
                            done,
                            total,
                            msg: msg.to_string(),
                        });
                        ctx_p.request_repaint();
                    },
                )
            })
            .await;

            let ev = match res {
                Ok(Ok(drawn)) => ArchiveBgEvent::MapSweepFinished(Ok(drawn)),
                Ok(Err(e)) => ArchiveBgEvent::MapSweepFinished(Err(e.to_string())),
                Err(e) => {
                    ArchiveBgEvent::MapSweepFinished(Err(format!("Map sweep task panicked: {e}")))
                }
            };
            let _ = tx.send(ev);
            ctx_c.request_repaint();
        });
    }

    fn spawn_clear_map_cache(
        &mut self,
        rt: &Arc<tokio::runtime::Runtime>,
        ctx: &egui::Context,
        store_dir: PathBuf,
    ) {
        let tx = self.tx.clone();
        let ctx_c = ctx.clone();
        rt.spawn(async move {
            let res = tokio::task::spawn_blocking(move || clear_map_tile_cache(&store_dir))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = tx.send(ArchiveBgEvent::MapCacheCleared(res));
            ctx_c.request_repaint();
        });
    }
}

fn paint_hud_pill(
    painter: &egui::Painter,
    pos: Pos2,
    align: Align2,
    text: &str,
    palette: &Palette,
) {
    let font = FontId::monospace(11.0);
    let galley = painter.layout_no_wrap(text.to_string(), font, palette.ink);
    let pad = Vec2::new(8.0, 4.0);
    let size = galley.size() + pad * 2.0;
    let rect = align.anchor_size(pos, size);
    painter.rect_filled(rect, CornerRadius::same(3), Color32::from_black_alpha(190));
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0_f32, palette.border_hi),
        StrokeKind::Inside,
    );
    painter.galley(rect.min + pad, galley, palette.ink);
}
