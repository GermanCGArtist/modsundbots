use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use claudius_assets::BlockPalette;
use claudius_store::{IngestOptions, StoreSource, ingest_with_cancel};
use serde::Serialize;

pub use claudius_store::{DayReport, StoreDay};
pub use claudius_view::{
    DimBounds, ProbeHit, Renderer as MapRenderer, View as MapView, WebViewServer as MapWebServer,
};

use crate::error::{MubError, Result};
use crate::fs_util::dir_size_bytes;
use crate::mojang::list_installed_client_jars;
use crate::paths::AppPaths;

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
    let opts = IngestOptions {
        soho: soho_repo.to_path_buf(),
        store: store_dir.to_path_buf(),
        days,
    };
    let mut summary = MapIngestSummary::default();
    let cancelled = ingest_with_cancel(&opts, cancel, |report| {
        summary.days_added += 1;
        summary.new_sections = summary
            .new_sections
            .saturating_add(u64::from(report.new_sections));
        summary.new_section_bytes = summary
            .new_section_bytes
            .saturating_add(report.new_section_bytes);
        summary.errors = summary.errors.saturating_add(u64::from(report.errors));
        on_day(report);
    })
    .map_err(|e| MubError::Archive(format!("Claudius map ingest failed: {e:#}")))?;

    summary.cancelled = cancelled;
    summary.total_days = StoreSource::days(store_dir).map(|d| d.len()).unwrap_or(0);
    Ok(summary)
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
