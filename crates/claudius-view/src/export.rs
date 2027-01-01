//! Export of one area of the map: pictures of it over the days, a video and an offline web view.

use super::export_video::Video;
use super::export_web;
use super::tiles::{decode_png, Key, Renderer, Res, TileOutcome, View};
use claudius_core::RegionPos;
use claudius_store::StoreDay;
use claudius_world::ChunkSource;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The largest area that can be drawn, in regions of 512 x 512 blocks.
const MOST_REGIONS: i64 = 1024;
/// Days looked at to find the part of the map that keeps changing.
const SAMPLES: usize = 24;
/// Side of that part at most, in regions.
const BUSY_SIDE: i32 = 4;
const TILE: i64 = 512;
/// Behind everything the map does not know (`--bg` of the web view).
pub(crate) const BACKGROUND: [u8; 3] = [12, 14, 20];
/// Tiles kept between the days of a timelapse (1 MB each).
const KEPT_TILES: usize = 768;
/// Region G-buffers kept while exporting (about 3.4 MB each).
const KEPT_BUFFERS: usize = 48;

/// Long side of the picture in pixels.
pub const SIZES: [u32; 3] = [3840, 7680, 15360];

/// A rectangle of block columns; both corners belong to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Area {
    pub x0: i32,
    pub z0: i32,
    pub x1: i32,
    pub z1: i32,
}

impl Area {
    pub fn new(ax: i32, az: i32, bx: i32, bz: i32) -> Self {
        Self {
            x0: ax.min(bx),
            z0: az.min(bz),
            x1: ax.max(bx),
            z1: az.max(bz),
        }
    }

    pub fn width(&self) -> i64 {
        i64::from(self.x1) - i64::from(self.x0) + 1
    }

    pub fn height(&self) -> i64 {
        i64::from(self.z1) - i64::from(self.z0) + 1
    }

    pub(crate) fn regions(&self) -> Vec<RegionPos> {
        let mut out = Vec::new();
        for z in self.z0.div_euclid(512)..=self.z1.div_euclid(512) {
            for x in self.x0.div_euclid(512)..=self.x1.div_euclid(512) {
                out.push(RegionPos { x, z });
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Framing {
    /// The picture has the shape of the area.
    #[default]
    Shape,
    /// 16:9, with more of the map around the area.
    Wide,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    /// Block textures, up to 16 pixels per block.
    #[default]
    Textured,
    /// One colour per block.
    MapColours,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageFormat {
    /// Quality 95.
    #[default]
    Jpeg,
    Png,
}

impl ImageFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
        }
    }
}

/// Which days go into the export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Days {
    pub from: u32,
    pub to: u32,
    /// Every nth day of the range; the last one is always taken.
    pub step: u32,
    /// Leave out days on which the picture is the same as the day before.
    pub skip_unchanged: bool,
    /// Also take old snapshots that were filed at a later day number ([`out_of_order`]).
    pub out_of_order: bool,
}

impl Default for Days {
    fn default() -> Self {
        Self {
            from: 0,
            to: u32::MAX,
            step: 1,
            skip_unchanged: true,
            out_of_order: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct VideoOptions {
    pub ffmpeg: PathBuf,
    pub fps: u32,
}

#[derive(Clone, Debug)]
pub struct ExportJob {
    pub area: Area,
    /// Long side of video and images.
    pub size: u32,
    pub framing: Framing,
    pub style: Style,
    pub dim: String,
    pub lo: i32,
    pub hi: i32,
    pub days: Days,
    /// Folder everything is written into.
    pub out: PathBuf,
    pub video: Option<VideoOptions>,
    pub images: Option<ImageFormat>,
    pub web: bool,
}

impl ExportJob {
    pub(crate) fn view(&self, day: u32) -> View {
        View {
            day,
            base: None,
            dim: self.dim.clone(),
            lo: self.lo,
            hi: self.hi,
            ghost: false,
        }
    }

    /// Part of file and folder names that tells exports apart.
    fn stem(&self, layout: &Layout) -> String {
        let a = self.area;
        let style = match self.style {
            Style::Textured => "textured",
            Style::MapColours => "colours",
        };
        format!(
            "{}x{}_{style}_{}_{}_{}_{}_y{}_{}_{}",
            layout.width,
            layout.height,
            a.x0,
            a.z0,
            a.x1,
            a.z1,
            self.lo,
            self.hi,
            self.dim.replace([':', '/'], "-"),
        )
    }
}

#[derive(Clone, Debug)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub what: String,
}

#[derive(Clone, Debug, Default)]
pub struct Summary {
    /// Pictures that went into the video or the image folder.
    pub frames: usize,
    /// Days of the web view on which something changed.
    pub web_days: usize,
    pub width: u32,
    pub height: u32,
    /// The video, the image folder and the web page, as far as asked for.
    pub outputs: Vec<PathBuf>,
    pub cancelled: bool,
}

/// How an area becomes a picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    /// Tile level the picture is made from: 0, 2, 3 or 4.
    pub level: i32,
    /// Left and top edge and size of the picture in blocks.
    pub x: f64,
    pub z: f64,
    pub w: f64,
    pub h: f64,
}

fn even(v: f64) -> u32 {
    ((v / 2.0).round() as u32).max(1) * 2
}

/// Finest level the style has.
pub(crate) fn finest(style: Style) -> i32 {
    match style {
        Style::Textured => 4,
        Style::MapColours => 0,
    }
}

pub fn layout(area: Area, size: u32, framing: Framing, style: Style) -> Layout {
    let (aw, ah) = (area.width() as f64, area.height() as f64);
    let (width, height, w, h) = match framing {
        Framing::Shape if aw >= ah => (size, even(f64::from(size) * ah / aw), aw, ah),
        Framing::Shape => (even(f64::from(size) * aw / ah), size, aw, ah),
        Framing::Wide => {
            let (w, h) = if aw * 9.0 >= ah * 16.0 {
                (aw, aw * 9.0 / 16.0)
            } else {
                (ah * 16.0 / 9.0, ah)
            };
            (size, size / 16 * 9, w, h)
        }
    };
    let per_block = f64::from(width) / w;
    let level = match style {
        Style::MapColours => 0,
        Style::Textured if per_block > 8.0 => 4,
        Style::Textured if per_block > 4.0 => 3,
        Style::Textured if per_block > 1.0 => 2,
        Style::Textured => 0,
    };
    Layout {
        width,
        height,
        level,
        x: f64::from(area.x0) + (aw - w) / 2.0,
        z: f64::from(area.z0) + (ah - h) / 2.0,
        w,
        h,
    }
}

/// Whether a day holds an older snapshot: its name says `Day_<n>` with an earlier `n`, which
/// happens when an old world is archived again later. Playing it in place would jump back in time.
pub fn out_of_order(day: &StoreDay) -> bool {
    let name = day.snapshot.to_ascii_lowercase();
    let Some(rest) = name.strip_prefix("day_") else {
        return false;
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().is_ok_and(|n| n < day.day)
}

/// The part of the map that keeps changing: where to point an export when nothing is selected.
/// Trails explored once change once, so of up to [`SAMPLES`] days only regions that changed
/// often count, and the busiest connected group.
pub fn changed_area(r: &Renderer, view: &View) -> Res<Option<Area>> {
    let mut days = r.days()?;
    days.retain(|d| !out_of_order(d));
    let Some(last) = days.last() else {
        return Ok(None);
    };
    let regions = r.source(last.day)?.regions(&view.dim)?;
    let picks = days.len().min(SAMPLES);
    let mut before: Vec<Option<Key>> = vec![None; regions.len()];
    let mut changes: HashMap<(i32, i32), u32> = HashMap::new();
    for i in 0..picks {
        let day = days[i * (days.len() - 1) / (picks - 1).max(1)].day;
        let view = View {
            day,
            base: None,
            ..view.clone()
        };
        let now = regions
            .iter()
            .map(|&at| r.region_key(&view, day, at))
            .collect::<Res<Vec<_>>>()?;
        for ((at, old), new) in regions.iter().zip(&before).zip(&now) {
            if old != new {
                *changes.entry((at.x, at.z)).or_default() += 1;
            }
        }
        before = now;
    }
    Ok(busiest(&changes))
}

/// Blocks of the window of [`BUSY_SIDE`] x [`BUSY_SIDE`] regions with the most changes, drawn
/// tight around its busy regions. Regions changed less than a third as often as the busiest one
/// do not count.
fn busiest(changes: &HashMap<(i32, i32), u32>) -> Option<Area> {
    let least = (changes.values().copied().max()? / 3).max(1);
    let busy = || changes.iter().filter(|(_, n)| **n >= least);
    // Lowest corner of a window -> changes inside it.
    let mut windows: BTreeMap<(i32, i32), u64> = BTreeMap::new();
    for (&(x, z), &n) in busy() {
        for dx in 0..BUSY_SIDE {
            for dz in 0..BUSY_SIDE {
                *windows.entry((x - dx, z - dz)).or_default() += u64::from(n);
            }
        }
    }
    let (&(wx, wz), _) = windows.iter().max_by_key(|(_, n)| **n)?;
    let inside: Vec<(i32, i32)> = busy()
        .map(|(at, _)| *at)
        .filter(|(x, z)| (wx..wx + BUSY_SIDE).contains(x) && (wz..wz + BUSY_SIDE).contains(z))
        .collect();
    let (x0, x1) = (
        inside.iter().map(|r| r.0).min()?,
        inside.iter().map(|r| r.0).max()?,
    );
    let (z0, z1) = (
        inside.iter().map(|r| r.1).min()?,
        inside.iter().map(|r| r.1).max()?,
    );
    Some(Area::new(
        x0 * 512,
        z0 * 512,
        x1 * 512 + 511,
        z1 * 512 + 511,
    ))
}

/// Whether an area is small enough to draw: at most [`MOST_REGIONS`] regions.
fn fits(area: Area) -> bool {
    let along = |a: i32, b: i32| (i64::from(b.div_euclid(512)) - i64::from(a.div_euclid(512))) + 1;
    along(area.x0, area.x1) * along(area.z0, area.z1) <= MOST_REGIONS
}

fn check_size(area: Area) -> Res<()> {
    if fits(area) {
        return Ok(());
    }
    Err(format!(
        "the area is too large ({} x {} blocks, at most about 16000 x 16000); select less",
        area.width(),
        area.height()
    )
    .into())
}

/// The days of a job, ascending. With `skip_unchanged`, days on which none of the area's regions
/// changed are left out, and days before the area existed.
pub fn pick_days(r: &Renderer, job: &ExportJob) -> Res<Vec<StoreDay>> {
    let d = job.days;
    let all: Vec<StoreDay> = r
        .days()?
        .into_iter()
        .filter(|s| s.day >= d.from && s.day <= d.to && (d.out_of_order || !out_of_order(s)))
        .collect();
    let step = d.step.max(1) as usize;
    let count = all.len();
    let stepped = all
        .into_iter()
        .enumerate()
        .filter(|(i, _)| i % step == 0 || i + 1 == count)
        .map(|(_, s)| s);
    if !d.skip_unchanged {
        return Ok(stepped.collect());
    }
    let regions = job.area.regions();
    let mut before: Vec<Option<Key>> = vec![None; regions.len()];
    let mut out = Vec::new();
    for s in stepped {
        let view = job.view(s.day);
        let now = regions
            .iter()
            .map(|&at| r.region_key(&view, s.day, at))
            .collect::<Res<Vec<_>>>()?;
        if now != before {
            before = now;
            out.push(s);
        }
    }
    Ok(out)
}

/// Content key -> (picture that used it last, pixels).
type Kept = HashMap<Key, (usize, Option<Arc<Vec<u8>>>)>;

/// Tiles of the last pictures, so that what did not change is not drawn again.
struct Tiles<'a> {
    r: &'a Renderer,
    kept: Mutex<Kept>,
    picture: usize,
}

impl Tiles<'_> {
    /// RGBA of a tile of level 0 or above. Nothing is added to the store's tile cache.
    fn get(
        &self,
        view: &View,
        level: i32,
        x: i32,
        y: i32,
        cancel: &AtomicBool,
    ) -> Res<Option<Arc<Vec<u8>>>> {
        let TileOutcome::Ready(Some(key)) =
            self.r.tile_key_cancellable(view, level, x, y, cancel)?
        else {
            return Ok(None);
        };
        let lock = || {
            self.kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if let Some(e) = lock().get_mut(&key) {
            e.0 = self.picture;
            return Ok(e.1.clone());
        }
        let cached = std::fs::read(self.r.path(&key)).ok();
        let pixels = match cached {
            Some(data) if data.is_empty() => None,
            Some(data) => Some(decode_png(&data)?),
            None => match self
                .r
                .render_uncached_rgba_cancellable(view, level, x, y, cancel)?
            {
                TileOutcome::Ready(p) => p,
                TileOutcome::Cancelled => return Ok(None),
            },
        }
        .map(Arc::new);
        let mut kept = lock();
        if kept.len() >= KEPT_TILES {
            // Only what this picture does not need makes room, else nothing would ever be reused.
            let picture = self.picture;
            if let Some(old) = kept.iter().find(|e| e.1 .0 < picture).map(|e| *e.0) {
                kept.remove(&old);
            }
        }
        if kept.len() < KEPT_TILES {
            kept.insert(key, (self.picture, pixels.clone()));
        }
        Ok(pixels)
    }
}

/// One row of tiles, cut to the columns of the picture, as RGB.
struct Band {
    row: i64,
    rgb: Vec<u8>,
}

fn band(
    tiles: &Tiles,
    view: &View,
    level: i32,
    row: i64,
    left: i64,
    width: usize,
    cancel: &AtomicBool,
) -> Res<Band> {
    let first = left.div_euclid(TILE);
    let last = (left + width as i64 - 1).div_euclid(TILE);
    let parts = (first..=last)
        .into_par_iter()
        .map(|x| Ok((x, tiles.get(view, level, x as i32, row as i32, cancel)?)))
        .collect::<Res<Vec<_>>>()?;
    let mut rgb = BACKGROUND.repeat(width * TILE as usize);
    for (x, pixels) in parts {
        let Some(pixels) = pixels else { continue };
        let from = (x * TILE).max(left);
        let to = ((x + 1) * TILE).min(left + width as i64);
        for y in 0..TILE as usize {
            let src = &pixels[(y * TILE as usize + (from - x * TILE) as usize) * 4..]
                [..(to - from) as usize * 4];
            let dst =
                &mut rgb[(y * width + (from - left) as usize) * 3..][..(to - from) as usize * 3];
            for (d, s) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                let a = u32::from(s[3]);
                for c in 0..3 {
                    d[c] = ((u32::from(s[c]) * a + u32::from(d[c]) * (255 - a)) / 255) as u8;
                }
            }
        }
    }
    Ok(Band { row, rgb })
}

/// The picture of one day as RGB, `None` if cancelled. Pixels average the source pixels they cover;
/// above the finest level blocks are enlarged with hard edges.
fn picture(tiles: &Tiles, view: &View, l: &Layout, cancel: &AtomicBool) -> Res<Option<Vec<u8>>> {
    let s = f64::from(1u32 << l.level);
    let (left, top) = ((l.x * s).floor() as i64, (l.z * s).floor() as i64);
    let src_w = ((l.w * s).round() as usize).max(1);
    let src_h = ((l.h * s).round() as usize).max(1);
    let (w, h) = (l.width as usize, l.height as usize);
    // Source pixels covered by output pixel `i` of `out` over `src` pixels.
    let span = |i: usize, src: usize, out: usize| {
        let a = (i as u64 * src as u64 / out as u64) as usize;
        let b = ((i as u64 + 1) * src as u64 / out as u64) as usize;
        (a, b.max(a + 1))
    };
    let columns: Vec<(usize, usize)> = (0..w).map(|i| span(i, src_w, w)).collect();
    let mut out = vec![0u8; w * h * 3];
    let mut bands: VecDeque<Band> = VecDeque::new();
    let mut sum = vec![[0u32; 3]; w];
    for (j, line) in out.chunks_exact_mut(w * 3).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let (a, b) = span(j, src_h, h);
        sum.fill([0; 3]);
        for y in a..b {
            let at = top + y as i64;
            let row = at.div_euclid(TILE);
            while bands
                .front()
                .is_some_and(|f| f.row < (top + a as i64).div_euclid(TILE))
            {
                bands.pop_front();
            }
            if !bands.iter().any(|f| f.row == row) {
                bands.push_back(band(tiles, view, l.level, row, left, src_w, cancel)?);
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
            }
            let Some(found) = bands.iter().find(|f| f.row == row) else {
                return Err("missing band".into());
            };
            let src = &found.rgb[at.rem_euclid(TILE) as usize * src_w * 3..][..src_w * 3];
            for (total, &(x0, x1)) in sum.iter_mut().zip(&columns) {
                for px in src[x0 * 3..x1 * 3].as_chunks::<3>().0 {
                    for c in 0..3 {
                        total[c] += u32::from(px[c]);
                    }
                }
            }
        }
        for ((px, total), &(x0, x1)) in line
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(&sum)
            .zip(&columns)
        {
            let n = ((x1 - x0) * (b - a)) as u32;
            for c in 0..3 {
                px[c] = ((total[c] + n / 2) / n) as u8;
            }
        }
    }
    Ok(Some(out))
}

fn write_image(path: &Path, rgb: &[u8], l: &Layout, format: ImageFormat) -> Res<()> {
    let part = path.with_extension("part");
    {
        let file = std::io::BufWriter::new(std::fs::File::create(&part)?);
        match format {
            ImageFormat::Jpeg => {
                jpeg_encoder::Encoder::new(file, 95).encode(
                    rgb,
                    l.width as u16,
                    l.height as u16,
                    jpeg_encoder::ColorType::Rgb,
                )?;
            }
            ImageFormat::Png => {
                let mut enc = png::Encoder::new(file, l.width, l.height);
                enc.set_color(png::ColorType::Rgb);
                enc.set_depth(png::BitDepth::Eight);
                enc.set_compression(png::Compression::Fast);
                let mut w = enc.write_header()?;
                w.write_image_data(rgb)?;
                w.finish()?;
            }
        }
    }
    std::fs::rename(&part, path)?;
    Ok(())
}

/// The picture of one day of a job, for size estimates and previews: RGB and its layout.
pub fn still(
    r: &Renderer,
    job: &ExportJob,
    day: u32,
    cancel: &AtomicBool,
) -> Res<Option<(Vec<u8>, Layout)>> {
    let l = layout(job.area, job.size, job.framing, job.style);
    let tiles = Tiles {
        r,
        kept: Mutex::default(),
        picture: 0,
    };
    Ok(picture(&tiles, &job.view(day), &l, cancel)?.map(|p| (p, l)))
}

/// Bytes an image of this picture takes.
pub fn image_bytes(rgb: &[u8], l: &Layout, format: ImageFormat, scratch: &Path) -> Res<u64> {
    write_image(scratch, rgb, l, format)?;
    let size = std::fs::metadata(scratch)?.len();
    std::fs::remove_file(scratch)?;
    Ok(size)
}

fn hash(rgb: &[u8]) -> String {
    blake3::hash(rgb).to_hex()[..32].to_string()
}

/// Render everything a job asks for.
pub fn export(
    r: &Renderer,
    job: &ExportJob,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> Res<Summary> {
    check_size(job.area)?;
    if job.video.is_none() && job.images.is_none() && !job.web {
        return Err("nothing to export: choose video, images or web view".into());
    }
    if job.size < 16 || job.size > SIZES[2] {
        return Err(format!("picture size must be 16 to {} pixels", SIZES[2]).into());
    }
    r.limit_buffers(KEPT_BUFFERS);
    let l = layout(job.area, job.size, job.framing, job.style);
    let days = pick_days(r, job)?;
    if days.is_empty() {
        return Err("the area is not on the map on any of these days".into());
    }
    std::fs::create_dir_all(&job.out)?;

    let pictures = job.video.is_some() || job.images.is_some();
    let total = days.len() * (usize::from(pictures) + usize::from(job.web));
    let mut done = 0;
    let mut summary = Summary {
        width: l.width,
        height: l.height,
        ..Summary::default()
    };
    let stem = job.stem(&l);

    if pictures {
        let folder = job.images.map(|f| {
            let folder = job.out.join(format!("frames_{stem}_{}", f.extension()));
            (folder, f)
        });
        // Every day looked at so far with the hash of its picture, to go on where an export stopped.
        let mut known: HashMap<u32, String> = HashMap::new();
        let mut log = None;
        if let Some((dir, _)) = &folder {
            std::fs::create_dir_all(dir)?;
            let list = dir.join("done.txt");
            for line in std::fs::read_to_string(&list).unwrap_or_default().lines() {
                if let Some((day, h)) = line.split_once(' ') {
                    if let Ok(day) = day.parse() {
                        known.insert(day, h.to_string());
                    }
                }
            }
            log = Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(list)?,
            );
        }
        let mut video = None;
        let mut tiles = Tiles {
            r,
            kept: Mutex::default(),
            picture: 0,
        };
        let mut before = String::new();
        for (n, s) in days.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let file = folder
                .as_ref()
                .map(|(dir, f)| dir.join(format!("day_{:04}.{}", s.day, f.extension())));
            // Images alone need no drawing for a day that is done.
            if job.video.is_none() {
                if let (Some(h), Some(file)) = (known.get(&s.day), &file) {
                    let repeat = job.days.skip_unchanged && *h == before;
                    if repeat || file.is_file() {
                        summary.frames += usize::from(!repeat);
                        before.clone_from(h);
                        done += 1;
                        continue;
                    }
                }
            }
            tiles.picture = n;
            let Some(rgb) = picture(&tiles, &job.view(s.day), &l, cancel)? else {
                break;
            };
            let h = hash(&rgb);
            if !(job.days.skip_unchanged && h == before) {
                if let (Some(file), Some((_, format))) = (&file, &folder) {
                    if known.get(&s.day) != Some(&h) || !file.is_file() {
                        write_image(file, &rgb, &l, *format)?;
                    }
                }
                if let Some(v) = &job.video {
                    if video.is_none() {
                        let range = format!("{}-{}", days[0].day, days[days.len() - 1].day);
                        let name = format!("timelapse_{stem}_{range}");
                        video = Some(Video::start(v, &l, job.size, &job.out, &name)?);
                    }
                    if let Some(video) = &mut video {
                        video.frame(&rgb)?;
                    }
                }
                summary.frames += 1;
            }
            if let Some(log) = &mut log {
                if known.get(&s.day) != Some(&h) {
                    writeln!(log, "{} {h}", s.day)?;
                }
            }
            before = h;
            done += 1;
            progress(Progress {
                done,
                total,
                what: format!("Day {} drawn", s.day),
            });
        }
        if cancel.load(Ordering::Relaxed) {
            // Dropping an unfinished video removes it; images stay and are used next time.
            summary.cancelled = true;
            return Ok(summary);
        }
        if let Some(video) = video {
            summary.outputs.push(video.finish()?);
        }
        if let Some((dir, _)) = folder {
            summary.outputs.push(dir);
        }
    }

    if job.web {
        let dir = job.out.join(format!(
            "web_{}_{}_{}_{}",
            job.area.x0, job.area.z0, job.area.x1, job.area.z1
        ));
        let web = export_web::write(r, job, &days, &dir, cancel, |what| {
            done += 1;
            progress(Progress { done, total, what });
        })?;
        match web {
            Some((page, changed)) => {
                summary.web_days = changed;
                summary.outputs.push(page);
            }
            None => summary.cancelled = true,
        }
    }
    Ok(summary)
}

/// What an export is going to take, measured on the newest picture of the job.
#[derive(Clone, Debug, Default)]
pub struct Estimate {
    pub days: usize,
    pub width: u32,
    pub height: u32,
    /// All images together.
    pub image_bytes: Option<u64>,
    /// A ProRes video; MP4 files are far smaller than the images and not estimated.
    pub video_bytes: Option<u64>,
    /// The web folder at most.
    pub web_bytes: Option<u64>,
    /// Free space where the export goes.
    pub free: Option<u64>,
}

impl Estimate {
    pub fn total(&self) -> u64 {
        [self.image_bytes, self.video_bytes, self.web_bytes]
            .into_iter()
            .flatten()
            .sum()
    }
}

/// Draws one picture to measure the size of the export. `None` if cancelled.
pub fn estimate(r: &Renderer, job: &ExportJob, cancel: &AtomicBool) -> Res<Option<Estimate>> {
    check_size(job.area)?;
    r.limit_buffers(KEPT_BUFFERS);
    let l = layout(job.area, job.size, job.framing, job.style);
    let days = pick_days(r, job)?;
    let Some(last) = days.last() else {
        return Err("the area is not on the map on any of these days".into());
    };
    let mut out = Estimate {
        days: days.len(),
        width: l.width,
        height: l.height,
        free: job
            .out
            .ancestors()
            .find(|p| p.is_dir())
            .and_then(|p| fs2::available_space(p).ok()),
        ..Estimate::default()
    };
    if job.images.is_none() && !job.web && job.size <= 7680 {
        return Ok(Some(out));
    }
    let Some((rgb, l)) = still(r, job, last.day, cancel)? else {
        return Ok(None);
    };
    let count = days.len() as u64;
    if let Some(format) = job.images {
        let scratch = std::env::temp_dir().join(format!(
            "claudius-estimate-{}.{}",
            std::process::id(),
            format.extension()
        ));
        out.image_bytes = Some(image_bytes(&rgb, &l, format, &scratch)? * count);
    }
    if job.video.is_some() && job.size > 7680 {
        // ProRes 422 HQ takes about 3.7 bits a pixel.
        out.video_bytes = Some(u64::from(l.width) * u64::from(l.height) * 37 / 80 * count);
    }
    if job.web {
        out.web_bytes = export_web::estimate(r, job, &days, cancel)?;
    }
    Ok(Some(out))
}
