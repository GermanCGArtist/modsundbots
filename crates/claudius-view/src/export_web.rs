//! The offline web view: a folder that a browser opens from disk, with tiles and a day slider.
//! Pages opened that way cannot use modules or fetch, so the scripts are plain and the list of
//! days is a script too.

use super::export::{finest, Area, ExportJob};
use super::tiles::{decode_png, encode_png, Key, Renderer, Res, TileOutcome};
use claudius_store::StoreDay;
use rayon::prelude::*;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const TILE: usize = 512;
/// More finest tiles than this is a selection too large to export at full quality.
const MOST_TILES: i64 = 100_000;
/// Changes of a region looked at to estimate the size.
const CHANGES: usize = 12;

const PAGE: &str = include_str!("../web/export/index.html");
const SCRIPT: &str = include_str!("../web/export/export.js");
const STYLE: &str = include_str!("../web/export/export.css");
const CORE: &str = include_str!("../web/core.js");

type At = (i32, i32);
/// A tile that differs from the day before: where, its content key, the file it uses.
type Changed = (At, Option<Key>, Option<String>);

/// Tile columns and rows of level `level` that the area touches: first and last of each.
fn span(area: Area, level: i32) -> (i32, i32, i32, i32) {
    // Blocks along a tile: 512 at level 0, fewer above, more below.
    let blocks = if level >= 0 {
        TILE as i32 >> level
    } else {
        (TILE as i32) << -level
    };
    (
        area.x0.div_euclid(blocks),
        area.x1.div_euclid(blocks),
        area.z0.div_euclid(blocks),
        area.z1.div_euclid(blocks),
    )
}

/// The coarsest level: the first on which the area spans at most two tiles each way.
fn coarsest(area: Area, finest: i32) -> i32 {
    let mut level = finest;
    loop {
        let (x0, x1, z0, z1) = span(area, level);
        if (x1 - x0 < 2 && z1 - z0 < 2) || level <= -12 {
            return level;
        }
        level -= 1;
    }
}

/// Make the pixels of a finest tile outside the area see-through. False if nothing is left.
fn mask(rgba: &mut [u8], area: Area, level: i32, x: i32, y: i32) -> bool {
    let per_block = 1i64 << level;
    let (ox, oy) = (i64::from(x) * TILE as i64, i64::from(y) * TILE as i64);
    let (x0, x1) = (
        i64::from(area.x0) * per_block,
        (i64::from(area.x1) + 1) * per_block,
    );
    let (z0, z1) = (
        i64::from(area.z0) * per_block,
        (i64::from(area.z1) + 1) * per_block,
    );
    let mut any = false;
    for (i, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (gx, gz) = (ox + (i % TILE) as i64, oy + (i / TILE) as i64);
        if gx < x0 || gx >= x1 || gz < z0 || gz >= z1 {
            px.fill(0);
        }
        any |= px[3] != 0;
    }
    any
}

struct Store {
    dir: PathBuf,
}

impl Store {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(&name[..2]).join(format!("{name}.png"))
    }

    /// Write a tile under the name of its content.
    fn add(&self, rgba: &[u8]) -> Res<String> {
        let png = encode_png(rgba)?;
        let name = blake3::hash(&png).to_hex()[..24].to_string();
        let path = self.path(&name);
        if !path.is_file() {
            std::fs::create_dir_all(path.parent().ok_or("tile path")?)?;
            let part = path.with_extension(format!("{:?}", std::thread::current().id()));
            std::fs::write(&part, png)?;
            if std::fs::rename(&part, &path).is_err() {
                let _ = std::fs::remove_file(&part);
            }
        }
        Ok(name)
    }

    /// A tile of the coarser level from its four children.
    fn parent(&self, children: [Option<&String>; 4]) -> Res<Option<String>> {
        if children.iter().all(Option::is_none) {
            return Ok(None);
        }
        let mut out = vec![0u8; TILE * TILE * 4];
        for (i, child) in children.into_iter().enumerate() {
            let Some(child) = child else { continue };
            let src = decode_png(&std::fs::read(self.path(child))?)?;
            let (ox, oy) = ((i % 2) * TILE / 2, (i / 2) * TILE / 2);
            for py in 0..TILE / 2 {
                for px in 0..TILE / 2 {
                    let mut sum = [0u32; 3];
                    let mut alpha = 0u32;
                    for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                        let p = &src[((py * 2 + dy) * TILE + px * 2 + dx) * 4..][..4];
                        let a = u32::from(p[3]);
                        alpha += a;
                        for c in 0..3 {
                            sum[c] += u32::from(p[c]) * a;
                        }
                    }
                    if alpha == 0 {
                        continue;
                    }
                    let o = ((oy + py) * TILE + ox + px) * 4;
                    for c in 0..3 {
                        out[o + c] = (sum[c] / alpha) as u8;
                    }
                    out[o + 3] = (alpha / 4) as u8;
                }
            }
        }
        self.add(&out).map(Some)
    }
}

/// Write the web folder. Returns its page and how many days changed something, `None` if cancelled.
pub(crate) fn write(
    r: &Renderer,
    job: &ExportJob,
    days: &[StoreDay],
    dir: &Path,
    cancel: &AtomicBool,
    mut day_done: impl FnMut(String),
) -> Res<Option<(PathBuf, usize)>> {
    let area = job.area;
    let top = finest(job.style);
    let bottom = coarsest(area, top);
    let (x0, x1, z0, z1) = span(area, top);
    let count = (i64::from(x1) - i64::from(x0) + 1) * (i64::from(z1) - i64::from(z0) + 1);
    if count > MOST_TILES {
        return Err(format!(
            "the selection is too large for a full-quality web view ({count} tiles, at most \
             {MOST_TILES}); select less or use map colours"
        )
        .into());
    }
    let positions: Vec<At> = (z0..=z1)
        .flat_map(|z| (x0..=x1).map(move |x| (x, z)))
        .collect();
    let store = Store {
        dir: dir.join("tiles"),
    };
    std::fs::create_dir_all(&store.dir)?;

    // What each finest tile was drawn from, and which picture every tile of every level shows.
    let mut drawn: HashMap<At, Key> = HashMap::new();
    let mut shown: HashMap<(i32, At), String> = HashMap::new();
    let mut list: Vec<Value> = Vec::new();

    for s in days {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let view = job.view(s.day);
        let results = positions
            .par_iter()
            .map(|&(x, y)| -> Res<Option<Changed>> {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let key = match r.tile_key_cancellable(&view, top, x, y, cancel)? {
                    TileOutcome::Ready(k) => k,
                    TileOutcome::Cancelled => return Ok(None),
                };
                if key.as_ref() == drawn.get(&(x, y)) {
                    return Ok(None);
                }
                let name = match key {
                    None => None,
                    Some(_) => {
                        match r.render_uncached_rgba_cancellable(&view, top, x, y, cancel)? {
                            TileOutcome::Cancelled => return Ok(None),
                            TileOutcome::Ready(None) => None,
                            TileOutcome::Ready(Some(mut rgba)) => {
                                if mask(&mut rgba, area, top, x, y) {
                                    Some(store.add(&rgba)?)
                                } else {
                                    None
                                }
                            }
                        }
                    }
                };
                Ok(Some(((x, y), key, name)))
            })
            .collect::<Res<Vec<_>>>()?;
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }

        let mut set = Map::new();
        let mut changed: BTreeSet<At> = BTreeSet::new();
        for (at, key, name) in results.into_iter().flatten() {
            match key {
                Some(key) => drawn.insert(at, key),
                None => drawn.remove(&at),
            };
            if shown.get(&(top, at)) == name.as_ref() {
                continue;
            }
            note(&mut set, &mut shown, top, at, name);
            changed.insert(at);
        }
        for level in (bottom..top).rev() {
            let parents: BTreeSet<At> = changed
                .iter()
                .map(|&(x, y)| (x.div_euclid(2), y.div_euclid(2)))
                .collect();
            let made = parents
                .par_iter()
                .map(|&(x, y)| {
                    let child = |dx, dy| shown.get(&(level + 1, (x * 2 + dx, y * 2 + dy)));
                    let name =
                        store.parent([child(0, 0), child(1, 0), child(0, 1), child(1, 1)])?;
                    Ok(((x, y), name))
                })
                .collect::<Res<Vec<_>>>()?;
            changed.clear();
            for (at, name) in made {
                if shown.get(&(level, at)) != name.as_ref() {
                    note(&mut set, &mut shown, level, at, name);
                    changed.insert(at);
                }
            }
        }
        if !set.is_empty() {
            list.push(json!({ "day": s.day, "name": s.snapshot, "set": set }));
        }
        day_done(format!("Web view: day {}", s.day));
    }

    let data = json!({
        "area": [area.x0, area.z0, i64::from(area.x1) + 1, i64::from(area.z1) + 1],
        "dim": job.dim,
        "top": top,
        "bottom": bottom,
        "days": list,
    });
    std::fs::write(dir.join("data.js"), format!("window.MAP = {data};\n"))?;
    // Without `export`, the module is a plain script.
    let core: String = CORE
        .lines()
        .map(|l| l.strip_prefix("export ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.join("core.js"), core)?;
    std::fs::write(dir.join("export.js"), SCRIPT)?;
    std::fs::write(dir.join("export.css"), STYLE)?;
    let page = dir.join("index.html");
    std::fs::write(&page, PAGE)?;
    Ok(Some((page, list.len())))
}

fn note(
    set: &mut Map<String, Value>,
    shown: &mut HashMap<(i32, At), String>,
    level: i32,
    at: At,
    name: Option<String>,
) {
    let key = format!("{level}/{}/{}", at.0, at.1);
    match name {
        Some(name) => {
            set.insert(key, Value::String(name.clone()));
            shown.insert((level, at), name);
        }
        None => {
            set.insert(key, Value::Null);
            shown.remove(&(level, at));
        }
    }
}

/// At most how many bytes the web folder takes: every tile of the area once, and the tiles of each
/// region again for every day the region changed.
pub(crate) fn estimate(
    r: &Renderer,
    job: &ExportJob,
    days: &[StoreDay],
    cancel: &AtomicBool,
) -> Res<Option<u64>> {
    let (area, top) = (job.area, finest(job.style));
    let (x0, x1, z0, z1) = span(area, top);
    let count = (i64::from(x1) - i64::from(x0) + 1) * (i64::from(z1) - i64::from(z0) + 1);
    if count > MOST_TILES {
        return Err(format!(
            "the selection is too large for a full-quality web view ({count} tiles, at most \
             {MOST_TILES}); select less or use map colours"
        )
        .into());
    }
    let Some(last) = days.last() else {
        return Ok(None);
    };

    // The size of a tile, from a few spread over the area.
    let view = job.view(last.day);
    let (mut bytes, mut sampled) = (0u64, 0u64);
    for i in 0..8 {
        let x = x0 + ((i64::from(x1 - x0) * (i * 3 % 8)) / 7) as i32;
        let y = z0 + ((i64::from(z1 - z0) * i) / 7) as i32;
        match r.render_uncached_rgba_cancellable(&view, top, x, y, cancel)? {
            TileOutcome::Cancelled => return Ok(None),
            TileOutcome::Ready(Some(rgba)) => {
                bytes += encode_png(&rgba)?.len() as u64;
                sampled += 1;
            }
            TileOutcome::Ready(None) => {}
        }
    }
    if sampled == 0 {
        return Ok(Some(0));
    }

    // Every time a region of the area changes: the day before, the day, and the finest tiles of
    // the region that are inside the area.
    let per_region = 1i64 << top;
    let mut before: HashMap<At, (Option<Key>, u32)> = HashMap::new();
    let mut changes: Vec<(Option<u32>, u32, At, i64)> = Vec::new();
    for s in days {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let view = job.view(s.day);
        for at in area.regions() {
            let key = r.region_key(&view, s.day, at)?;
            let old = before.insert((at.x, at.z), (key, s.day));
            if key.is_none() || old.is_some_and(|(k, _)| k == key) {
                continue;
            }
            let within = |lo: i64, hi: i64, region: i32| {
                let first = i64::from(region) * per_region;
                (hi.min(first + per_region - 1) - lo.max(first) + 1).max(0)
            };
            let tiles = within(x0.into(), x1.into(), at.x) * within(z0.into(), z1.into(), at.z);
            let old_day = old.filter(|(k, _)| k.is_some()).map(|(_, day)| day);
            changes.push((old_day, s.day, (at.x, at.z), tiles));
        }
    }

    // How many tiles of a changed region really differ, from a few changes spread over the days.
    let again: Vec<&(Option<u32>, u32, At, i64)> =
        changes.iter().filter(|c| c.0.is_some()).collect();
    let (mut differ, mut compared) = (0u64, 0u64);
    for i in 0..again.len().min(CHANGES) {
        let &(old_day, day, at, _) = again[i * again.len() / again.len().min(CHANGES)];
        let Some(old_day) = old_day else { continue };
        for n in 0..per_region.min(16) {
            let x = (i64::from(at.0) * per_region + n) as i32;
            let y = (i64::from(at.1) * per_region + (n * 7 + 3) % per_region) as i32;
            if x < x0 || x > x1 || y < z0 || y > z1 {
                continue;
            }
            let mut drawn = Vec::with_capacity(2);
            for day in [old_day, day] {
                match r.render_uncached_rgba_cancellable(&job.view(day), top, x, y, cancel)? {
                    TileOutcome::Cancelled => return Ok(None),
                    TileOutcome::Ready(rgba) => drawn.push(rgba),
                }
            }
            differ += u64::from(drawn[0] != drawn[1]);
            compared += 1;
        }
    }
    let fraction = if compared == 0 {
        1.0
    } else {
        differ as f64 / compared as f64
    };
    // The first picture of a region needs all its tiles, a later one only those that differ.
    let tiles: f64 = changes
        .iter()
        .map(|c| c.3 as f64 * if c.0.is_some() { fraction } else { 1.0 })
        .sum();

    // The coarser levels add a third.
    Ok(Some(bytes / sampled * tiles as u64 * 4 / 3))
}
