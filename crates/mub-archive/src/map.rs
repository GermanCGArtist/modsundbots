use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use claudius_assets::BlockPalette;
use claudius_store::{
    Control, IngestOptions, StoreSource, forget_damaged, ingest_with_cancel, ingest_with_progress,
    ingest_world_dir, snapshot_names,
};
use serde::Serialize;
use tokio::sync::mpsc;
use uuid::Uuid;

pub use claudius_store::{DayReport, IngestProgress, MapCell, StoreDay};
/// Export of an area of a map: pictures, video and the offline web view.
pub mod export {
    pub use claudius_view::{
        Area, Days, Estimate, ExportJob, Framing, ImageFormat, Layout, Progress, SIZES, Style,
        Summary, VideoOptions, changed_area, codec, estimate, export, image_bytes, layout,
        out_of_order, pick_days, still,
    };
}
pub use claudius_view::{
    DimBounds, ProbeHit, Renderer as MapRenderer, TileOutcome as MapTileOutcome, View as MapView,
    WebViewServer as MapWebServer,
};

use super::scanner::sanitize_filename;
use super::staging::safe_extract_zip_with_progress;
use super::{ArchiveProgressEvent, ArchiveRepoConfig};
use mub_base::error::{MubError, Result};
use mub_base::fs_util::dir_size_bytes;
use mub_base::list_installed_client_jars;
use mub_base::paths::AppPaths;

/// Summary of an existing Claudius block store on disk.
#[derive(Debug, Clone, Serialize)]
pub struct MapStoreStatus {
    pub store_dir: PathBuf,
    pub exists: bool,
    pub days: Vec<StoreDay>,
    pub db_bytes: u64,
    pub cache_bytes: u64,
}

/// Summary of a Soho -> Claudius block store ingestion run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MapIngestSummary {
    pub days_added: usize,
    pub total_days: usize,
    pub new_sections: u64,
    pub new_section_bytes: u64,
    pub errors: u64,
    pub cancelled: bool,
}

/// Inspect a Claudius block store directory without building a full block palette.
pub fn inspect_map_store(store_dir: &Path) -> MapStoreStatus {
    let db_file = store_dir.join("claudius.db");
    let exists = db_file.is_file();
    let days = if exists {
        StoreSource::snapshot_days(store_dir).unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut db_bytes = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let p = store_dir.join(format!("claudius.db{suffix}"));
        if let Ok(m) = fs::metadata(&p) {
            db_bytes = db_bytes.saturating_add(m.len());
        }
    }

    let mut cache_bytes = dir_size_bytes(&store_dir.join("tiles"));
    for suffix in ["", "-wal", "-shm"] {
        let p = store_dir.join(format!("thumbs.db{suffix}"));
        if let Ok(m) = fs::metadata(&p) {
            cache_bytes = cache_bytes.saturating_add(m.len());
        }
    }

    MapStoreStatus {
        store_dir: store_dir.to_path_buf(),
        exists,
        days,
        db_bytes,
        cache_bytes,
    }
}

/// Resolve the client `.jar` to use: configured path if valid, otherwise the newest installed MUB client `.jar`.
pub fn resolve_client_jar(paths: &AppPaths, configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured
        && p.is_file()
    {
        return Some(p.to_path_buf());
    }
    list_installed_client_jars(paths)
        .into_iter()
        .next()
        .map(|(_, path)| path)
}

/// Parse comma-separated day numbers and inclusive ranges (e.g. `"1,50,100-105"`).
pub fn parse_day_spec(spec: &str) -> Result<HashSet<u32>> {
    let mut out = HashSet::new();
    for raw in spec.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let parse_num = |s: &str| {
            s.trim().parse::<u32>().map_err(|_| {
                MubError::Archive(format!(
                    "Invalid day number or range '{part}' (expected e.g. 1,50,100-105)"
                ))
            })
        };
        let lo = parse_num(a)?;
        let hi = parse_num(b)?;
        if lo > hi {
            return Err(MubError::Archive(format!(
                "Invalid day range '{part}': start {lo} > end {hi}"
            )));
        }
        out.extend(lo..=hi);
    }
    Ok(out)
}

/// Incrementally ingest snapshots from a local Soho repository into a Claudius block store.
pub fn ingest_soho_to_map(
    soho_repo: &Path,
    store_dir: &Path,
    days: Option<HashSet<u32>>,
    cancel: Option<&AtomicBool>,
    mut on_day: impl FnMut(&DayReport),
) -> Result<MapIngestSummary> {
    ingest_soho_to_map_with_progress(soho_repo, store_dir, days, cancel, None, |p| {
        if let IngestProgress::Day(report) = p {
            on_day(&report);
        }
    })
}

/// Like [`ingest_soho_to_map`], reporting every step. Setting `pause` holds the run and
/// releases the repository until it is cleared.
pub fn ingest_soho_to_map_with_progress(
    soho_repo: &Path,
    store_dir: &Path,
    days: Option<HashSet<u32>>,
    cancel: Option<&AtomicBool>,
    pause: Option<&AtomicBool>,
    mut on: impl FnMut(IngestProgress),
) -> Result<MapIngestSummary> {
    let opts = IngestOptions {
        soho: soho_repo.to_path_buf(),
        store: store_dir.to_path_buf(),
        days,
        snapshots: None,
    };
    let mut summary = MapIngestSummary::default();
    let cancelled = ingest_with_progress(&opts, Control { cancel, pause }, |p| {
        if let IngestProgress::Day(report) = &p {
            summary.days_added += 1;
            summary.new_sections = summary
                .new_sections
                .saturating_add(u64::from(report.new_sections));
            summary.new_section_bytes = summary
                .new_section_bytes
                .saturating_add(report.new_section_bytes);
            summary.errors = summary.errors.saturating_add(u64::from(report.errors));
        }
        on(p);
    })
    .map_err(|e| MubError::Archive(format!("Claudius map ingest failed: {e:#}")))?;

    summary.cancelled = cancelled;
    summary.total_days = StoreSource::days(store_dir).map(|d| d.len()).unwrap_or(0);
    Ok(summary)
}

/// Take days with unreadable chunks out of the map, so that the next ingest reads them again: a
/// newer version may understand what an older one could not (worlds of Minecraft 26.3). Days whose
/// snapshot is no longer in the repository stay. Returns the days taken out.
pub fn forget_damaged_map_days(soho_repo: &Path, store_dir: &Path) -> Result<Vec<u32>> {
    let run = || {
        let names = snapshot_names(soho_repo)?;
        forget_damaged(store_dir, |n| names.contains(n))
    };
    run().map_err(|e: anyhow::Error| {
        MubError::Archive(format!("Could not reset damaged map days: {e:#}"))
    })
}

/// What a queue just backed up, to be added to the repository's map.
pub(crate) enum LiveMapSource {
    SohoSnapshot { repo: PathBuf, id: String },
    WorldDir { dir: PathBuf, name: String },
}

/// The block store a queue should fill while it runs; `None` if auto-mapping is off.
/// `default_staging` is `<data>/archive_stage`, which locates the data folder.
pub(crate) fn live_map_store_dir(
    cfg: &ArchiveRepoConfig,
    default_staging: &Path,
) -> Option<PathBuf> {
    if !cfg.map_auto_ingest {
        return None;
    }
    let paths = AppPaths::from_root(default_staging.parent()?);
    Some(cfg.effective_map_store_dir(&paths))
}

/// Add one backed-up world to the map. A failure is only logged: the backup itself succeeded.
pub(crate) async fn map_after_backup(
    store_dir: PathBuf,
    source: LiveMapSource,
    cancel: Arc<AtomicBool>,
    progress_tx: &mpsc::UnboundedSender<ArchiveProgressEvent>,
) {
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(u32, String)>> {
        match source {
            LiveMapSource::SohoSnapshot { repo, id } => {
                let opts = IngestOptions {
                    soho: repo,
                    store: store_dir,
                    days: None,
                    snapshots: Some(HashSet::from([id])),
                };
                let mut added = None;
                ingest_with_cancel(&opts, Some(&cancel), |r| {
                    added = Some((r.day, r.snapshot.clone()));
                })?;
                Ok(added)
            }
            LiveMapSource::WorldDir { dir, name } => {
                Ok(ingest_world_dir(&store_dir, &dir, &name)?.map(|r| (r.day, r.snapshot)))
            }
        }
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("task failed: {e}")));

    match result {
        Ok(Some((day, snapshot))) => {
            let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                "[claudius] {snapshot} added to the map as day {day}"
            )));
            let _ = progress_tx.send(ArchiveProgressEvent::MapDayAdded { day, snapshot });
        }
        Ok(None) => {}
        Err(e) => {
            let _ = progress_tx.send(ArchiveProgressEvent::Log(format!(
                "Warning: Claudius map update failed: {e:#}"
            )));
        }
    }
}

/// A map in the Quick maps library: one world, in its own block store.
#[derive(Debug, Clone, Serialize)]
pub struct QuickMap {
    pub name: String,
    pub store_dir: PathBuf,
}

/// Quick maps on disk, sorted by name.
pub fn list_quick_maps(paths: &AppPaths) -> Vec<QuickMap> {
    let Ok(entries) = fs::read_dir(paths.quick_maps_dir()) else {
        return Vec::new();
    };
    let mut maps: Vec<QuickMap> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let store_dir = e.path();
            (!name.starts_with('.') && store_dir.join("claudius.db").is_file())
                .then_some(QuickMap { name, store_dir })
        })
        .collect();
    maps.sort_by_key(|m| m.name.to_lowercase());
    maps
}

/// Build a map of a world folder or world `.zip` in the Quick maps library. The source is
/// only read. A second map of the same name gets a numbered suffix.
pub fn add_quick_map(
    paths: &AppPaths,
    source: &Path,
    name: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<QuickMap> {
    let is_zip = source.is_file()
        && source
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip && !source.is_dir() {
        return Err(MubError::Archive(format!(
            "Not a world folder or .zip: {}",
            source.display()
        )));
    }

    let fallback = if is_zip {
        source.file_stem()
    } else {
        source.file_name()
    };
    let wanted = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .or_else(|| fallback.map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let base = sanitize_filename(&wanted)
        .trim_start_matches('.')
        .to_string();
    let base = if base.is_empty() {
        "world".to_string()
    } else {
        base
    };

    let library = paths.quick_maps_dir();
    fs::create_dir_all(&library)?;
    let mut name = base.clone();
    let mut n = 1;
    while library.join(&name).exists() {
        n += 1;
        name = format!("{base}-{n}");
    }
    let store_dir = library.join(&name);

    let extracted = is_zip.then(|| library.join(format!(".extract-{}", Uuid::new_v4())));
    let result = (|| {
        let world = match &extracted {
            Some(tmp) => {
                let never = AtomicBool::new(false);
                safe_extract_zip_with_progress(
                    source,
                    tmp,
                    &name,
                    &never,
                    cancel.unwrap_or(&never),
                    None,
                )?;
                tmp.as_path()
            }
            None => source,
        };
        ingest_world_dir(&store_dir, world, &base)
            .map_err(|e| MubError::Archive(format!("Claudius map creation failed: {e:#}")))
    })();

    if let Some(tmp) = &extracted {
        let _ = fs::remove_dir_all(tmp);
    }
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&store_dir);
        return Err(e);
    }
    Ok(QuickMap { name, store_dir })
}

/// Delete one quick map. `name` must be an entry of the library, never a path.
pub fn remove_quick_map(paths: &AppPaths, name: &str) -> Result<()> {
    let map = list_quick_maps(paths)
        .into_iter()
        .find(|m| m.name == name)
        .ok_or_else(|| MubError::Archive(format!("No quick map named '{name}'")))?;
    fs::remove_dir_all(&map.store_dir)?;
    Ok(())
}

/// Pre-render single-layer thumbnail slabs for a Claudius block store.
pub fn sweep_map_thumbs(
    store_dir: &Path,
    jar: &Path,
    packs: &[PathBuf],
    days: Option<HashSet<u32>>,
    cancel: Option<&AtomicBool>,
    on_progress: impl FnMut(usize, usize, &str),
) -> Result<u32> {
    claudius_view::sweep_with_progress(store_dir, jar, packs, days, cancel, on_progress)
        .map_err(|e| MubError::Archive(format!("Claudius map sweep failed: {e}")))
}

/// Load the Minecraft block palette and open a reusable Claudius tile renderer.
pub fn open_map_renderer(
    store_dir: &Path,
    jar: &Path,
    packs: &[PathBuf],
) -> Result<Arc<MapRenderer>> {
    let pal = BlockPalette::from_jar_with_packs(jar, packs).map_err(|e| {
        MubError::Archive(format!(
            "Failed to load Minecraft block palette from {}: {e}",
            jar.display()
        ))
    })?;
    let renderer = MapRenderer::new(store_dir.to_path_buf(), pal)
        .map_err(|e| MubError::Archive(format!("Failed to initialize Claudius renderer: {e}")))?;
    Ok(Arc::new(renderer))
}

/// Start the embedded localhost Claudius Web View HTTP server backed by `renderer`.
pub fn start_map_web_server(
    renderer: Arc<MapRenderer>,
    store_dir: PathBuf,
    preferred_port: Option<u16>,
    cache_gb: u64,
) -> Result<MapWebServer> {
    MapWebServer::start(renderer, store_dir, preferred_port, cache_gb)
        .map_err(|e| MubError::Archive(format!("Failed to start Claudius web view server: {e}")))
}

/// Start the Claudius Web View HTTP server and block on the current thread (for CLI `mub archive map-view`).
pub fn serve_map_web_blocking(
    store_dir: PathBuf,
    jar: &Path,
    packs: &[PathBuf],
    port: u16,
    cache_gb: u64,
    on_ready: impl FnOnce(&str),
) -> Result<()> {
    claudius_view::serve_blocking(store_dir, jar, packs, port, cache_gb, on_ready)
        .map_err(|e| MubError::Archive(format!("Claudius web view server failed: {e}")))
}

/// Delete cached PNG tiles and thumbnail slabs while preserving the ingested block store (`claudius.db`).
pub fn clear_map_tile_cache(store_dir: &Path) -> Result<u64> {
    let mut freed = 0u64;
    let tiles_dir = store_dir.join("tiles");
    if tiles_dir.exists() {
        freed = freed.saturating_add(dir_size_bytes(&tiles_dir));
        fs::remove_dir_all(&tiles_dir)?;
    }
    for suffix in ["", "-wal", "-shm"] {
        let p = store_dir.join(format!("thumbs.db{suffix}"));
        if p.is_file() {
            if let Ok(m) = fs::metadata(&p) {
                freed = freed.saturating_add(m.len());
            }
            fs::remove_file(&p)?;
        }
    }
    Ok(freed)
}
