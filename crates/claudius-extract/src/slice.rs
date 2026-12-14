//! Slice extraction (DESIGN.md 5.8): rays along one axis from a plane, first mode "cutaway".
//!
//! For every cell of the image a ray starts on the plane (or at `near` blocks behind it) and
//! marches along the viewing direction until it hits a solid block. Liquid on the way is
//! recorded and the ray continues to the floor below it, like in the top-down extractor.
//! Chunks are loaded in strips (one chunk row of the image at a time), so every chunk is
//! decoded exactly once and memory stays bounded.

use super::{Class, Classifier, Interner, SectionView};
use claudius_core::{ChunkPos, Error, Result};
use claudius_world::{ChunkColumn, ChunkSource};
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

// Thread time (nanoseconds) spent in the parts of `extract_heights`, for diagnosis.
static NS_DECODE: AtomicU64 = AtomicU64::new(0);
static NS_INDEX: AtomicU64 = AtomicU64::new(0);
static NS_SCAN: AtomicU64 = AtomicU64::new(0);

/// Thread seconds spent in `extract_heights` since the last call: reading and parsing chunks,
/// building the section views, scanning the block columns. Resets the counters.
pub fn take_height_timing() -> (f64, f64, f64) {
    let f = |a: &AtomicU64| a.swap(0, Ordering::Relaxed) as f64 / 1e9;
    (f(&NS_DECODE), f(&NS_INDEX), f(&NS_SCAN))
}

/// Viewing axis of a slice. The plane is perpendicular to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    X,
    Z,
    Y,
}

impl Axis {
    pub fn parse(s: &str) -> Option<Axis> {
        match s.to_ascii_lowercase().as_str() {
            "x" => Some(Axis::X),
            "z" => Some(Axis::Z),
            "y" => Some(Axis::Y),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Axis::X => "x",
            Axis::Z => "z",
            Axis::Y => "y",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SliceSpec {
    pub axis: Axis,
    /// Plane coordinate along `axis`.
    pub at: i32,
    /// View towards increasing coordinates (`+`) or decreasing ones (`-`).
    pub forward: bool,
    /// Inclusive extent along the horizontal image axis (z for axis x, x for axis z and y).
    pub range: (i32, i32),
    /// Axis y only: inclusive extent of the image rows (z).
    pub range2: (i32, i32),
    /// Axes x and z: inclusive vertical extent (block Y) of the image rows.
    pub y_range: (i32, i32),
    /// Depth interval [near, far) in blocks from the plane that the rays cover.
    pub near: i32,
    pub far: i32,
    /// A ray that starts inside solid blocks first travels through them to open space.
    pub skip_inside: bool,
}

impl SliceSpec {
    pub fn width(&self) -> usize {
        (self.range.1 - self.range.0 + 1).max(0) as usize
    }

    pub fn height(&self) -> usize {
        match self.axis {
            Axis::Y => (self.range2.1 - self.range2.0 + 1).max(0) as usize,
            _ => (self.y_range.1 - self.y_range.0 + 1).max(0) as usize,
        }
    }

    /// World position of the plane cell shown at image pixel (col, row), and the unit step of
    /// the ray as (dx, dy, dz).
    pub fn origin(&self, col: usize, row: usize) -> ([i32; 3], [i32; 3]) {
        let s = if self.forward { 1 } else { -1 };
        let (c, r) = (col as i32, row as i32);
        match self.axis {
            // facing +x: right is south (+z); facing -x: right is north (-z)
            Axis::X => {
                let z = if self.forward {
                    self.range.0 + c
                } else {
                    self.range.1 - c
                };
                ([self.at, self.y_range.1 - r, z], [s, 0, 0])
            }
            // facing +z (south): right is west (-x); facing -z (north): right is east (+x)
            Axis::Z => {
                let x = if self.forward {
                    self.range.1 - c
                } else {
                    self.range.0 + c
                };
                ([x, self.y_range.1 - r, self.at], [0, 0, s])
            }
            // looking down: columns +x, rows +z (north at the top); looking up: x mirrored
            Axis::Y => {
                let x = if self.forward {
                    self.range.1 - c
                } else {
                    self.range.0 + c
                };
                ([x, self.at, self.range2.0 + r], [0, s, 0])
            }
        }
    }
}

/// Result for one cell. Ids index `SliceBuffer::names` (0 = nothing).
#[derive(Clone, Copy, Debug, Default)]
pub struct SliceCell {
    /// Visible block: the liquid if the ray met liquid first, else the solid block.
    pub block: u16,
    /// Distance in blocks from the plane to the visible block.
    pub depth: u16,
    /// Solid block under the liquid (equals `block` without liquid, 0 if the ray ended in liquid).
    pub floor_block: u16,
    pub floor_depth: u16,
    /// Biome id at the visible block (see [`Classifier::biome_id`]).
    pub biome: u16,
}

pub struct SliceBuffer {
    pub width: usize,
    pub height: usize,
    pub names: Vec<String>,
    /// Row-major, row 0 = top of the image.
    pub cells: Vec<SliceCell>,
    pub chunks: u32,
}

struct LoadedChunk<'a> {
    views: Vec<SectionView<'a>>,
    by_section: Vec<Option<usize>>,
    min_sy: i32,
}

fn view_chunk<'a>(
    chunk: &'a ChunkColumn,
    interner: &mut Interner,
    cls: &dyn Classifier,
) -> LoadedChunk<'a> {
    let views: Vec<SectionView> = chunk
        .sections
        .iter()
        .map(|s| {
            let mut class = Vec::with_capacity(s.blocks.palette.len());
            let mut id = Vec::with_capacity(s.blocks.palette.len());
            for b in &s.blocks.palette {
                let (c, i) = interner.get(b, cls);
                class.push(c);
                id.push(i);
            }
            SectionView {
                base_y: s.y as i32 * 16,
                blocks: &s.blocks,
                biomes: &s.biomes,
                class,
                id,
                overlay: Vec::new(),
                holey: Vec::new(),
                leafy: Vec::new(),
                hangs: Vec::new(),
                biome_id: s.biomes.palette.iter().map(|b| cls.biome_id(b)).collect(),
                block_light: None,
                sky_light: None,
            }
        })
        .filter(|v| !v.class.is_empty())
        .collect();
    let min_sy = views
        .iter()
        .map(|v| v.base_y.div_euclid(16))
        .min()
        .unwrap_or(0);
    let max_sy = views
        .iter()
        .map(|v| v.base_y.div_euclid(16))
        .max()
        .unwrap_or(0);
    let mut by_section = vec![None; (max_sy - min_sy + 1) as usize];
    for (i, v) in views.iter().enumerate() {
        by_section[(v.base_y.div_euclid(16) - min_sy) as usize] = Some(i);
    }
    LoadedChunk {
        views,
        by_section,
        min_sy,
    }
}

impl LoadedChunk<'_> {
    /// (class, id, biome) at local x/z and world y; `None` outside the stored sections.
    fn at(&self, lx: usize, y: i32, lz: usize) -> Option<(Class, u16, u16)> {
        let sy = y.div_euclid(16);
        let k = sy - self.min_sy;
        if k < 0 || k as usize >= self.by_section.len() {
            return None;
        }
        let v = &self.views[self.by_section[k as usize]?];
        let ly = (y - sy * 16) as usize;
        let pi = v.palette_index((ly * 16 + lz) * 16 + lx);
        Some((v.class[pi], v.id[pi], v.biome_at(lx, ly, lz)))
    }
}

/// One image column or row group sharing chunk row `key`: the cells (col, row) it covers.
fn march(
    spec: &SliceSpec,
    chunks: &HashMap<(i32, i32), LoadedChunk>,
    col: usize,
    row: usize,
) -> SliceCell {
    let (o, step) = spec.origin(col, row);
    let mut cell = SliceCell::default();
    let mut liquid: Option<(u16, i32, u16)> = None;
    let mut d = spec.near;
    let at = |d: i32| -> Option<(Class, u16, u16)> {
        let (x, y, z) = (o[0] + step[0] * d, o[1] + step[1] * d, o[2] + step[2] * d);
        chunks.get(&(x.div_euclid(16), z.div_euclid(16)))?.at(
            x.rem_euclid(16) as usize,
            y,
            z.rem_euclid(16) as usize,
        )
    };
    if spec.skip_inside {
        while d < spec.far && matches!(at(d), Some((Class::Solid, _, _))) {
            d += 1;
        }
    }
    while d < spec.far {
        match at(d) {
            Some((Class::Solid, id, biome)) => {
                match liquid {
                    Some((lid, ld, lb)) => {
                        cell.block = lid;
                        cell.depth = ld.clamp(0, u16::MAX as i32) as u16;
                        cell.biome = lb;
                        cell.floor_block = id;
                        cell.floor_depth = d.clamp(0, u16::MAX as i32) as u16;
                    }
                    None => {
                        cell.block = id;
                        cell.depth = d.clamp(0, u16::MAX as i32) as u16;
                        cell.biome = biome;
                        cell.floor_block = id;
                        cell.floor_depth = cell.depth;
                    }
                }
                return cell;
            }
            Some((Class::Liquid, id, biome)) if liquid.is_none() => {
                liquid = Some((id, d, biome));
            }
            _ => {}
        }
        d += 1;
    }
    if let Some((lid, ld, lb)) = liquid {
        // The ray ended in liquid: no floor in range.
        cell.block = lid;
        cell.depth = ld.clamp(0, u16::MAX as i32) as u16;
        cell.biome = lb;
        cell.floor_block = 0;
        cell.floor_depth = spec.far.clamp(0, u16::MAX as i32) as u16;
    }
    cell
}

/// Extract a slice. Chunks that are not fully generated count as empty space.
pub fn extract_slice(
    src: &dyn ChunkSource,
    dimension: &str,
    spec: &SliceSpec,
    cls: &dyn Classifier,
) -> Result<SliceBuffer> {
    let mut v = extract_slices(src, dimension, std::slice::from_ref(spec), cls)?;
    Ok(v.remove(0))
}

/// Extract several slices that share their image area while decoding every chunk only once.
///
/// All specs must have the same axis, direction, extents and image size. They may differ in
/// `near` / `far` / `skip_inside` (bands), and for axis y also in `at` (a height series): the
/// chunks of a horizontal cut do not depend on the height. For the axes x and z `at` must be
/// equal. The result has one buffer per spec, in the same order.
pub fn extract_slices(
    src: &dyn ChunkSource,
    dimension: &str,
    specs: &[SliceSpec],
    cls: &dyn Classifier,
) -> Result<Vec<SliceBuffer>> {
    let Some(spec0) = specs.first() else {
        return Ok(Vec::new());
    };
    let (w, h) = (spec0.width(), spec0.height());
    if w == 0 || h == 0 {
        return Err(Error::Unsupported("slice has no extent".into()));
    }
    for sp in specs {
        if sp.far <= sp.near {
            return Err(Error::Unsupported("slice depth range is empty".into()));
        }
        let same_area = sp.axis == spec0.axis
            && sp.forward == spec0.forward
            && sp.range == spec0.range
            && sp.range2 == spec0.range2
            && sp.y_range == spec0.y_range;
        if !same_area || (sp.axis != Axis::Y && sp.at != spec0.at) {
            return Err(Error::Unsupported(
                "slices decoded together must share axis, direction and area".into(),
            ));
        }
    }
    let spec = spec0;
    let strips = strips_of(spec);

    // The chunk coordinates a strip needs along the other horizontal axis (all specs together).
    let (mut lo, mut hi) = (i32::MAX, i32::MIN);
    for sp in specs {
        let (a, b) = match sp.axis {
            Axis::X | Axis::Z => {
                let a = sp.at + if sp.forward { sp.near } else { -(sp.far - 1) };
                let b = sp.at + if sp.forward { sp.far - 1 } else { -sp.near };
                (a.div_euclid(16), b.div_euclid(16))
            }
            Axis::Y => (sp.range.0.div_euclid(16), sp.range.1.div_euclid(16)),
        };
        lo = lo.min(a);
        hi = hi.max(b);
    }

    type Lines = Vec<(usize, Vec<SliceCell>)>;
    type StripOut = (Vec<String>, Vec<Lines>, u32);
    let results: Vec<Result<StripOut>> = strips
        .par_iter()
        .map(|(key, lines)| -> Result<StripOut> {
            let mut interner = Interner::new();
            // Decode the chunks of this strip once for every spec.
            let mut columns: Vec<((i32, i32), ChunkColumn)> = (lo..=hi)
                .into_par_iter()
                .filter_map(|c| {
                    let (cx, cz) = match spec.axis {
                        Axis::X => (c, *key),
                        Axis::Z => (*key, c),
                        Axis::Y => (c, *key),
                    };
                    let chunk = src
                        .read_chunk(dimension, ChunkPos { x: cx, z: cz })
                        .ok()??;
                    chunk.is_full().then_some(((cx, cz), chunk))
                })
                .collect();
            columns.sort_by_key(|(k, _)| *k);
            let n_chunks = columns.len() as u32;
            let loaded: HashMap<(i32, i32), LoadedChunk> = columns
                .iter()
                .map(|(k, c)| (*k, view_chunk(c, &mut interner, cls)))
                .collect();
            let mut per_spec: Vec<Lines> = Vec::with_capacity(specs.len());
            for sp in specs {
                let mut out = Vec::with_capacity(lines.len());
                for &i in lines {
                    let cells: Vec<SliceCell> = if sp.axis == Axis::Y {
                        (0..w).map(|col| march(sp, &loaded, col, i)).collect()
                    } else {
                        (0..h).map(|row| march(sp, &loaded, i, row)).collect()
                    };
                    out.push((i, cells));
                }
                per_spec.push(out);
            }
            Ok((interner.names, per_spec, n_chunks))
        })
        .collect();

    // Merge: strip-local ids -> one name table shared by all buffers.
    let mut table = NameTable::new();
    let mut all: Vec<Vec<SliceCell>> = specs
        .iter()
        .map(|_| vec![SliceCell::default(); w * h])
        .collect();
    let mut chunks = 0;
    for r in results {
        let (local, per_spec, n) = r?;
        chunks += n;
        let remap = table.remap(&local)?;
        for (si, lines) in per_spec.into_iter().enumerate() {
            for (i, line) in lines {
                for (k, mut c) in line.into_iter().enumerate() {
                    c.block = remap[c.block as usize];
                    c.floor_block = remap[c.floor_block as usize];
                    let (col, row) = if spec.axis == Axis::Y { (k, i) } else { (i, k) };
                    all[si][row * w + col] = c;
                }
            }
        }
    }
    // Chunks are decoded once per strip for all specs: report the same count for each.
    let per = if specs.is_empty() { 0 } else { chunks };
    Ok(all
        .into_iter()
        .map(|cells| SliceBuffer {
            width: w,
            height: h,
            names: table.names.clone(),
            cells,
            chunks: per,
        })
        .collect())
}

/// Cells that share a chunk row (axis x: z, axis z and y: x / z) form one strip, so that the
/// chunks of a strip are decoded once. Returns key (chunk coordinate of the row) -> the image
/// columns (axes x, z) or rows (axis y) in the strip.
fn strips_of(spec: &SliceSpec) -> Vec<(i32, Vec<usize>)> {
    let mut strips: HashMap<i32, Vec<usize>> = HashMap::new();
    let y = spec.axis == Axis::Y;
    let n_lines = if y { spec.height() } else { spec.width() };
    for i in 0..n_lines {
        let (col, row) = if y { (0, i) } else { (i, 0) };
        let (o, _) = spec.origin(col, row);
        let key = match spec.axis {
            Axis::Z => o[0].div_euclid(16),
            Axis::X | Axis::Y => o[2].div_euclid(16),
        };
        strips.entry(key).or_default().push(i);
    }
    strips.into_iter().collect()
}

/// The one block-name table shared by all buffers of an extraction, built from the tables of
/// the strips (each strip numbers its names on its own, 0 = no block).
struct NameTable {
    names: Vec<String>,
    ids: HashMap<String, u16>,
}

impl NameTable {
    fn new() -> Self {
        NameTable {
            names: vec![String::new()],
            ids: HashMap::new(),
        }
    }

    /// Ids in this table of a strip's names (`local[0]` is the empty name, id 0).
    fn remap(&mut self, local: &[String]) -> Result<Vec<u16>> {
        let mut remap = vec![0u16; local.len()];
        for (li, name) in local.iter().enumerate().skip(1) {
            let id = match self.ids.get(name) {
                Some(&id) => id,
                None => {
                    self.names.push(name.clone());
                    let id = (self.names.len() - 1) as u16;
                    self.ids.insert(name.clone(), id);
                    id
                }
            };
            remap[li] = id;
        }
        if self.names.len() > u16::MAX as usize {
            return Err(Error::Unsupported(
                "more than 65535 block names in a slice".into(),
            ));
        }
        Ok(remap)
    }
}

/// The y range a column scan reads and the direction it looks in.
#[derive(Clone, Copy)]
struct Span {
    ylo: i32,
    yhi: i32,
    /// Looking down: position 0 is `yhi`; looking up it is `ylo`.
    down: bool,
}

/// Per-column scratch of [`extract_heights`]: the solid and liquid stretches of one block
/// column, as intervals of positions along the viewing direction.
struct Profile {
    /// Inclusive position intervals, ascending; adjacent stretches of one kind are merged.
    solid: Vec<(usize, usize)>,
    liquid: Vec<(usize, usize)>,
    /// Class code of every palette entry of the section being read.
    codes: Vec<u8>,
    /// Indices of the heights, ordered by their start position.
    order: Vec<usize>,
}

impl Profile {
    fn new(heights: &[i32], ylo: i32, yhi: i32, down: bool) -> Self {
        let start = |h: i32| (if down { yhi - h } else { h - ylo }) as usize;
        let mut order: Vec<usize> = (0..heights.len()).collect();
        order.sort_by_key(|&k| start(heights[k]));
        Profile {
            solid: Vec::new(),
            liquid: Vec::new(),
            codes: Vec::new(),
            order,
        }
    }

    fn push(&mut self, code: u8, a: usize, b: usize) {
        let list = if code == 1 {
            &mut self.solid
        } else {
            &mut self.liquid
        };
        if let Some(last) = list.last_mut() {
            if last.1 + 1 == a {
                last.1 = b;
                return;
            }
        }
        list.push((a, b));
    }

    /// Read the block column (lx, lz) of a chunk for y in `ylo..=yhi`. Position 0 is `yhi`
    /// when looking down and `ylo` when looking up. Only classes are stored: block id and
    /// biome are looked up later, for the few blocks a cell shows. Sections without any
    /// solid or liquid block are skipped, sections of solid blocks only cost one interval.
    fn fill(&mut self, ch: &LoadedChunk, lx: usize, lz: usize, ylo: i32, yhi: i32, down: bool) {
        self.solid.clear();
        self.liquid.clear();
        let pos = |y: i32| (if down { yhi - y } else { y - ylo }) as usize;
        let (s_lo, s_hi) = (ylo.div_euclid(16), yhi.div_euclid(16));
        for t in 0..=(s_hi - s_lo) {
            // sections in viewing order
            let sy = if down { s_hi - t } else { s_lo + t };
            let k = sy - ch.min_sy;
            if k < 0 || k as usize >= ch.by_section.len() {
                continue;
            }
            let Some(vi) = ch.by_section[k as usize] else {
                continue;
            };
            let v = &ch.views[vi];
            self.codes.clear();
            let (mut any, mut all_solid) = (false, true);
            for c in &v.class {
                let code = match c {
                    Class::Skip => 0,
                    Class::Solid => 1,
                    Class::Liquid => 2,
                };
                any |= code != 0;
                all_solid &= code == 1;
                self.codes.push(code);
            }
            if !any {
                continue;
            }
            let (y0, y1) = ((sy * 16).max(ylo), (sy * 16 + 15).min(yhi));
            if y0 > y1 {
                continue;
            }
            if all_solid {
                let (a, b) = (pos(y0), pos(y1));
                self.push(1, a.min(b), a.max(b));
                continue;
            }
            let idx = v.blocks.indices();
            let last = self.codes.len() - 1;
            // consecutive blocks of the same class become one interval
            let mut run: Option<(u8, usize)> = None;
            let mut prev = 0usize;
            for i in 0..=(y1 - y0) {
                let y = if down { y1 - i } else { y0 + i };
                let ly = (y - sy * 16) as usize;
                let pi = idx
                    .map_or(0, |ix| ix[(ly * 16 + lz) * 16 + lx] as usize)
                    .min(last);
                let code = self.codes[pi];
                let p = pos(y);
                match run {
                    Some((c, _)) if c == code => {}
                    Some((c, start)) => {
                        if c != 0 {
                            self.push(c, start, prev);
                        }
                        run = Some((code, p));
                    }
                    None => run = Some((code, p)),
                }
                prev = p;
            }
            if let Some((c, start)) = run {
                if c != 0 {
                    self.push(c, start, prev);
                }
            }
        }
    }

    /// The cells of all heights for the column filled last, each handed to `emit(k, cell)`
    /// (k = index into `heights`); the same result as [`march`] gives for every height.
    fn cells(
        &self,
        ch: &LoadedChunk,
        (lx, lz): (usize, usize),
        heights: &[i32],
        far: i32,
        span: Span,
        emit: &mut dyn FnMut(usize, SliceCell),
    ) {
        let Span { ylo, yhi, down } = span;
        // block id and biome are only looked up for the two blocks a cell shows
        let at = |p: usize| -> (u16, u16) {
            let y = if down { yhi - p as i32 } else { ylo + p as i32 };
            ch.at(lx, y, lz)
                .map_or((0, 0), |(_, id, biome)| (id, biome))
        };
        let (mut si, mut li) = (0usize, 0usize);
        for &k in &self.order {
            let p0 = (if down {
                yhi - heights[k]
            } else {
                heights[k] - ylo
            }) as usize;
            // the start positions only grow along `order`: the interval pointers only advance
            while si < self.solid.len() && self.solid[si].1 < p0 {
                si += 1;
            }
            while li < self.liquid.len() && self.liquid[li].1 < p0 {
                li += 1;
            }
            let lim = p0 + far as usize;
            let ps = self.solid.get(si).map(|r| r.0.max(p0)).filter(|&p| p < lim);
            // a liquid only counts when the ray meets it before the solid
            let pl = self
                .liquid
                .get(li)
                .map(|r| r.0.max(p0))
                .filter(|&p| p < lim && ps.is_none_or(|s| p < s));
            let dist = |p: usize| (p - p0).min(u16::MAX as usize) as u16;
            let mut cell = SliceCell::default();
            match (ps, pl) {
                (Some(s), Some(l)) => {
                    let (lid, lbiome) = at(l);
                    cell.block = lid;
                    cell.depth = dist(l);
                    cell.biome = lbiome;
                    cell.floor_block = at(s).0;
                    cell.floor_depth = dist(s);
                }
                (Some(s), None) => {
                    let (sid, sbiome) = at(s);
                    cell.block = sid;
                    cell.depth = dist(s);
                    cell.biome = sbiome;
                    cell.floor_block = sid;
                    cell.floor_depth = cell.depth;
                }
                (None, Some(l)) => {
                    let (lid, lbiome) = at(l);
                    cell.block = lid;
                    cell.depth = dist(l);
                    cell.biome = lbiome;
                    cell.floor_block = 0;
                    cell.floor_depth = far.clamp(0, u16::MAX as i32) as u16;
                }
                (None, None) => {}
            }
            emit(k, cell);
        }
    }
}

/// Horizontal cuts at many heights of one area, all from a single decode of the chunks.
///
/// `base` is a horizontal cut (axis y, `near` 0, no `skip_inside`); its `at` is ignored and
/// each entry of `heights` becomes one buffer, with the same result as [`extract_slices`]
/// would give for that height. Instead of marching every ray, every block column is read once
/// over the whole height range and each height is answered from that: the cost per height is
/// constant, not proportional to the depth.
pub fn extract_heights(
    src: &dyn ChunkSource,
    dimension: &str,
    base: &SliceSpec,
    heights: &[i32],
    cls: &dyn Classifier,
) -> Result<Vec<SliceBuffer>> {
    if heights.is_empty() {
        return Ok(Vec::new());
    }
    if base.axis != Axis::Y || base.near != 0 || base.skip_inside || base.far <= 0 {
        return Err(Error::Unsupported(
            "extract_heights needs a horizontal cut with near 0 and no skip_inside".into(),
        ));
    }
    let (w, h) = (base.width(), base.height());
    if w == 0 || h == 0 {
        return Err(Error::Unsupported("slice has no extent".into()));
    }
    let far = base.far;
    let down = !base.forward;
    let hmin = *heights.iter().min().unwrap_or(&0);
    let hmax = *heights.iter().max().unwrap_or(&0);
    let (ylo, yhi) = if down {
        (hmin - far + 1, hmax)
    } else {
        (hmin, hmax + far - 1)
    };
    let strips = strips_of(base);
    let (clo, chi) = (base.range.0.div_euclid(16), base.range.1.div_euclid(16));

    type Lines = Vec<(usize, Vec<SliceCell>)>;
    type StripOut = (Vec<String>, Vec<Lines>, u32);
    let results: Vec<Result<StripOut>> = strips
        .par_iter()
        .map(|(key, rows)| -> Result<StripOut> {
            let mut interner = Interner::new();
            // the chunks of the strip are decoded on all threads (few strips must not starve them)
            let mut columns: Vec<((i32, i32), ChunkColumn)> = (clo..=chi)
                .into_par_iter()
                .filter_map(|cx| {
                    let t = Instant::now();
                    let chunk = src.read_chunk(dimension, ChunkPos { x: cx, z: *key });
                    NS_DECODE.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    let chunk = chunk.ok()??;
                    chunk.is_full().then_some(((cx, *key), chunk))
                })
                .collect();
            columns.sort_by_key(|(k, _)| k.0);
            let n_chunks = columns.len() as u32;
            let t_index = Instant::now();
            let loaded: HashMap<(i32, i32), LoadedChunk> = columns
                .iter()
                .map(|(k, c)| (*k, view_chunk(c, &mut interner, cls)))
                .collect();
            NS_INDEX.fetch_add(t_index.elapsed().as_nanos() as u64, Ordering::Relaxed);
            let t_scan = Instant::now();
            let mut per_height: Vec<Lines> = (0..heights.len())
                .map(|_| Vec::with_capacity(rows.len()))
                .collect();
            let mut prof = Profile::new(heights, ylo, yhi, down);
            for &row in rows {
                let mut lines: Vec<Vec<SliceCell>> =
                    (0..heights.len()).map(|_| Vec::with_capacity(w)).collect();
                for col in 0..w {
                    let (o, _) = base.origin(col, row);
                    match loaded.get(&(o[0].div_euclid(16), o[2].div_euclid(16))) {
                        Some(ch) => {
                            let local =
                                (o[0].rem_euclid(16) as usize, o[2].rem_euclid(16) as usize);
                            prof.fill(ch, local.0, local.1, ylo, yhi, down);
                            prof.cells(
                                ch,
                                local,
                                heights,
                                far,
                                Span { ylo, yhi, down },
                                &mut |k, cell| lines[k].push(cell),
                            );
                        }
                        None => {
                            for l in lines.iter_mut() {
                                l.push(SliceCell::default());
                            }
                        }
                    }
                }
                for (k, l) in lines.into_iter().enumerate() {
                    per_height[k].push((row, l));
                }
            }
            NS_SCAN.fetch_add(t_scan.elapsed().as_nanos() as u64, Ordering::Relaxed);
            Ok((interner.names, per_height, n_chunks))
        })
        .collect();

    let mut table = NameTable::new();
    let mut all: Vec<Vec<SliceCell>> = heights
        .iter()
        .map(|_| vec![SliceCell::default(); w * h])
        .collect();
    let mut chunks = 0;
    for r in results {
        let (local, per_height, n) = r?;
        chunks += n;
        let remap = table.remap(&local)?;
        // the merge of one height does not touch the others: do them side by side
        all.par_iter_mut()
            .zip(per_height.into_par_iter())
            .for_each(|(dst, lines)| {
                for (row, line) in lines {
                    for (col, mut c) in line.into_iter().enumerate() {
                        c.block = remap[c.block as usize];
                        c.floor_block = remap[c.floor_block as usize];
                        dst[row * w + col] = c;
                    }
                }
            });
    }
    Ok(all
        .into_iter()
        .map(|cells| SliceBuffer {
            width: w,
            height: h,
            names: table.names.clone(),
            cells,
            chunks,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use claudius_core::RegionPos;
    use claudius_world::{BlockState, DimensionInfo, Paletted, RegionScan, Section};

    struct Mock(ChunkColumn);

    impl ChunkSource for Mock {
        fn dimensions(&self) -> &[DimensionInfo] {
            &[]
        }
        fn regions(&self, _: &str) -> Result<Vec<RegionPos>> {
            Ok(Vec::new())
        }
        fn scan_region(&self, _: &str, _: RegionPos) -> Result<RegionScan> {
            Err(Error::Unsupported("mock".into()))
        }
        fn read_chunk(&self, _: &str, c: ChunkPos) -> Result<Option<ChunkColumn>> {
            Ok((c.x == 0 && c.z == 0).then(|| self.0.clone()))
        }
    }

    struct ByName;
    impl Classifier for ByName {
        fn classify(&self, b: &str) -> Class {
            match b {
                "minecraft:air" => Class::Skip,
                "minecraft:water" => Class::Liquid,
                _ => Class::Solid,
            }
        }
    }

    fn bs(n: &str) -> BlockState {
        BlockState {
            name: n.to_string(),
            properties: vec![],
        }
    }

    /// Chunk (0, 0): stone for y 0..=4 everywhere, one stone block at (10, 8, 2), and water at
    /// (5, 6, 1) with stone behind it at (8, 6, 1).
    fn test_chunk() -> ChunkColumn {
        let mut idx = vec![0u16; 4096];
        let cell = |x: usize, y: usize, z: usize| (y * 16 + z) * 16 + x;
        for y in 0..=4 {
            for z in 0..16 {
                for x in 0..16 {
                    idx[cell(x, y, z)] = 1;
                }
            }
        }
        idx[cell(10, 8, 2)] = 1;
        idx[cell(5, 6, 1)] = 2;
        idx[cell(8, 6, 1)] = 1;
        ChunkColumn {
            data_version: 4790,
            status: "minecraft:full".into(),
            x: 0,
            z: 0,
            y_pos: None,
            sections: vec![Section {
                y: 0,
                blocks: Paletted::new(
                    vec![
                        bs("minecraft:air"),
                        bs("minecraft:stone"),
                        bs("minecraft:water"),
                    ],
                    Some(idx),
                ),
                biomes: Paletted::new(vec!["minecraft:plains".to_string()], None),
                block_light: None,
                sky_light: None,
            }],
        }
    }

    #[test]
    fn cutaway_finds_solid_liquid_and_empty_cells() {
        let src = Mock(test_chunk());
        let spec = SliceSpec {
            axis: Axis::X,
            at: 3,
            forward: true,
            range: (0, 15),
            range2: (0, 0),
            y_range: (0, 15),
            near: 0,
            far: 12,
            skip_inside: false,
        };
        let b = extract_slice(&src, "overworld", &spec, &ByName).unwrap();
        let at = |z: usize, y: usize| b.cells[(15 - y) * b.width + z];
        let name = |c: SliceCell| b.names[c.block as usize].as_str();
        // solid ground right at the plane
        assert_eq!((name(at(0, 2)), at(0, 2).depth), ("minecraft:stone", 0));
        // a lone block 7 blocks behind the plane
        assert_eq!((name(at(2, 8)), at(2, 8).depth), ("minecraft:stone", 7));
        // water at depth 2 with the floor (stone) at depth 5
        let w = at(1, 6);
        assert_eq!((name(w), w.depth, w.floor_depth), ("minecraft:water", 2, 5));
        assert_eq!(b.names[w.floor_block as usize], "minecraft:stone");
        // nothing in this row
        assert_eq!(at(0, 12).block, 0);
        assert_eq!(b.chunks, 1);
        // a band that starts behind the lone block does not see it
        let behind = SliceSpec {
            near: 8,
            ..spec.clone()
        };
        let b2 = extract_slice(&src, "overworld", &behind, &ByName).unwrap();
        assert_eq!(b2.cells[(15 - 8) * b2.width + 2].block, 0);
        // looking from the other side the same block is 12 - 1 - 10 + ... away: x runs 15 down to 4
        let back = SliceSpec {
            forward: false,
            at: 15,
            far: 12,
            ..spec.clone()
        };
        let b3 = extract_slice(&src, "overworld", &back, &ByName).unwrap();
        let c = b3.cells[(15 - 8) * b3.width + (15 - 2)];
        assert_eq!(
            (b3.names[c.block as usize].as_str(), c.depth),
            ("minecraft:stone", 5)
        );
    }

    #[test]
    fn skip_inside_leaves_the_solid_first() {
        let src = Mock(test_chunk());
        // plane inside the ground (x = 3, y = 2): with skip_inside the ray first leaves the
        // stone. Row y = 8 has a lone block at x = 10, so the result there is unchanged.
        let spec = SliceSpec {
            axis: Axis::X,
            at: 3,
            forward: true,
            range: (2, 2),
            range2: (0, 0),
            y_range: (2, 2),
            near: 0,
            far: 16,
            skip_inside: true,
        };
        let b = extract_slice(&src, "overworld", &spec, &ByName).unwrap();
        // the stone fills x 0..=15 at y = 2 for every x, so nothing is left to hit
        assert_eq!(b.cells[0].block, 0);
    }

    #[test]
    fn origin_follows_the_viewing_direction() {
        let s = |axis, forward| SliceSpec {
            axis,
            at: 100,
            forward,
            range: (10, 19),
            range2: (0, 3),
            y_range: (0, 15),
            near: 0,
            far: 8,
            skip_inside: false,
        };
        // facing +x: the image's right edge is the largest z, top row is the largest y
        assert_eq!(s(Axis::X, true).origin(0, 0), ([100, 15, 10], [1, 0, 0]));
        assert_eq!(s(Axis::X, true).origin(9, 15), ([100, 0, 19], [1, 0, 0]));
        // facing -x: mirrored
        assert_eq!(s(Axis::X, false).origin(0, 0), ([100, 15, 19], [-1, 0, 0]));
        // facing +z: right is west
        assert_eq!(s(Axis::Z, true).origin(0, 0), ([19, 15, 100], [0, 0, 1]));
        assert_eq!(s(Axis::Z, false).origin(0, 0), ([10, 15, 100], [0, 0, -1]));
        // looking down from y = 100: columns +x, rows +z
        assert_eq!(s(Axis::Y, false).origin(2, 3), ([12, 100, 3], [0, -1, 0]));
        assert_eq!(
            (s(Axis::X, true).width(), s(Axis::X, true).height()),
            (10, 16)
        );
        assert_eq!(
            (s(Axis::Y, true).width(), s(Axis::Y, true).height()),
            (10, 4)
        );
    }

    #[test]
    fn several_specs_match_separate_extractions() {
        let mut idx = vec![0u16; 4096];
        for ly in 0..6 {
            for i in 0..256 {
                idx[ly * 256 + i] = 1;
            }
        }
        let sec = claudius_world::Section {
            y: 0,
            blocks: Paletted::new(
                vec![
                    BlockState {
                        name: "minecraft:air".into(),
                        properties: vec![],
                    },
                    BlockState {
                        name: "minecraft:stone".into(),
                        properties: vec![],
                    },
                ],
                Some(idx),
            ),
            biomes: Paletted::new(vec!["minecraft:plains".to_string()], None),
            block_light: None,
            sky_light: None,
        };
        let chunk = ChunkColumn {
            data_version: 4790,
            status: "minecraft:full".into(),
            x: 0,
            z: 0,
            y_pos: None,
            sections: vec![sec],
        };
        let mock = Mock(chunk);
        let spec = |at: i32| SliceSpec {
            axis: Axis::Y,
            at,
            forward: false,
            range: (0, 3),
            range2: (0, 3),
            y_range: (0, 0),
            near: 0,
            far: 16,
            skip_inside: false,
        };
        let specs = [spec(2), spec(10), spec(40)];
        let together = extract_slices(&mock, "overworld", &specs, &ByName).unwrap();
        assert_eq!(together.len(), 3);
        for (sp, got) in specs.iter().zip(&together) {
            let alone = extract_slice(&mock, "overworld", sp, &ByName).unwrap();
            for (a, b) in alone.cells.iter().zip(&got.cells) {
                assert_eq!((a.depth, a.floor_depth), (b.depth, b.floor_depth));
                assert_eq!(alone.names[a.block as usize], got.names[b.block as usize]);
            }
        }
        // looking down from y = 2 starts inside the stone, from y = 10 it lands on y = 5
        assert_eq!(together[1].cells[0].depth, 5);
        // a mismatching area is refused
        let mut other = spec(2);
        other.range = (0, 5);
        assert!(extract_slices(&mock, "overworld", &[spec(2), other], &ByName).is_err());
    }

    #[test]
    fn height_series_matches_separate_cuts() {
        // a section of nothing but stone below (the "all solid" shortcut of the column scan)
        let mut chunk = test_chunk();
        chunk.sections.push(Section {
            y: -1,
            blocks: Paletted::new(vec![bs("minecraft:stone")], None),
            biomes: Paletted::new(vec!["minecraft:plains".to_string()], None),
            block_light: None,
            sky_light: None,
        });
        let src = Mock(chunk);
        for forward in [false, true] {
            let base = SliceSpec {
                axis: Axis::Y,
                at: 0,
                forward,
                range: (0, 15),
                range2: (0, 15),
                y_range: (0, 0),
                near: 0,
                far: 6,
                skip_inside: false,
            };
            let heights = [-12, -2, 3, 5, 7, 9, 12];
            let series = extract_heights(&src, "overworld", &base, &heights, &ByName).unwrap();
            assert_eq!(series.len(), heights.len());
            for (k, &hh) in heights.iter().enumerate() {
                let one = extract_slice(
                    &src,
                    "overworld",
                    &SliceSpec {
                        at: hh,
                        ..base.clone()
                    },
                    &ByName,
                )
                .unwrap();
                for (i, (a, b)) in series[k].cells.iter().zip(&one.cells).enumerate() {
                    let name = |buf: &SliceBuffer, id: u16| buf.names[id as usize].clone();
                    assert_eq!(
                        name(&series[k], a.block),
                        name(&one, b.block),
                        "block {i} h {hh}"
                    );
                    assert_eq!(
                        name(&series[k], a.floor_block),
                        name(&one, b.floor_block),
                        "floor {i} h {hh}"
                    );
                    assert_eq!(
                        (a.depth, a.floor_depth, a.biome),
                        (b.depth, b.floor_depth, b.biome),
                        "cell {i} height {hh} forward {forward}"
                    );
                }
            }
        }
    }
}
