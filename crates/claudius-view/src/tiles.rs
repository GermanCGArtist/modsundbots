//! Drawing tiles.
//!
//! Level 0 is one region per 512 px tile (1 px per block). Levels 2..=4 are textured parts of a
//! region (4, 8, 16 px per block). Levels -1..=-7 each halve the level above.

use super::thumbs::{Slabs, Thumbs, EDGE};
use claudius_assets::BlockPalette;
use claudius_core::{ChunkPos, RegionPos};
use claudius_extract::{extract_region_with, ExtractOptions, Gbuffer};
use claudius_render::{
    prepare_for, render_tile_textured, shade_cpu, Around, Atlas, PaletteClassifier, REGION,
};
use claudius_store::{Cache, SharedStore, StoreDay, StoreSource};
use claudius_world::ChunkSource;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Edge of every tile in pixels.
const TILE: usize = 512;
/// How far a single layer looks down through air.
pub const GHOST_DEPTH: i32 = 32;
/// Colours of a comparison: the surface got higher, lower, or is another block.
const ADDED: [u8; 4] = [34, 211, 126, 230];
const REMOVED: [u8; 4] = [244, 91, 105, 230];
const REPLACED: [u8; 4] = [245, 183, 49, 230];
/// Region G-buffers kept in memory (about 3.4 MB each).
const GBUFFERS: usize = 1000;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) type Key = [u8; 32];

/// Result of a cancellable tile render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TileOutcome<T> {
    Ready(Option<T>),
    Cancelled,
}

/// Region bounding box of one dimension in a stored day.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DimBounds {
    pub dim: String,
    pub min_rx: i32,
    pub min_rz: i32,
    pub max_rx: i32,
    pub max_rz: i32,
}

/// Highest non-air block at one `(x, z)` column inside a view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeHit {
    pub y: i32,
    pub block: String,
    pub state: String,
}

/// What is being looked at.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct View {
    pub day: u32,
    /// Compare with this day: only the changed blocks are drawn.
    pub base: Option<u32>,
    pub dim: String,
    pub lo: i32,
    pub hi: i32,
    /// Show dimmed blocks below `lo` through air.
    pub ghost: bool,
}

impl View {
    /// The lowest block that can be seen.
    pub fn floor(&self) -> i32 {
        if self.ghost {
            self.lo - GHOST_DEPTH
        } else {
            self.lo
        }
    }
}

/// A G-buffer being drawn or done: the first thread to ask draws it, the others wait.
type Slot = Arc<OnceLock<Result<Arc<Gbuffer>, String>>>;

/// Map of (region, content) to its G-buffer, with the least recently used thrown out.
#[derive(Default)]
struct Buffers {
    clock: u64,
    map: HashMap<(i32, i32, Key), (u64, Slot)>,
}

pub struct Renderer {
    store: PathBuf,
    cache: PathBuf,
    pal: BlockPalette,
    thumbs: Cache,
    atlases: [OnceLock<Atlas>; 3],
    shared: Mutex<Option<Arc<SharedStore>>>,
    sources: Mutex<HashMap<u32, Arc<StoreSource>>>,
    buffers: Mutex<Buffers>,
    temp: AtomicU64,
    /// How many G-buffers to keep.
    keep: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn never_cancelled() -> &'static AtomicBool {
    static NEVER: AtomicBool = AtomicBool::new(false);
    &NEVER
}

impl Renderer {
    pub fn new(store: PathBuf, pal: BlockPalette) -> Res<Self> {
        Ok(Self {
            thumbs: Cache::open(&store.join("thumbs.db"))?,
            cache: store.join("tiles"),
            store,
            pal,
            atlases: Default::default(),
            shared: Mutex::default(),
            sources: Mutex::default(),
            buffers: Mutex::default(),
            temp: AtomicU64::new(0),
            keep: AtomicUsize::new(GBUFFERS),
        })
    }

    /// Keep fewer region G-buffers in memory (a long export needs the room for its pictures).
    pub fn limit_buffers(&self, keep: usize) {
        self.keep.store(keep.clamp(16, GBUFFERS), Ordering::Relaxed);
    }

    pub fn store_dir(&self) -> &Path {
        &self.store
    }

    fn shared(&self) -> Res<Arc<SharedStore>> {
        let mut guard = lock(&self.shared);
        if let Some(s) = guard.as_ref() {
            return Ok(Arc::clone(s));
        }
        let s = SharedStore::open(&self.store)?;
        *guard = Some(Arc::clone(&s));
        Ok(s)
    }

    /// Clear cached day handles so newly ingested days and dictionaries become visible immediately.
    pub fn reload_sources(&self) {
        lock(&self.sources).clear();
        if let Some(shared) = lock(&self.shared).as_ref().cloned() {
            let _ = shared.reload_dictionaries();
        }
    }

    pub fn days(&self) -> Res<Vec<StoreDay>> {
        Ok(StoreSource::snapshot_days(&self.store)?)
    }

    pub fn dims(&self, day: u32) -> Res<Vec<DimBounds>> {
        let src = self.source(day)?;
        let mut out = Vec::new();
        for d in src.dimensions() {
            let regions = src.regions(&d.id)?;
            if regions.is_empty() {
                continue;
            }
            let min_rx = regions.iter().map(|r| r.x).min().unwrap_or(0);
            let min_rz = regions.iter().map(|r| r.z).min().unwrap_or(0);
            let max_rx = regions.iter().map(|r| r.x).max().unwrap_or(0);
            let max_rz = regions.iter().map(|r| r.z).max().unwrap_or(0);
            out.push(DimBounds {
                dim: d.id.clone(),
                min_rx,
                min_rz,
                max_rx,
                max_rz,
            });
        }
        out.sort_by(|a, b| a.dim.cmp(&b.dim));
        Ok(out)
    }

    /// Lowest and highest block height of a dimension on a day.
    pub fn y_range(&self, day: u32, dim: &str) -> Res<(i32, i32)> {
        Ok(self.source(day)?.y_range(dim)?)
    }

    /// Regions whose blocks inside the view differ between `v.day` and `v.base`.
    pub fn changed_regions(&self, v: &View) -> Res<Vec<RegionPos>> {
        let base = v.base.ok_or("no day to compare with")?;
        let mut all = self.source(v.day)?.regions(&v.dim)?;
        all.extend(self.source(base)?.regions(&v.dim)?);
        all.sort_unstable();
        all.dedup();
        let mut out = Vec::new();
        for r in all {
            if self.region_key(v, v.day, r)? != self.region_key(v, base, r)? {
                out.push(r);
            }
        }
        Ok(out)
    }

    pub fn source(&self, day: u32) -> Res<Arc<StoreSource>> {
        if let Some(s) = lock(&self.sources).get(&day) {
            return Ok(s.clone());
        }
        let shared = self.shared()?;
        let s = Arc::new(StoreSource::open_shared(shared, day)?);
        lock(&self.sources).insert(day, s.clone());
        Ok(s)
    }

    /// The highest block (that is not air) of one column inside `v`.
    pub fn probe(&self, v: &View, x: i32, z: i32) -> Res<Option<ProbeHit>> {
        let src = self.source(v.day)?;
        let floor = v.floor();
        let chunk = ChunkPos {
            x: x.div_euclid(16),
            z: z.div_euclid(16),
        };
        if let Some(c) = src.window(floor, v.hi).read_chunk(&v.dim, chunk)? {
            let column = (z.rem_euclid(16) * 16 + x.rem_euclid(16)) as usize;
            for s in c.sections.iter().rev() {
                let base = i32::from(s.y) * 16;
                for ly in (0..16).rev() {
                    let y = base + ly;
                    if y > v.hi || y < floor {
                        continue;
                    }
                    let b = s.blocks.get(ly as usize * 256 + column);
                    if !b.name.ends_with("air") {
                        let props: Vec<String> = b
                            .properties
                            .iter()
                            .map(|(k, val)| format!("{k}={val}"))
                            .collect();
                        return Ok(Some(ProbeHit {
                            y,
                            block: b.name.clone(),
                            state: props.join(", "),
                        }));
                    }
                }
            }
        }
        Ok(None)
    }

    /// What the top of one column inside `v` was over all days: the first day, and every day on
    /// which it became something else.
    pub fn history(&self, v: &View, x: i32, z: i32) -> Res<Vec<(u32, Option<ProbeHit>)>> {
        let r = RegionPos {
            x: x.div_euclid(512),
            z: z.div_euclid(512),
        };
        let mut out: Vec<(u32, Option<ProbeHit>)> = Vec::new();
        let mut last = None;
        for (day, region) in self.shared()?.region_days(&v.dim, r)? {
            // The same region as the day before: nothing in it changed.
            if last == Some(region) {
                continue;
            }
            last = Some(region);
            let hit = match region {
                Some(_) => self.probe(&View { day, ..v.clone() }, x, z)?,
                None => None,
            };
            if out.last().is_none_or(|(_, before)| *before != hit) {
                out.push((day, hit));
            }
        }
        Ok(out)
    }

    pub(crate) fn region_key(&self, v: &View, day: u32, r: RegionPos) -> Res<Option<Key>> {
        let src = self.source(day)?;
        Ok(src.window(v.floor(), v.hi).key(&v.dim, r)?)
    }

    pub(crate) fn tile_key_cancellable(
        &self,
        v: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Key>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let mut h = blake3::Hasher::new();
        // Raise the number when tiles of that kind are drawn differently.
        h.update(if v.base.is_some() { b"diff2" } else { b"tile1" });
        h.update(&self.pal.fingerprint().to_le_bytes());
        for n in [
            level,
            v.lo,
            v.hi,
            i32::from(v.ghost),
            i32::from(v.base.is_some()),
        ] {
            h.update(&n.to_le_bytes());
        }
        if level < 0 {
            let mut any = false;
            for (cx, cy) in children(x, y) {
                match self.tile_key_cancellable(v, level + 1, cx, cy, cancel)? {
                    TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
                    TileOutcome::Ready(k) => {
                        any |= k.is_some();
                        h.update(&k.unwrap_or_default());
                    }
                }
            }
            return Ok(TileOutcome::Ready(any.then(|| *h.finalize().as_bytes())));
        }
        let n = 1 << level;
        let r = RegionPos {
            x: x.div_euclid(n),
            z: y.div_euclid(n),
        };
        for t in [x.rem_euclid(n), y.rem_euclid(n), r.x, r.z] {
            h.update(&t.to_le_bytes());
        }
        let own = self.region_key(v, v.day, r)?;
        if let Some(base) = v.base {
            let old = self.region_key(v, base, r)?;
            if own == old {
                return Ok(TileOutcome::Ready(None));
            }
            h.update(&own.unwrap_or_default());
            h.update(&old.unwrap_or_default());
        } else {
            let Some(own) = own else {
                return Ok(TileOutcome::Ready(None));
            };
            h.update(&own);
            // Shading and biome blending read the neighbouring regions.
            for dz in -1..=1 {
                for dx in -1..=1 {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(TileOutcome::Cancelled);
                    }
                    let near = RegionPos {
                        x: r.x + dx,
                        z: r.z + dz,
                    };
                    h.update(&self.region_key(v, v.day, near)?.unwrap_or_default());
                }
            }
        }
        Ok(TileOutcome::Ready(Some(*h.finalize().as_bytes())))
    }

    pub(crate) fn path(&self, key: &Key) -> PathBuf {
        let hex = blake3::Hash::from(*key).to_hex().to_string();
        self.cache.join(&hex[..2]).join(format!("{hex}.png"))
    }

    pub(crate) fn render_uncached_rgba_cancellable(
        &self,
        v: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        if level < 0 {
            self.compose_cancellable(v, level, x, y, cancel)
        } else if v.base.is_some() {
            self.changes_cancellable(v, x, y, cancel)
        } else if level == 0 {
            self.flat_cancellable(v, x, y, cancel)
        } else {
            self.textured_cancellable(v, level, x, y, cancel)
        }
    }

    /// PNG of a tile, from the cache or drawn now. `None` = nothing to show.
    pub fn tile(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        match self.tile_cancellable(v, level, x, y, never_cancelled())? {
            TileOutcome::Ready(v) => Ok(v),
            TileOutcome::Cancelled => Ok(None),
        }
    }

    /// Cancellable PNG of a tile, from the cache or drawn now.
    pub fn tile_cancellable(
        &self,
        v: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        // Single layers far out are put together from thumbnails, which is quick enough not to
        // keep the result.
        if level <= -3 && v.lo == v.hi && v.base.is_none() {
            return match self.overview_cancellable(v, level, x, y, cancel)? {
                TileOutcome::Cancelled => Ok(TileOutcome::Cancelled),
                TileOutcome::Ready(Some(p)) => Ok(TileOutcome::Ready(Some(encode_png(&p)?))),
                TileOutcome::Ready(None) => Ok(TileOutcome::Ready(None)),
            };
        }
        let key = match self.tile_key_cancellable(v, level, x, y, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(Some(k)) => k,
            TileOutcome::Ready(None) => return Ok(TileOutcome::Ready(None)),
        };
        let path = self.path(&key);
        if let Ok(data) = std::fs::read(&path) {
            return Ok(TileOutcome::Ready((!data.is_empty()).then_some(data)));
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let rgba = match self.render_uncached_rgba_cancellable(v, level, x, y, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(rgba) => rgba,
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let data = match &rgba {
            Some(p) => encode_png(p)?,
            None => Vec::new(),
        };
        self.save(&path, &data)?;
        Ok(TileOutcome::Ready(rgba.map(|_| data)))
    }

    /// 512x512 RGBA pixels of a tile, sharing the same on-disk PNG cache as [`Renderer::tile`].
    pub fn tile_rgba(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        match self.tile_rgba_cancellable(v, level, x, y, never_cancelled())? {
            TileOutcome::Ready(v) => Ok(v),
            TileOutcome::Cancelled => Ok(None),
        }
    }

    /// Cancellable 512x512 RGBA pixels of a tile, sharing the same on-disk PNG cache.
    pub fn tile_rgba_cancellable(
        &self,
        v: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        if level <= -3 && v.lo == v.hi && v.base.is_none() {
            return self.overview_cancellable(v, level, x, y, cancel);
        }
        let key = match self.tile_key_cancellable(v, level, x, y, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(Some(k)) => k,
            TileOutcome::Ready(None) => return Ok(TileOutcome::Ready(None)),
        };
        let path = self.path(&key);
        if let Ok(data) = std::fs::read(&path) {
            return if data.is_empty() {
                Ok(TileOutcome::Ready(None))
            } else {
                Ok(TileOutcome::Ready(Some(decode_png(&data)?)))
            };
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let rgba = match self.render_uncached_rgba_cancellable(v, level, x, y, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(rgba) => rgba,
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let data = match &rgba {
            Some(p) => encode_png(p)?,
            None => Vec::new(),
        };
        self.save(&path, &data)?;
        Ok(TileOutcome::Ready(rgba))
    }

    fn save(&self, path: &Path, data: &[u8]) -> Res<()> {
        let dir = path.parent().ok_or("cache path")?;
        std::fs::create_dir_all(dir)?;
        let n = self.temp.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("tmp-{}-{n}", std::process::id()));
        std::fs::write(&tmp, data)?;
        // Another thread may have written the same tile meanwhile.
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    }

    fn gbuffer(&self, v: &View, day: u32, r: RegionPos) -> Res<Option<Arc<Gbuffer>>> {
        let Some(content) = self.region_key(v, day, r)? else {
            return Ok(None);
        };
        let key = (r.x, r.z, content);
        let slot = {
            let mut b = lock(&self.buffers);
            b.clock += 1;
            let now = b.clock;
            if !b.map.contains_key(&key) && b.map.len() >= self.keep.load(Ordering::Relaxed) {
                if let Some(old) = b.map.iter().min_by_key(|e| e.1 .0).map(|e| *e.0) {
                    b.map.remove(&old);
                }
            }
            let e = b.map.entry(key).or_default();
            e.0 = now;
            e.1.clone()
        };
        // Nothing in here may wait for the rayon pool: other pool threads may be waiting for us.
        let done = slot
            .get_or_init(|| self.extract(v, day, r).map_err(|e| e.to_string()))
            .clone();
        if done.is_err() {
            // Do not remember a failure: the next request tries again.
            let mut b = lock(&self.buffers);
            if b.map.get(&key).is_some_and(|e| Arc::ptr_eq(&e.1, &slot)) {
                b.map.remove(&key);
            }
        }
        Ok(Some(done?))
    }

    fn gbuffer_cancellable(
        &self,
        v: &View,
        day: u32,
        r: RegionPos,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Arc<Gbuffer>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        Ok(TileOutcome::Ready(self.gbuffer(v, day, r)?))
    }

    fn extract(&self, v: &View, day: u32, r: RegionPos) -> Res<Arc<Gbuffer>> {
        let src = self.source(day)?;
        let window = src.window(v.floor(), v.hi);
        let opts = ExtractOptions {
            min_y: Some(v.floor()),
            max_y: Some(v.hi),
        };
        let cls = PaletteClassifier(&self.pal);
        Ok(Arc::new(extract_region_with(
            &window, &v.dim, r, &cls, opts,
        )?))
    }

    fn neighbourhood_cancellable(
        &self,
        v: &View,
        r: RegionPos,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<Option<Arc<Gbuffer>>>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let items: Vec<TileOutcome<Arc<Gbuffer>>> = (0..9)
            .into_par_iter()
            .map(|i| {
                let near = RegionPos {
                    x: r.x + i % 3 - 1,
                    z: r.z + i / 3 - 1,
                };
                self.gbuffer_cancellable(v, v.day, near, cancel)
            })
            .collect::<Res<_>>()?;
        let mut out = Vec::with_capacity(9);
        for item in items {
            match item {
                TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
                TileOutcome::Ready(g) => out.push(g),
            }
        }
        Ok(TileOutcome::Ready(Some(out)))
    }

    fn flat_cancellable(
        &self,
        v: &View,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        let near = match self.neighbourhood_cancellable(v, RegionPos { x, z: y }, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(Some(n)) => n,
            TileOutcome::Ready(None) => return Ok(TileOutcome::Ready(None)),
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let around: Around =
            std::array::from_fn(|z| std::array::from_fn(|x| near[z * 3 + x].as_deref()));
        let Some(center) = around[1][1] else {
            return Ok(TileOutcome::Ready(None));
        };
        let shaded = shade_cpu(&prepare_for(&around, &self.pal, false));
        let mut out: Vec<u8> = shaded.rgba.iter().flatten().copied().collect();
        if v.ghost {
            for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                dim(px, v.lo - i32::from(center.height[i]));
            }
        }
        Ok(TileOutcome::Ready(visible(out)))
    }

    fn textured_cancellable(
        &self,
        v: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        let n = 1 << level;
        let r = RegionPos {
            x: x.div_euclid(n),
            z: y.div_euclid(n),
        };
        let near = match self.neighbourhood_cancellable(v, r, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(Some(n)) => n,
            TileOutcome::Ready(None) => return Ok(TileOutcome::Ready(None)),
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let around: Around =
            std::array::from_fn(|z| std::array::from_fn(|x| near[z * 3 + x].as_deref()));
        let Some(center) = around[1][1] else {
            return Ok(TileOutcome::Ready(None));
        };
        let scale = n as usize;
        let atlas =
            self.atlases[level as usize - 2].get_or_init(|| Atlas::build(&self.pal, scale as u32));
        let (tx, tz) = (x.rem_euclid(n) as usize, y.rem_euclid(n) as usize);
        let edge = 32 / scale as u32;
        let inp = prepare_for(&around, &self.pal, true);
        let Some(t) = render_tile_textured(&inp, atlas, edge, tx as u32, tz as u32) else {
            return Ok(TileOutcome::Ready(None));
        };
        let mut out = vec![0u8; TILE * TILE * 4];
        let channels = if t.opaque { 3 } else { 4 };
        for (o, i) in out
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(t.data.chunks_exact(channels))
        {
            *o = [i[0], i[1], i[2], if channels == 4 { i[3] } else { 255 }];
        }
        if v.ghost {
            let blocks = TILE / scale;
            for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let bx = tx * blocks + (i % TILE) / scale;
                let bz = tz * blocks + (i / TILE) / scale;
                dim(px, v.lo - i32::from(center.height[bz * REGION + bx]));
            }
        }
        Ok(TileOutcome::Ready(visible(out)))
    }

    /// Blocks that differ from the base day, coloured by what happened to the surface.
    fn changes_cancellable(
        &self,
        v: &View,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        let base = v.base.ok_or("no day to compare with")?;
        let r = RegionPos { x, z: y };
        let new = match self.gbuffer_cancellable(v, v.day, r, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(g) => g,
        };
        let old = match self.gbuffer_cancellable(v, base, r, cancel)? {
            TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
            TileOutcome::Ready(g) => g,
        };
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let cell = |g: &Option<Arc<Gbuffer>>, i: usize| match g {
            Some(g) if g.block[i] != 0 => Some((i32::from(g.height[i]), g.block[i])),
            _ => None,
        };
        // Block numbers belong to one G-buffer, so names are compared, once per pair.
        let mut same_name: HashMap<(u16, u16), bool> = HashMap::new();
        let mut same = |a: u16, b: u16| {
            *same_name.entry((a, b)).or_insert_with(
                || matches!((&new, &old), (Some(n), Some(o)) if n.name(a) == o.name(b)),
            )
        };
        let mut out = vec![0u8; TILE * TILE * 4];
        for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let color = match (cell(&new, i), cell(&old, i)) {
                (Some((y, a)), Some((was, b))) => match y.cmp(&was) {
                    std::cmp::Ordering::Greater => ADDED,
                    std::cmp::Ordering::Less => REMOVED,
                    std::cmp::Ordering::Equal if same(a, b) => continue,
                    std::cmp::Ordering::Equal => REPLACED,
                },
                (Some(_), None) => ADDED,
                (None, Some(_)) => REMOVED,
                (None, None) => continue,
            };
            *px = color;
        }
        Ok(TileOutcome::Ready(visible(out)))
    }

    fn overview_cancellable(
        &self,
        v: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let n = 1i32 << -level;
        let size = TILE / n as usize;
        let src = self.source(v.day)?;
        let slabs = Slabs {
            src: &src,
            dim: &v.dim,
            ghost: v.ghost,
        };
        let thumbs = Thumbs {
            cache: &self.thumbs,
            pal: &self.pal,
        };
        let parts: Vec<TileOutcome<Vec<u8>>> = (0..n * n)
            .into_par_iter()
            .map(|i| {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(TileOutcome::Cancelled);
                }
                let r = RegionPos {
                    x: x * n + i % n,
                    z: y * n + i / n,
                };
                Ok(TileOutcome::Ready(thumbs.layer(slabs, r, v.lo)?))
            })
            .collect::<Res<_>>()?;
        let mut out = vec![0u8; TILE * TILE * 4];
        for (i, outcome) in parts.into_iter().enumerate() {
            let part = match outcome {
                TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
                TileOutcome::Ready(Some(p)) => p,
                TileOutcome::Ready(None) => continue,
            };
            let (ox, oy) = (i % n as usize * size, i / n as usize * size);
            shrink(&part, EDGE / size, &mut out, ox, oy);
        }
        Ok(TileOutcome::Ready(visible(out)))
    }

    fn compose_cancellable(
        &self,
        v: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<TileOutcome<Vec<u8>>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let parts: Vec<TileOutcome<Vec<u8>>> = children(x, y)
            .into_par_iter()
            .map(|(cx, cy)| self.tile_rgba_cancellable(v, level + 1, cx, cy, cancel))
            .collect::<Res<_>>()?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(TileOutcome::Cancelled);
        }
        let mut out = vec![0u8; TILE * TILE * 4];
        for (i, outcome) in parts.into_iter().enumerate() {
            let src = match outcome {
                TileOutcome::Cancelled => return Ok(TileOutcome::Cancelled),
                TileOutcome::Ready(Some(src)) => src,
                TileOutcome::Ready(None) => continue,
            };
            if src.len() != TILE * TILE * 4 {
                return Err("damaged cached tile".into());
            }
            let (ox, oy) = ((i % 2) * TILE / 2, (i / 2) * TILE / 2);
            for py in 0..TILE / 2 {
                for px in 0..TILE / 2 {
                    let at = |dx: usize, dy: usize| {
                        let o = ((py * 2 + dy) * TILE + px * 2 + dx) * 4;
                        &src[o..o + 4]
                    };
                    let four = [at(0, 0), at(1, 0), at(0, 1), at(1, 1)];
                    let alpha: u32 = four.iter().map(|p| u32::from(p[3])).sum();
                    if alpha == 0 {
                        continue;
                    }
                    let o = ((oy + py) * TILE + ox + px) * 4;
                    for c in 0..3 {
                        let sum: u32 = four.iter().map(|p| u32::from(p[c]) * u32::from(p[3])).sum();
                        out[o + c] = (sum / alpha) as u8;
                    }
                    // A single changed block must stay visible however far out.
                    out[o + 3] = if v.base.is_some() {
                        four.iter().map(|p| p[3]).max().unwrap_or(0)
                    } else {
                        (alpha / 4) as u8
                    };
                }
            }
        }
        Ok(TileOutcome::Ready(visible(out)))
    }
}

/// Average `f x f` pixels of a thumbnail into the tile at `(ox, oy)`, weighted by opacity.
fn shrink(src: &[u8], f: usize, out: &mut [u8], ox: usize, oy: usize) {
    for py in 0..EDGE / f {
        for px in 0..EDGE / f {
            let mut sum = [0u32; 4];
            for dy in 0..f {
                for dx in 0..f {
                    let p = &src[((py * f + dy) * EDGE + px * f + dx) * 4..][..4];
                    for c in 0..3 {
                        sum[c] += u32::from(p[c]) * u32::from(p[3]);
                    }
                    sum[3] += u32::from(p[3]);
                }
            }
            if sum[3] == 0 {
                continue;
            }
            let o = ((oy + py) * TILE + ox + px) * 4;
            for c in 0..3 {
                out[o + c] = (sum[c] / sum[3]) as u8;
            }
            out[o + 3] = (sum[3] / (f * f) as u32) as u8;
        }
    }
}

fn children(x: i32, y: i32) -> [(i32, i32); 4] {
    [
        (x * 2, y * 2),
        (x * 2 + 1, y * 2),
        (x * 2, y * 2 + 1),
        (x * 2 + 1, y * 2 + 1),
    ]
}

/// Darken a pixel that lies `depth` blocks below the viewed layer.
fn dim(px: &mut [u8; 4], depth: i32) {
    if depth <= 0 {
        return;
    }
    let f = 0.55 - 0.35 * (depth.min(GHOST_DEPTH) as f32 / GHOST_DEPTH as f32);
    for c in &mut px[..3] {
        *c = (f32::from(*c) * f) as u8;
    }
}

fn visible(rgba: Vec<u8>) -> Option<Vec<u8>> {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[3] != 0)
        .then_some(rgba)
}

pub(crate) fn encode_png(rgba: &[u8]) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, TILE as u32, TILE as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    let mut w = enc.write_header()?;
    w.write_image_data(rgba)?;
    w.finish()?;
    Ok(out)
}

pub(crate) fn decode_png(data: &[u8]) -> Res<Vec<u8>> {
    let mut reader = png::Decoder::new(data).read_info()?;
    let mut out = vec![0; reader.output_buffer_size()];
    reader.next_frame(&mut out)?;
    if out.len() != TILE * TILE * 4 {
        return Err("damaged cached tile".into());
    }
    Ok(out)
}
