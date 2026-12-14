//! Tiles: cutting, PNG writing, hashing and shrinking (split out of lib.rs).
use super::*;

/// A rendered tile ready to encode.
pub struct Tile {
    pub width: u32,
    pub height: u32,
    /// Tile index inside the region (0.. region_edge/tile_edge).
    pub tx: u32,
    pub tz: u32,
    /// RGBA8, or RGB8 when `opaque`.
    pub data: Vec<u8>,
    pub opaque: bool,
}

/// Cut tile (`tx`, `tz`) out of a shaded region, upscaling by `scale` (nearest).
/// Returns `None` if the tile holds no data at all.
pub fn cut_tile(s: &Shaded, tx: u32, tz: u32, edge_chunks: u32, scale: u32) -> Option<Tile> {
    let blocks = (edge_chunks * 16) as usize;
    let (x0, z0) = (tx as usize * blocks, tz as usize * blocks);
    let sc = scale as usize;
    let side = blocks * sc;
    let mut any = false;
    let mut all = true;
    for z in 0..blocks {
        for x in 0..blocks {
            if s.rgba[(z0 + z) * REGION_BLOCKS + x0 + x][3] == 0 {
                all = false;
            } else {
                any = true;
            }
        }
    }
    if !any {
        return None;
    }
    let ch = if all { 3 } else { 4 };
    let mut data = vec![0u8; side * side * ch];
    for pz in 0..side {
        let src_row = (z0 + pz / sc) * REGION_BLOCKS + x0;
        let dst_row = pz * side * ch;
        for px in 0..side {
            let p = s.rgba[src_row + px / sc];
            let d = dst_row + px * ch;
            data[d..d + 3].copy_from_slice(&p[..3]);
            if ch == 4 {
                data[d + 3] = p[3];
            }
        }
    }
    Some(Tile {
        width: side as u32,
        height: side as u32,
        tx,
        tz,
        data,
        opaque: all,
    })
}

/// PNG effort: `Fast` is quickest and biggest; the others add filtering and more deflate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PngLevel {
    Fast,
    /// Fast deflate with the cheap `Sub` filter: most of the size gain at little cost.
    Balanced,
    Default,
    Best,
}

/// Set compression and filter of a PNG encoder for the given effort level.
pub fn apply_png_level<W: std::io::Write>(enc: &mut png::Encoder<W>, level: PngLevel) {
    match level {
        PngLevel::Fast => enc.set_compression(png::Compression::Fast),
        PngLevel::Balanced => {
            enc.set_compression(png::Compression::Fast);
            enc.set_filter(png::FilterType::Sub);
        }
        PngLevel::Default => {
            enc.set_compression(png::Compression::Default);
            enc.set_filter(png::FilterType::Paeth);
        }
        PngLevel::Best => {
            enc.set_compression(png::Compression::Best);
            enc.set_filter(png::FilterType::Paeth);
        }
    }
}

pub fn write_png(
    path: &Path,
    tile: &Tile,
    level: PngLevel,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, tile.width, tile.height);
    enc.set_color(if tile.opaque {
        png::ColorType::Rgb
    } else {
        png::ColorType::Rgba
    });
    enc.set_depth(png::BitDepth::Eight);
    apply_png_level(&mut enc, level);
    let mut w = enc.write_header()?;
    w.write_image_data(&tile.data)?;
    w.finish()?;
    Ok(())
}

/// 128 bits of FNV-style hash over the pixel data, to spot identical tiles.
pub fn tile_hash(t: &Tile) -> (u64, u64) {
    let mut a: u64 = 0xCBF2_9CE4_8422_2325;
    let mut b: u64 = 0x9E37_79B9_7F4A_7C15;
    for chunk in t.data.chunks(8) {
        let mut w = [0u8; 8];
        w[..chunk.len()].copy_from_slice(chunk);
        let v = u64::from_le_bytes(w);
        a = (a ^ v).wrapping_mul(0x0000_0100_0000_01B3);
        b = (b.rotate_left(5) ^ v).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    }
    (a, b)
}

/// `v / d` rounded to nearest and clamped to a byte; 0 when `d` is 0 (a fully transparent area).
pub fn div_round(v: u32, d: u32) -> u8 {
    (v + d / 2).checked_div(d).unwrap_or(0).min(255) as u8
}

/// Shrink a tile by an integer factor (box filter; colour weighted by alpha).
pub fn downscale_tile(t: &Tile, f: usize) -> Tile {
    let ch = if t.opaque { 3 } else { 4 };
    let (w, h) = (t.width as usize, t.height as usize);
    let (nw, nh) = ((w / f).max(1), (h / f).max(1));
    let f = f.max(1);
    let mut data = vec![0u8; nw * nh * ch];
    let n = (f * f) as u32;
    for y in 0..nh {
        for x in 0..nw {
            let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
            for dy in 0..f {
                for dx in 0..f {
                    let i = ((y * f + dy).min(h - 1) * w + (x * f + dx).min(w - 1)) * ch;
                    let al = if ch == 4 { t.data[i + 3] as u32 } else { 255 };
                    r += t.data[i] as u32 * al;
                    g += t.data[i + 1] as u32 * al;
                    b += t.data[i + 2] as u32 * al;
                    a += al;
                }
            }
            let o = (y * nw + x) * ch;
            if a > 0 {
                data[o] = div_round(r, a);
                data[o + 1] = div_round(g, a);
                data[o + 2] = div_round(b, a);
            }
            if ch == 4 {
                data[o + 3] = ((a + n / 2) / n) as u8;
            }
        }
    }
    Tile {
        width: nw as u32,
        height: nh as u32,
        tx: t.tx,
        tz: t.tz,
        data,
        opaque: t.opaque,
    }
}

/// `r.<x>.<z>.png` for a whole-region tile, `r.<x>.<z>.<tx>.<tz>.png` for sub-tiles.
pub fn tile_file_name(region_x: i32, region_z: i32, tile: &Tile, tiles_per_side: u32) -> String {
    if tiles_per_side == 1 {
        format!("r.{region_x}.{region_z}.png")
    } else {
        format!("r.{region_x}.{region_z}.{}.{}.png", tile.tx, tile.tz)
    }
}
