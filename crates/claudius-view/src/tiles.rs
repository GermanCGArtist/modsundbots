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
use claudius_store::{Cache, StoreDay, StoreSource};
use claudius_world::ChunkSource;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// Edge of every tile in pixels.
const TILE: usize = 512;
/// How far a single layer looks down through air.
pub const GHOST_DEPTH: i32 = 32;
/// Region G-buffers kept in memory (about 3.4 MB each).
const GBUFFERS: usize = 1000;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Key = [u8; 32];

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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    sources: Mutex<HashMap<u32, Arc<StoreSource>>>,
    buffers: Mutex<Buffers>,
    temp: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Renderer {
    pub fn new(store: PathBuf, pal: BlockPalette) -> Res<Self> {
        Ok(Self {
            thumbs: Cache::open(&store.join("thumbs.db"))?,
            cache: store.join("tiles"),
            store,
            pal,
            atlases: Default::default(),
            sources: Mutex::default(),
            buffers: Mutex::default(),
            temp: AtomicU64::new(0),
        })
    }

    pub fn store_dir(&self) -> &Path {
        &self.store
    }

    /// Clear cached day handles so newly ingested days become visible immediately.
    pub fn reload_sources(&self) {
        lock(&self.sources).clear();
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

    pub fn source(&self, day: u32) -> Res<Arc<StoreSource>> {
        if let Some(s) = lock(&self.sources).get(&day) {
            return Ok(s.clone());
        }
        let s = Arc::new(StoreSource::open(&self.store, day)?);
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

    fn region_key(&self, v: &View, day: u32, r: RegionPos) -> Res<Option<Key>> {
        let src = self.source(day)?;
        Ok(src.window(v.floor(), v.hi).key(&v.dim, r)?)
    }

    /// Identifies what tile `(level, x, y)` shows. `None` = nothing there.
    fn tile_key(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Key>> {
        let mut h = blake3::Hasher::new();
        h.update(b"tile1");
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
                let k = self.tile_key(v, level + 1, cx, cy)?;
                any |= k.is_some();
                h.update(&k.unwrap_or_default());
            }
            return Ok(any.then(|| *h.finalize().as_bytes()));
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
                return Ok(None);
            }
            h.update(&own.unwrap_or_default());
            h.update(&old.unwrap_or_default());
        } else {
            let Some(own) = own else { return Ok(None) };
            h.update(&own);
            // Shading and biome blending read the neighbouring regions.
            for dz in -1..=1 {
                for dx in -1..=1 {
                    let near = RegionPos {
                        x: r.x + dx,
                        z: r.z + dz,
                    };
                    h.update(&self.region_key(v, v.day, near)?.unwrap_or_default());
                }
            }
        }
        Ok(Some(*h.finalize().as_bytes()))
    }

    fn path(&self, key: &Key) -> PathBuf {
        let hex = blake3::Hash::from(*key).to_hex().to_string();
        self.cache.join(&hex[..2]).join(format!("{hex}.png"))
    }

    fn render_uncached_rgba(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        if level < 0 {
            self.compose(v, level, x, y)
        } else if v.base.is_some() {
            self.changes(v, x, y)
        } else if level == 0 {
            self.flat(v, x, y)
        } else {
            self.textured(v, level, x, y)
        }
    }

    /// PNG of a tile, from the cache or drawn now. `None` = nothing to show.
    pub fn tile(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        // Single layers far out are put together from thumbnails, which is quick enough not to
        // keep the result.
        if level <= -3 && v.lo == v.hi && v.base.is_none() {
            return match self.overview(v, level, x, y)? {
                Some(p) => Ok(Some(encode_png(&p)?)),
                None => Ok(None),
            };
        }
        let Some(key) = self.tile_key(v, level, x, y)? else {
            return Ok(None);
        };
        let path = self.path(&key);
        if let Ok(data) = std::fs::read(&path) {
            return Ok((!data.is_empty()).then_some(data));
        }
        let rgba = self.render_uncached_rgba(v, level, x, y)?;
        let data = match &rgba {
            Some(p) => encode_png(p)?,
            None => Vec::new(),
        };
        self.save(&path, &data)?;
        Ok(rgba.map(|_| data))
    }

    /// 512x512 RGBA pixels of a tile, sharing the same on-disk PNG cache as [`Renderer::tile`].
    pub fn tile_rgba(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        if level <= -3 && v.lo == v.hi && v.base.is_none() {
            return self.overview(v, level, x, y);
        }
        let Some(key) = self.tile_key(v, level, x, y)? else {
            return Ok(None);
        };
        let path = self.path(&key);
        if let Ok(data) = std::fs::read(&path) {
            return if data.is_empty() {
                Ok(None)
            } else {
                Ok(Some(decode_png(&data)?))
            };
        }
        let rgba = self.render_uncached_rgba(v, level, x, y)?;
        let data = match &rgba {
            Some(p) => encode_png(p)?,
            None => Vec::new(),
        };
        self.save(&path, &data)?;
        Ok(rgba)
    }

    fn save(&self, path: &Path, data: &[u8]) -> Res<()> {
        let dir = path.parent().ok_or("cache path")?;
        std::fs::create_dir_all(dir)?;
        let n = self.temp.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!("tmp-{}-{n}", std::process::id()));
        std::fs::write(&tmp, data)?;
        // Another thread may have written the same tile meanwhile.
        if std::fs::rename(&tmp, path).is_err() {
            std::fs::remove_file(&tmp)?;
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
            if !b.map.contains_key(&key) && b.map.len() >= GBUFFERS {
                if let Some(old) = b.map.iter().min_by_key(|e| e.1 .0).map(|e| *e.0) {
                    b.map.remove(&old);
                }
            }
            let e = b.map.entry(key).or_default();
            e.0 = now;
            e.1.clone()
        };
        // Nothing in here may wait for the rayon pool: other pool threads may be waiting for us.
        let done = slot.get_or_init(|| self.extract(v, day, r).map_err(|e| e.to_string()));
        Ok(Some(done.clone()?))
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

    fn neighbourhood(&self, v: &View, r: RegionPos) -> Res<Vec<Option<Arc<Gbuffer>>>> {
        (0..9)
            .into_par_iter()
            .map(|i| {
                let near = RegionPos {
                    x: r.x + i % 3 - 1,
                    z: r.z + i / 3 - 1,
                };
                self.gbuffer(v, v.day, near)
            })
            .collect()
    }

    fn flat(&self, v: &View, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        let near = self.neighbourhood(v, RegionPos { x, z: y })?;
        let around: Around =
            std::array::from_fn(|z| std::array::from_fn(|x| near[z * 3 + x].as_deref()));
        let Some(center) = around[1][1] else {
            return Ok(None);
        };
        let shaded = shade_cpu(&prepare_for(&around, &self.pal, false));
        let mut out: Vec<u8> = shaded.rgba.iter().flatten().copied().collect();
        if v.ghost {
            for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                dim(px, v.lo - i32::from(center.height[i]));
            }
        }
        Ok(visible(out))
    }

    fn textured(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        let n = 1 << level;
        let r = RegionPos {
            x: x.div_euclid(n),
            z: y.div_euclid(n),
        };
        let near = self.neighbourhood(v, r)?;
        let around: Around =
            std::array::from_fn(|z| std::array::from_fn(|x| near[z * 3 + x].as_deref()));
        let Some(center) = around[1][1] else {
            return Ok(None);
        };
        let scale = n as usize;
        let atlas =
            self.atlases[level as usize - 2].get_or_init(|| Atlas::build(&self.pal, scale as u32));
        let (tx, tz) = (x.rem_euclid(n) as usize, y.rem_euclid(n) as usize);
        let edge = 32 / scale as u32;
        let inp = prepare_for(&around, &self.pal, true);
        let Some(t) = render_tile_textured(&inp, atlas, edge, tx as u32, tz as u32) else {
            return Ok(None);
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
        Ok(visible(out))
    }

    /// Blocks that differ from the base day, in magenta.
    fn changes(&self, v: &View, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        let base = v.base.ok_or("no day to compare with")?;
        let r = RegionPos { x, z: y };
        let new = self.gbuffer(v, v.day, r)?;
        let old = self.gbuffer(v, base, r)?;
        let cell = |g: &Option<Arc<Gbuffer>>, i: usize| match g {
            Some(g) if g.block[i] != 0 => Some((g.name(g.block[i]).to_string(), g.height[i])),
            _ => None,
        };
        let same = |i: usize| match (&new, &old) {
            (Some(a), Some(b)) => {
                a.height[i] == b.height[i] && a.name(a.block[i]) == b.name(b.block[i])
            }
            _ => cell(&new, i).is_none() && cell(&old, i).is_none(),
        };
        let mut out = vec![0u8; TILE * TILE * 4];
        for (i, px) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if !same(i) {
                *px = [255, 0, 255, 220];
            }
        }
        Ok(visible(out))
    }

    fn overview(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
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
        let parts: Vec<Option<Vec<u8>>> = (0..n * n)
            .into_par_iter()
            .map(|i| {
                let r = RegionPos {
                    x: x * n + i % n,
                    z: y * n + i / n,
                };
                thumbs.layer(slabs, r, v.lo)
            })
            .collect::<Res<_>>()?;
        let mut out = vec![0u8; TILE * TILE * 4];
        for (i, part) in parts.into_iter().enumerate() {
            let Some(part) = part else { continue };
            let (ox, oy) = (i % n as usize * size, i / n as usize * size);
            shrink(&part, EDGE / size, &mut out, ox, oy);
        }
        Ok(visible(out))
    }

    fn compose(&self, v: &View, level: i32, x: i32, y: i32) -> Res<Option<Vec<u8>>> {
        let parts: Vec<Option<Vec<u8>>> = children(x, y)
            .into_par_iter()
            .map(|(cx, cy)| self.tile_rgba(v, level + 1, cx, cy))
            .collect::<Res<_>>()?;
        let mut out = vec![0u8; TILE * TILE * 4];
        for (i, part) in parts.into_iter().enumerate() {
            let Some(src) = part else { continue };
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
        Ok(visible(out))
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

fn encode_png(rgba: &[u8]) -> Res<Vec<u8>> {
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

fn decode_png(data: &[u8]) -> Res<Vec<u8>> {
    let mut reader = png::Decoder::new(data).read_info()?;
    let mut out = vec![0; reader.output_buffer_size()];
    reader.next_frame(&mut out)?;
    if out.len() != TILE * TILE * 4 {
        return Err("damaged cached tile".into());
    }
    Ok(out)
}
