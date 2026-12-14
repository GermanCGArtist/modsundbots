//! Data layers and the texture atlas files (split out of lib.rs).
use super::*;

/// Names of the data layers (one value per block, see DESIGN.md 5.5).
pub const DATA_LAYERS: &[&str] = &[
    "height",
    "floor_height",
    "depth",
    "water_depth",
    "biome",
    "mask",
    "sky_light",
    "block_light",
];

/// Layers drawn per tile at the style scale (textured style only, need a pack with the
/// matching companion textures to show more than flat defaults).
pub const VISUAL_LAYERS: &[&str] = &["normal", "emission", "roughness", "metallic"];

/// Layers of the indexed bundle (DESIGN.md 5.9), 1 px per block, from the shading inputs:
/// which atlas texture a block uses, its texture rotation, and its colour multiplier.
/// Under water these describe the floor; `water` (RGBA) holds the water colour and opacity.
pub const INDEXED_LAYERS: &[&str] = &["block_index", "variant", "tint", "water", "side_index"];

/// `block_index` value of a block that has no texture (the `tint` layer then holds its flat colour).
pub const NO_BLOCK_TEXTURE: u16 = 65535;

/// Random texture rotation (0..=3 quarter turns) of the block at region-local (x, z).
/// Rotation of the block at region-local (lx, lz): hashed from its world position.
pub fn world_rotation(inp: &ShadeInputs, lx: usize, lz: usize) -> u32 {
    texture_rotation(
        inp.origin[0].wrapping_add(lx as i32) as u32,
        inp.origin[1].wrapping_add(lz as i32) as u32,
    )
}

/// Bits 24..=25 of `tex_mul`: how the game picks this block's rotation (see
/// `BlockPalette::rotation_code`).
pub const ROT_CODE_SHIFT: u32 = 24;

/// `Mth.getSeed(x, y, z)` of the game.
pub fn game_seed(x: i32, y: i32, z: i32) -> i64 {
    let a = x.wrapping_mul(3_129_871) as i64;
    let b = (z as i64).wrapping_mul(116_129_781);
    let l = a ^ b ^ (y as i64);
    l.wrapping_mul(l)
        .wrapping_mul(42_317_861)
        .wrapping_add(l.wrapping_mul(11))
        >> 16
}

/// `new java.util.Random(seed).nextInt(bound)` for the first call.
pub fn java_next_int(seed: i64, bound: u32) -> u32 {
    const MASK: i64 = (1 << 48) - 1;
    const MUL: i64 = 0x5_DEEC_E66D;
    let mut s = (seed ^ MUL) & MASK;
    let mut next = |bits: u32| -> i32 {
        s = s.wrapping_mul(MUL).wrapping_add(0xB) & MASK;
        (s >> (48 - bits)) as i32
    };
    if bound.is_power_of_two() {
        return ((bound as i64 * next(31) as i64) >> 31) as u32;
    }
    loop {
        let bits = next(31);
        let val = bits % bound as i32;
        if bits.wrapping_sub(val).wrapping_add(bound as i32 - 1) >= 0 {
            return val as u32;
        }
    }
}

/// The quarter turn (0..=3) the game gives a rotating block at this position. `code` is the
/// palette's rotation code: 1 = four turns in order, 2 = turns 0 and 2 only.
pub fn game_rotation(code: u32, x: i32, y: i32, z: i32) -> u32 {
    let seed = game_seed(x, y, z);
    match code {
        1 => java_next_int(seed, 4),
        2 => java_next_int(seed, 2) * 2,
        _ => 0,
    }
}

/// Rotation of one cell: the game's own choice where the blockstate is a plain rotating one,
/// the older position hash otherwise.
pub fn cell_rotation(inp: &ShadeInputs, lx: usize, lz: usize) -> u32 {
    let i = lz * REGION + lx;
    let code = inp.tex_mul.get(i).map_or(0, |m| (m >> ROT_CODE_SHIFT) & 3);
    if code == 1 || code == 2 {
        let y = inp
            .relief
            .get((lz + HALO) * PADDED + lx + HALO)
            .copied()
            .unwrap_or(0);
        let x = inp.origin[0].wrapping_add(lx as i32);
        let z = inp.origin[1].wrapping_add(lz as i32);
        return game_rotation(code, x, y, z);
    }
    world_rotation(inp, lx, lz)
}

pub fn texture_rotation(x: u32, z: u32) -> u32 {
    let h = x.wrapping_mul(0x9E37_79B1) ^ z.wrapping_mul(0x85EB_CA6B);
    let h = (h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D);
    (h >> 13) & 3
}

/// Texel (u, v) of a block texture after `variant` quarter turns, as in the baked tiles:
/// returns the source texel to read for the displayed texel (u, v) of a `s x s` texture.
pub fn rotated_texel(variant: u32, u: usize, v: usize, s: usize) -> (usize, usize) {
    match variant & 3 {
        0 => (u, v),
        1 => (s - 1 - v, u),
        2 => (s - 1 - u, s - 1 - v),
        _ => (v, s - 1 - u),
    }
}

/// Build one indexed-bundle layer of a region. Returns `None` for an unknown name.
pub fn indexed_layer(name: &str, inp: &ShadeInputs) -> Option<LayerImage> {
    use png::{BitDepth, ColorType};
    let mut idx = Vec::with_capacity(REGION * REGION * 2);
    let mut var = Vec::with_capacity(REGION * REGION);
    let mut tint = Vec::with_capacity(REGION * REGION * 3);
    let mut water = Vec::with_capacity(REGION * REGION * 4);
    let mut side = Vec::with_capacity(REGION * REGION * 2);
    for z in 0..REGION {
        for x in 0..REGION {
            let i = z * REGION + x;
            let Some(b) = block_shade(inp, x, z) else {
                idx.extend_from_slice(&NO_BLOCK_TEXTURE.to_be_bytes());
                var.push(0);
                tint.extend_from_slice(&[0, 0, 0]);
                water.extend_from_slice(&[0, 0, 0, 0]);
                side.extend_from_slice(&NO_BLOCK_TEXTURE.to_be_bytes());
                continue;
            };
            let sv = inp.side_tex[i];
            let slot = sv & !SIDE_TINT;
            let packed = if sv != NO_TEXTURE && slot < 0x7FFF {
                (slot as u16) | if sv & SIDE_TINT != 0 { 0x8000 } else { 0 }
            } else {
                NO_BLOCK_TEXTURE
            };
            side.extend_from_slice(&packed.to_be_bytes());
            if b.kind == KIND_WATER {
                // Water cells describe their floor; the water itself goes to `water`.
                let t = inp.floor_tex[i];
                let textured = t != NO_TEXTURE && t < NO_BLOCK_TEXTURE as u32;
                idx.extend_from_slice(
                    &(if textured { t as u16 } else { NO_BLOCK_TEXTURE }).to_be_bytes(),
                );
                var.push(0);
                let c = if textured {
                    [255.0; 3]
                } else {
                    unpack(inp.cells[i][1])
                };
                tint.extend_from_slice(&[to_byte(c[0]), to_byte(c[1]), to_byte(c[2])]);
                water.extend_from_slice(&[
                    to_byte(b.tint[0]),
                    to_byte(b.tint[1]),
                    to_byte(b.tint[2]),
                    to_byte(b.water_alpha * 255.0),
                ]);
                continue;
            }
            water.extend_from_slice(&[0, 0, 0, 0]);
            let t = inp.tex[i];
            let textured = t != NO_TEXTURE && t < NO_BLOCK_TEXTURE as u32;
            idx.extend_from_slice(
                &(if textured { t as u16 } else { NO_BLOCK_TEXTURE }).to_be_bytes(),
            );
            let rotates = textured && inp.tex_mul[i] & TEX_ROTATE != 0;
            var.push(if rotates {
                cell_rotation(inp, x, z) as u8
            } else {
                0
            });
            let c = if !textured {
                unpack(inp.cells[i][0])
            } else if b.kind >= KIND_GRASS {
                b.tint
            } else {
                unpack(inp.tex_mul[i])
            };
            tint.extend_from_slice(&[to_byte(c[0]), to_byte(c[1]), to_byte(c[2])]);
        }
    }
    let size = REGION as u32;
    let (color, depth, data) = match name {
        "block_index" => (ColorType::Grayscale, BitDepth::Sixteen, idx),
        "variant" => (ColorType::Grayscale, BitDepth::Eight, var),
        "tint" => (ColorType::Rgb, BitDepth::Eight, tint),
        "water" => (ColorType::Rgba, BitDepth::Eight, water),
        "side_index" => (ColorType::Grayscale, BitDepth::Sixteen, side),
        _ => return None,
    };
    Some(LayerImage {
        width: size,
        height: size,
        color,
        depth,
        data,
    })
}

/// Geometry of the texture atlas written by [`write_atlas`].
#[derive(Clone, Copy, Debug)]
pub struct AtlasInfo {
    pub cols: u32,
    pub rows: u32,
    pub tex_px: u32,
    pub count: u32,
    pub width: u32,
    pub height: u32,
}

/// File names of the PBR atlases written by [`write_atlas_pbr`] (same grid as the colour atlas).
#[derive(Clone, Debug, Default)]
pub struct AtlasPbr {
    pub normal: Option<String>,
    pub emission: Option<String>,
    pub material: Option<String>,
}

pub(crate) fn write_grid(
    path: &Path,
    info: &AtlasInfo,
    tiles: &[Option<Vec<[u8; 3]>>],
    default: [u8; 3],
) -> Result<(), Box<dyn std::error::Error>> {
    let (px, w, h) = (info.tex_px, info.width, info.height);
    let mut data = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..w * h {
        data.extend_from_slice(&default);
    }
    for (i, tile) in tiles.iter().enumerate() {
        let Some(tile) = tile else { continue };
        let (cx, cy) = (i as u32 % info.cols, i as u32 / info.cols);
        for v in 0..px {
            for u in 0..px {
                let c = tile[(v * px + u) as usize];
                let o = (((cy * px + v) * w) + cx * px + u) as usize * 3;
                data[o..o + 3].copy_from_slice(&c);
            }
        }
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    apply_png_level(&mut enc, PngLevel::Default);
    let mut wr = enc.write_header()?;
    wr.write_image_data(&data)?;
    wr.finish()?;
    Ok(())
}

/// Write the normal, emission and material (R = roughness, G = metallic) atlases next to the
/// colour atlas, for those kinds that at least one texture of the pack provides.
pub fn write_atlas_pbr(
    dir: &Path,
    pal: &BlockPalette,
    info: &AtlasInfo,
) -> Result<AtlasPbr, Box<dyn std::error::Error>> {
    let mut a = Atlas {
        scale: info.tex_px as usize,
        tiles: Vec::new(),
        normal: Vec::new(),
        emission: Vec::new(),
        material: Vec::new(),
        alpha: Vec::new(),
    };
    a.build_pbr(pal);
    let mut out = AtlasPbr::default();
    for (tiles, name, default, slot) in [
        (
            &a.normal,
            "atlas_normal.png",
            [128, 128, 255],
            &mut out.normal,
        ),
        (
            &a.emission,
            "atlas_emission.png",
            [0, 0, 0],
            &mut out.emission,
        ),
        (
            &a.material,
            "atlas_material.png",
            [255, 0, 0],
            &mut out.material,
        ),
    ] {
        if tiles.iter().any(|t| t.is_some()) {
            write_grid(&dir.join(name), info, tiles, default)?;
            *slot = Some(name.to_string());
        }
    }
    Ok(out)
}

/// Write every block texture of the palette, `px` pixels each, into one grid image.
/// Texture `i` sits at column `i % cols`, row `i / cols`.
pub fn write_atlas(
    path: &Path,
    pal: &BlockPalette,
    px: u32,
) -> Result<AtlasInfo, Box<dyn std::error::Error>> {
    let count = pal.textures().len().max(1) as u32;
    let cols = (count as f64).sqrt().ceil() as u32;
    let rows = count.div_ceil(cols);
    let (w, h) = (cols * px, rows * px);
    let mut data = vec![0u8; (w * h * 3) as usize];
    for (i, t) in pal.textures().iter().enumerate() {
        let (cx, cy) = (i as u32 % cols, i as u32 / cols);
        let tex = resample(t, px as usize);
        for v in 0..px {
            for u in 0..px {
                let c = tex[(v * px + u) as usize];
                let o = (((cy * px + v) * w) + cx * px + u) as usize * 3;
                data[o..o + 3].copy_from_slice(&c);
            }
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    apply_png_level(&mut enc, PngLevel::Default);
    let mut wr = enc.write_header()?;
    wr.write_image_data(&data)?;
    wr.finish()?;
    Ok(AtlasInfo {
        cols,
        rows,
        tex_px: px,
        count,
        width: w,
        height: h,
    })
}

/// CPU reference of the indexed bundle: the colour of texel (u, v) of a block from its
/// `block_index`, `variant` and `tint` (no shading), given the atlas image data.
pub fn reconstruct_albedo(
    atlas: &[u8],
    info: &AtlasInfo,
    index: u16,
    variant: u8,
    tint: [u8; 3],
    u: usize,
    v: usize,
) -> [u8; 3] {
    if index == NO_BLOCK_TEXTURE {
        return tint;
    }
    let px = info.tex_px as usize;
    let (ru, rv) = rotated_texel(variant as u32, u, v, px);
    let (cx, cy) = (
        index as usize % info.cols as usize,
        index as usize / info.cols as usize,
    );
    let o = ((cy * px + rv) * info.width as usize + cx * px + ru) * 3;
    let m = |c: u8, t: u8| ((c as u32 * t as u32 + 127) / 255) as u8;
    [
        m(atlas[o], tint[0]),
        m(atlas[o + 1], tint[1]),
        m(atlas[o + 2], tint[2]),
    ]
}

/// Height or floor height as 16 bits over the fixed range `min_y..=max_y`. The range is
/// global (never per tile), so neighbouring tiles agree exactly on shared values.
pub fn encode_height(y: i32, min_y: i32, max_y: i32) -> u16 {
    let span = (max_y - min_y).max(1) as f64;
    (((y - min_y) as f64 / span) * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16
}

/// Inverse of [`encode_height`], rounded to a whole block.
pub fn decode_height(v: u16, min_y: i32, max_y: i32) -> i32 {
    min_y + (v as f64 / 65535.0 * (max_y - min_y).max(1) as f64).round() as i32
}

/// Stable display colour of a biome id (0 = no data = black).
pub fn biome_color(id: u16) -> [u8; 3] {
    if id == 0 {
        return [0, 0, 0];
    }
    let mut h = (id as u32).wrapping_mul(0x9E37_79B1) ^ 0x85EB_CA6B;
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    [
        64 + (h & 0xBF) as u8,
        64 + ((h >> 8) & 0xBF) as u8,
        64 + ((h >> 16) & 0xBF) as u8,
    ]
}

/// A data layer image: `data` is row-major, 16-bit samples big-endian (PNG order).
pub struct LayerImage {
    pub width: u32,
    pub height: u32,
    pub color: png::ColorType,
    pub depth: png::BitDepth,
    pub data: Vec<u8>,
}

/// Build one data layer of a region at 1 px/block. Returns `None` for an unknown name.
/// `depth` counts blocks from the top of the world (`max_y`) down to the surface.
pub fn data_layer(
    name: &str,
    g: &claudius_extract::Gbuffer,
    min_y: i32,
    max_y: i32,
) -> Option<LayerImage> {
    use png::{BitDepth, ColorType};
    let n = g.block.len();
    let side = claudius_extract::REGION_BLOCKS as u32;
    let (color, depth, data) = match name {
        "height" | "floor_height" => {
            let src = if name == "height" {
                &g.height
            } else {
                &g.floor_height
            };
            let mut d = Vec::with_capacity(n * 2);
            for (&blk, &h) in g.block.iter().zip(src.iter()).take(n) {
                let v = if blk == 0 {
                    0
                } else {
                    encode_height(h as i32, min_y, max_y)
                };
                d.extend_from_slice(&v.to_be_bytes());
            }
            (ColorType::Grayscale, BitDepth::Sixteen, d)
        }
        "depth" => {
            let mut d = Vec::with_capacity(n * 2);
            for i in 0..n {
                let v = if g.block[i] == 0 {
                    0
                } else {
                    (max_y + 1 - g.height[i] as i32).clamp(0, 65535) as u16
                };
                d.extend_from_slice(&v.to_be_bytes());
            }
            (ColorType::Grayscale, BitDepth::Sixteen, d)
        }
        "water_depth" => (ColorType::Grayscale, BitDepth::Eight, g.water_depth.clone()),
        // 0..15 scaled to 0..255 (x 17); columns without data stay 0.
        "sky_light" | "block_light" => {
            let src = if name == "sky_light" {
                &g.sky_light
            } else {
                &g.block_light
            };
            let d: Vec<u8> = (0..n)
                .map(|i| {
                    if g.block[i] == 0 {
                        0
                    } else {
                        src[i].min(15) * 17
                    }
                })
                .collect();
            (ColorType::Grayscale, BitDepth::Eight, d)
        }
        "biome" => {
            let mut d = Vec::with_capacity(n * 3);
            for i in 0..n {
                let c = if g.block[i] == 0 {
                    [0, 0, 0]
                } else {
                    biome_color(g.biome[i])
                };
                d.extend_from_slice(&c);
            }
            (ColorType::Rgb, BitDepth::Eight, d)
        }
        "mask" => (
            ColorType::Grayscale,
            BitDepth::Eight,
            g.block
                .iter()
                .map(|&b| if b == 0 { 0 } else { 255 })
                .collect(),
        ),
        _ => return None,
    };
    Some(LayerImage {
        width: side,
        height: side,
        color,
        depth,
        data,
    })
}

pub fn write_layer(
    path: &Path,
    img: &LayerImage,
    level: PngLevel,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, img.width, img.height);
    enc.set_color(img.color);
    enc.set_depth(img.depth);
    apply_png_level(&mut enc, level);
    let mut w = enc.write_header()?;
    w.write_image_data(&img.data)?;
    w.finish()?;
    Ok(())
}
