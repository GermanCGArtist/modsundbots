//! CPU renderer for the flat / cartographic style (DESIGN.md 5.4).
//!
//! Region G-buffers in, chunk-aligned PNG tiles out. Shading: block colour, per-biome
//! grass/foliage/water tints blended over a 5x5 neighbourhood (like the game), water depth
//! blend and a north-west hillshade. Shading reads a one-region halo so region borders are
//! seamless.

use claudius_assets::{BiomeColors, BlockInfo, BlockPalette, Kind, Texture, Tint};
use claudius_extract::{Class, Classifier, Gbuffer, REGION_BLOCKS};
use std::path::Path;

/// Adapter so the extractor can ask the asset palette what a block or biome means.
pub struct PaletteClassifier<'a>(pub &'a BlockPalette);

impl Classifier for PaletteClassifier<'_> {
    fn classify(&self, block: &str) -> Class {
        match self.0.info(block).kind {
            Kind::Air | Kind::SeeThrough => Class::Skip,
            Kind::Solid => Class::Solid,
            Kind::Water => Class::Liquid,
        }
    }

    fn state_key<'a>(
        &self,
        name: &'a str,
        props: &[(String, String)],
    ) -> std::borrow::Cow<'a, str> {
        self.0.state_key(name, props)
    }

    fn overlay(&self, key: &str) -> bool {
        self.0.is_overlay(key)
    }

    fn holey(&self, key: &str) -> bool {
        self.0.is_holey(key)
    }

    fn hangs(&self, key: &str) -> bool {
        self.0.hangs(key)
    }

    fn biome_id(&self, biome: &str) -> u16 {
        self.0.biome_id(biome)
    }
}

/// Largest tile edge, in chunks, such that the tile is at most `max_px` pixels wide.
/// Tiles never cross region borders, so the edge divides 32.
pub fn tile_edge_chunks(scale: u32, max_px: u32) -> Option<u32> {
    [32u32, 16, 8, 4, 2, 1]
        .into_iter()
        .find(|e| e * 16 * scale <= max_px)
}

/// The region being shaded (centre) and its eight neighbours, `around[dz + 1][dx + 1]`.
/// Missing neighbours (unexplored world) are `None`.
pub type Around<'a> = [[Option<&'a Gbuffer>; 3]; 3];

/// Radius of the biome colour blend (5x5, the game's default).
const BLEND: i32 = 2;
/// Cells of neighbour data around the region that shading reads.
pub const HALO: usize = BLEND as usize;
pub const REGION: usize = REGION_BLOCKS;
pub const PADDED: usize = REGION + 2 * HALO;
/// "No data here" marker in `ShadeInputs::relief`. Real heights are within +-2048.
pub const NODATA: i32 = -100_000;

struct View<'a> {
    around: &'a Around<'a>,
}

impl<'a> View<'a> {
    /// Cell at region-local block coordinates, which may lie up to a region outside.
    /// `None` for no data.
    fn cell(&self, x: i32, z: i32) -> Option<(&'a Gbuffer, usize)> {
        let n = REGION_BLOCKS as i32;
        let (rx, rz) = (x.div_euclid(n), z.div_euclid(n));
        if !(-1..=1).contains(&rx) || !(-1..=1).contains(&rz) {
            return None;
        }
        let g = self.around[(rz + 1) as usize][(rx + 1) as usize]?;
        let i = z.rem_euclid(n) as usize * REGION_BLOCKS + x.rem_euclid(n) as usize;
        (g.block[i] != 0).then_some((g, i))
    }
}

fn relief(g: &Gbuffer, i: usize, textured: bool) -> i32 {
    // Under water the sea floor is used, so lakes show their bed. A small block (a button,
    // bamboo, a fence) has no shadow of its own on a textured map: the ground counts.
    if g.water_depth[i] > 0 || (textured && g.under[i] != 0) {
        g.floor_height[i] as i32
    } else {
        g.height[i] as i32
    }
}

fn pack(c: [u8; 3]) -> u32 {
    (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32
}

fn unpack(c: u32) -> [f32; 3] {
    [
        ((c >> 16) & 255) as f32,
        ((c >> 8) & 255) as f32,
        (c & 255) as f32,
    ]
}

/// Cell kinds in `ShadeInputs::cells[i][2]`.
pub const KIND_NONE: u32 = 0;
pub const KIND_PLAIN: u32 = 1;
pub const KIND_GRASS: u32 = 2;
pub const KIND_FOLIAGE: u32 = 3;
pub const KIND_WATER: u32 = 4;

/// Everything shading needs, as flat integer arrays. This is the exact input of both the
/// the shader, so a shading step can be tested on identical data.
pub struct ShadeInputs {
    /// `PADDED * PADDED` relief heights (region plus a `HALO` border), `NODATA` where empty.
    pub relief: Vec<i32>,
    /// Same layout: biome id of the surface (only meaningful where relief != NODATA).
    pub biome: Vec<u32>,
    /// `REGION * REGION` cells: `[colour 0xRRGGBB, floor colour, kind, water depth]`.
    pub cells: Vec<[u32; 4]>,
    /// Per biome id: `[grass, foliage, water, 0]` as 0xRRGGBB.
    pub table: Vec<[u32; 4]>,
    /// Textured style only (the GPU shader ignores these): per cell the atlas index of the
    /// visible block's top texture, of the floor block under water, and the fixed-tint
    /// multiplier (0xRRGGBB) of the visible block. `NO_TEXTURE` = use the flat colour.
    pub tex: Vec<u32>,
    pub floor_tex: Vec<u32>,
    pub tex_mul: Vec<u32>,
    /// Atlas index of a side texture of the block (of the floor block under water), with
    /// [`SIDE_TINT`] set if the biome tint applies to it; `NO_TEXTURE` = none.
    pub side_tex: Vec<u32>,
    /// Textured style only: atlas index of the flat decal (rail, redstone wire) on the surface
    /// of each cell and its colour multiplier (0xRRGGBB); `NO_TEXTURE` = none.
    pub overlay_tex: Vec<u32>,
    pub overlay_mul: Vec<u32>,
    /// World block coordinates (x, z) of the region's corner; texture rotation is hashed from
    /// world coordinates, so it does not repeat from region to region.
    pub origin: [i32; 2],
}

/// Bit in `side_tex`: the side texture is multiplied with the tint of the column.
pub const SIDE_TINT: u32 = 1 << 30;

pub const NO_TEXTURE: u32 = u32::MAX;
/// Bits in `overlay_mul`: the decal takes the biome grass / foliage colour of its cell (the low 24
/// bits are the colour to use where the ground has no biome colour).
pub const OV_GRASS: u32 = 1 << 24;
pub const OV_FOLIAGE: u32 = 1 << 25;
/// Bit in `tex_mul`: the block's texture is rotated pseudo-randomly (as the game does).
pub const TEX_ROTATE: u32 = 1 << 31;

pub fn prepare(around: &Around, pal: &BlockPalette) -> ShadeInputs {
    prepare_for(around, pal, false)
}

/// Like [`prepare`]; with `textured` the tint and colour of block states that look different
/// from their block (a lying log, a snowy grass block) come from the state's own top face. The
/// flat style keeps the name-level colours.
pub fn prepare_for(around: &Around, pal: &BlockPalette, textured: bool) -> ShadeInputs {
    let center = around[1][1].expect("centre region");
    let view = View { around };
    let table: Vec<[u32; 4]> = (0..=pal.biome_count() as u16)
        .map(|id| {
            let c: BiomeColors = pal.biome_colors(id);
            [pack(c.grass), pack(c.foliage), pack(c.water), 0]
        })
        .collect();

    let mut relief_v = vec![NODATA; PADDED * PADDED];
    let mut biome = vec![0u32; PADDED * PADDED];
    for pz in 0..PADDED {
        for px in 0..PADDED {
            if let Some((g, i)) = view.cell(px as i32 - HALO as i32, pz as i32 - HALO as i32) {
                relief_v[pz * PADDED + px] = relief(g, i, textured);
                let id = g.biome[i] as usize;
                biome[pz * PADDED + px] = if id < table.len() { id as u32 } else { 0 };
            }
        }
    }

    let infos: Vec<BlockInfo> = center
        .names
        .iter()
        .map(|name| {
            if textured {
                pal.textured_info(name)
            } else {
                pal.info(name)
            }
        })
        .collect();
    let mut cells = vec![[0u32; 4]; REGION * REGION];
    let mut tex = vec![NO_TEXTURE; REGION * REGION];
    let mut floor_tex = vec![NO_TEXTURE; REGION * REGION];
    let mut tex_mul = vec![0xFF_FFFFu32; REGION * REGION];
    let mut side_tex = vec![NO_TEXTURE; REGION * REGION];
    let side_lookup: Vec<Option<u32>> = center
        .names
        .iter()
        .map(|n| {
            pal.side_texture_of(n)
                .map(|(i, tinted)| i | if tinted { SIDE_TINT } else { 0 })
        })
        .collect();
    let mut overlay_tex = vec![NO_TEXTURE; REGION * REGION];
    let mut overlay_mul = vec![0xFF_FFFFu32; REGION * REGION];
    // per name: the atlas index and multiplier of a block drawn as a decal
    let decals: Vec<Option<(u32, u32)>> = if textured {
        center
            .names
            .iter()
            .map(|n| {
                (pal.is_overlay(n) || pal.is_holey(n))
                    .then(|| pal.overlay_look(n))
                    .flatten()
                    .map(|(s, m, t)| {
                        let flag = match t {
                            Tint::None => 0,
                            Tint::Grass => OV_GRASS,
                            Tint::Foliage => OV_FOLIAGE,
                        };
                        (s, pack(m) | flag)
                    })
            })
            .collect()
    } else {
        Vec::new()
    };
    if textured {
        for (i, &o) in center.overlay.iter().enumerate() {
            if o != 0 {
                if let Some((t, m)) = decals[o as usize] {
                    overlay_tex[i] = t;
                    overlay_mul[i] = m;
                }
            }
        }
    }
    let water_tex = pal.water_texture().unwrap_or(NO_TEXTURE);
    let lookup: Vec<Option<(u32, u32)>> = center
        .names
        .iter()
        .map(|n| {
            pal.texture_of(n).map(|(i, m)| {
                let code = pal.rotation_code(n) as u32;
                let flag = if code != 0 { TEX_ROTATE } else { 0 };
                (i, pack(m) | flag | ((code & 3) << ROT_CODE_SHIFT))
            })
        })
        .collect();
    for (i, cell) in cells.iter_mut().enumerate() {
        let b = center.block[i];
        if b == 0 {
            continue;
        }
        // a flat block with holes (rail): the ground below is the block, the rail a decal on it
        let b = if textured && center.under[i] != 0 {
            if let Some((t, m)) = decals[b as usize] {
                overlay_tex[i] = t;
                overlay_mul[i] = m;
            }
            center.under[i]
        } else {
            b
        };
        let info = &infos[b as usize];
        // a fence standing in water: the water below it, with its own floor and depth
        let wet = textured && center.under[i] != 0 && info.kind == Kind::Water;
        let floor_id = if wet {
            center.wet_floor[i]
        } else {
            center.floor_block[i]
        };
        let depth = if wet {
            center.wet_depth[i]
        } else {
            center.water_depth[i]
        };
        let (kind, floor) = if info.kind == Kind::Water {
            (KIND_WATER, pack(infos[floor_id as usize].flat_color()))
        } else {
            let k = match info.tint {
                Tint::None => KIND_PLAIN,
                Tint::Grass => KIND_GRASS,
                Tint::Foliage => KIND_FOLIAGE,
            };
            (k, 0)
        };
        *cell = [pack(info.color), floor, kind, depth as u32];
        if let Some((t, m)) = lookup[b as usize] {
            tex[i] = t;
            tex_mul[i] = m;
        }
        let side_of = if kind == KIND_WATER { floor_id } else { b };
        if let Some(s) = side_lookup[side_of as usize] {
            side_tex[i] = s;
        }
        if kind == KIND_WATER {
            tex[i] = water_tex;
            if let Some((t, _)) = lookup[floor_id as usize] {
                floor_tex[i] = t;
            }
        }
    }
    ShadeInputs {
        relief: relief_v,
        biome,
        cells,
        table,
        tex,
        floor_tex,
        tex_mul,
        side_tex,
        overlay_tex,
        overlay_mul,
        origin: [
            center.region.x * REGION as i32,
            center.region.z * REGION as i32,
        ],
    }
}

/// One RGBA pixel per block (alpha 0 = no data).
pub struct Shaded {
    pub rgba: Vec<[u8; 4]>,
}

/// Average biome colour (`sel`: 0 grass, 1 foliage, 2 water) around padded index `p`.
/// Integer sums, so results are exactly reproducible.
fn blend(inp: &ShadeInputs, p: usize, sel: usize) -> [f32; 3] {
    let (mut sum, mut n) = ([0u32; 3], 0u32);
    for dz in -BLEND..=BLEND {
        for dx in -BLEND..=BLEND {
            let q = (p as isize + dz as isize * PADDED as isize + dx as isize) as usize;
            if inp.relief[q] != NODATA {
                let c = inp.table[inp.biome[q] as usize][sel];
                sum[0] += (c >> 16) & 255;
                sum[1] += (c >> 8) & 255;
                sum[2] += c & 255;
                n += 1;
            }
        }
    }
    if n == 0 {
        return unpack(inp.table[0][sel]);
    }
    [
        (sum[0] / n) as f32,
        (sum[1] / n) as f32,
        (sum[2] / n) as f32,
    ]
}

fn to_byte(v: f32) -> u8 {
    (v + 0.5).floor().clamp(0.0, 255.0) as u8
}

/// Per-block shading terms shared by the flat and the textured renderer.
struct BlockShade {
    kind: u32,
    /// Hillshade (and depth darkening) multiplier.
    shade: f32,
    /// Blended biome colour for grass / foliage / water cells.
    tint: [f32; 3],
    /// Water opacity over the floor (water cells only).
    water_alpha: f32,
}

fn block_shade(inp: &ShadeInputs, x: usize, z: usize) -> Option<BlockShade> {
    let i = z * REGION + x;
    let c = inp.cells[i];
    let kind = c[2];
    if kind == KIND_NONE {
        return None;
    }
    let p = (z + HALO) * PADDED + x + HALO;
    let h = inp.relief[p];
    let west = match inp.relief[p - 1] {
        NODATA => h,
        v => v,
    };
    let north = match inp.relief[p - PADDED] {
        NODATA => h,
        v => v,
    };
    let slope = ((h - west) + (h - north)).clamp(-4, 4) as f32;
    let mut shade = (1.0 + 0.09 * slope).clamp(0.6, 1.4);
    let mut tint = [0.0; 3];
    let mut water_alpha = 0.0;
    if kind >= KIND_GRASS {
        tint = blend(inp, p, (kind - KIND_GRASS) as usize);
        if kind == KIND_WATER {
            let depth = c[3] as f32;
            water_alpha = (1.0 - (-depth / 6.0).exp()).max(0.35);
            shade *= 1.0 - 0.3 * (depth / 30.0).min(1.0);
            // Relief under water is weak; keep it subtle.
            shade = 1.0 + (shade - 1.0) * 0.6;
        }
    }
    Some(BlockShade {
        kind,
        shade,
        tint,
        water_alpha,
    })
}

/// The flat-style shader.
pub fn shade_cpu(inp: &ShadeInputs) -> Shaded {
    let mut out = vec![[0u8; 4]; REGION * REGION];
    for z in 0..REGION {
        for x in 0..REGION {
            let i = z * REGION + x;
            let Some(b) = block_shade(inp, x, z) else {
                continue;
            };
            let c = inp.cells[i];
            let mut col = unpack(c[0]);
            if b.kind == KIND_WATER {
                let floor = unpack(c[1]);
                for k in 0..3 {
                    col[k] = floor[k] * (1.0 - b.water_alpha) + b.tint[k] * b.water_alpha;
                }
            } else if b.kind >= KIND_GRASS {
                for (c, t) in col.iter_mut().zip(b.tint.iter()) {
                    *c = *c * *t / 255.0;
                }
            }
            out[i] = [
                to_byte(col[0] * b.shade),
                to_byte(col[1] * b.shade),
                to_byte(col[2] * b.shade),
                255,
            ];
        }
    }
    Shaded { rgba: out }
}

/// Block textures resampled to the output scale: `tiles[texture][v * scale + u]`.
pub struct Atlas {
    pub scale: usize,
    pub tiles: Vec<Vec<[u8; 3]>>,
    /// Tangent-space normals (`n * 0.5 + 0.5`, z rebuilt), per texture, if the pack has them.
    /// Empty unless [`Atlas::build_pbr`] ran.
    pub normal: Vec<Option<Vec<[u8; 3]>>>,
    /// Emitted colour per texture (albedo times emission strength, or the `_e` texture).
    pub emission: Vec<Option<Vec<[u8; 3]>>>,
    /// Per texture with a specular map: R = roughness, G = metallic (0 or 255), B unused.
    pub material: Vec<Option<Vec<[u8; 3]>>>,
    /// Opacity (0..255) per texel of the textures that are drawn as decals; `None` for the rest.
    pub alpha: Vec<Option<Vec<u8>>>,
}

fn srgb_to_linear(v: u8) -> f32 {
    let c = v as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(l: f32) -> u8 {
    let c = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    to_byte(c * 255.0)
}

/// Resample one texture to `s x s`. Larger output: nearest neighbour (crisp pixels).
/// Smaller output: area average in linear light. Transparent texels take the texture's
/// average colour, so leaves and the like have no holes on the map.
pub fn resample(t: &Texture, s: usize) -> Vec<[u8; 3]> {
    let n = t.size;
    let avg = t.avg;
    // Colour of one source texel with the hole fill applied.
    let texel = |x: usize, y: usize| -> [u8; 3] {
        let [r, g, b, a] = t.rgba[y * n + x];
        let a = a as f32 / 255.0;
        let m = |c: u8, f: u8| (c as f32 * a + f as f32 * (1.0 - a) + 0.5).floor() as u8;
        [m(r, avg[0]), m(g, avg[1]), m(b, avg[2])]
    };
    let mut out = Vec::with_capacity(s * s);
    for v in 0..s {
        for u in 0..s {
            if s >= n {
                out.push(texel(u * n / s, v * n / s));
            } else {
                let (x0, x1) = (u * n / s, ((u + 1) * n / s).max(u * n / s + 1));
                let (y0, y1) = (v * n / s, ((v + 1) * n / s).max(v * n / s + 1));
                let mut sum = [0.0f32; 3];
                let mut cnt = 0.0f32;
                for y in y0..y1 {
                    for x in x0..x1 {
                        let c = texel(x, y);
                        for k in 0..3 {
                            sum[k] += srgb_to_linear(c[k]);
                        }
                        cnt += 1.0;
                    }
                }
                out.push([
                    linear_to_srgb(sum[0] / cnt),
                    linear_to_srgb(sum[1] / cnt),
                    linear_to_srgb(sum[2] / cnt),
                ]);
            }
        }
    }
    out
}

impl Atlas {
    pub fn build(pal: &BlockPalette, scale: u32) -> Self {
        let s = scale as usize;
        Atlas {
            scale: s,
            tiles: pal
                .textures()
                .iter()
                .take(pal.map_texture_count())
                .map(|t| resample(t, s))
                .collect(),
            normal: Vec::new(),
            emission: Vec::new(),
            material: Vec::new(),
            alpha: Self::decal_alpha(pal, s),
        }
    }

    /// The opacity of every texture used by a decal, resampled like the colours.
    fn decal_alpha(pal: &BlockPalette, s: usize) -> Vec<Option<Vec<u8>>> {
        let slots = pal.overlay_slots();
        pal.textures()
            .iter()
            .take(pal.map_texture_count())
            .enumerate()
            .map(|(i, t)| {
                slots.contains(&(i as u32)).then(|| {
                    let n = t.size;
                    let mut out = Vec::with_capacity(s * s);
                    for v in 0..s {
                        for u in 0..s {
                            let (x0, x1) = (u * n / s, ((u + 1) * n / s).max(u * n / s + 1));
                            let (y0, y1) = (v * n / s, ((v + 1) * n / s).max(v * n / s + 1));
                            let (mut sum, mut cnt) = (0u32, 0u32);
                            for y in y0..y1.min(n) {
                                for x in x0..x1.min(n) {
                                    sum += t.rgba[y * n + x][3] as u32;
                                    cnt += 1;
                                }
                            }
                            out.push(((sum + cnt / 2) / cnt.max(1)) as u8);
                        }
                    }
                    out
                })
            })
            .collect()
    }

    /// Also resample the PBR companions (normal maps, emission) of the pack.
    pub fn build_pbr(&mut self, pal: &BlockPalette) {
        let s = self.scale;
        self.normal = pal
            .textures()
            .iter()
            .take(pal.map_texture_count())
            .map(|t| t.normal.as_ref().map(|c| resample_normals(c, s)))
            .collect();
        self.emission = pal
            .textures()
            .iter()
            .take(pal.map_texture_count())
            .map(|t| emission_texels(t).map(|(px, n)| resample_rgb(&px, n, s)))
            .collect();
        self.material = pal
            .textures()
            .iter()
            .take(pal.map_texture_count())
            .map(|t| material_texels(t).map(|(px, n)| resample_rgb(&px, n, s)))
            .collect();
    }
}

fn decode_normal(c: [u8; 4]) -> [f32; 3] {
    let x = c[0] as f32 / 255.0 * 2.0 - 1.0;
    let y = c[1] as f32 / 255.0 * 2.0 - 1.0;
    let z = (1.0 - x * x - y * y).max(0.0).sqrt();
    [x, y, z]
}

fn encode_normal(v: [f32; 3]) -> [u8; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l < 1e-6 {
        return [128, 128, 255];
    }
    [
        to_byte((v[0] / l * 0.5 + 0.5) * 255.0),
        to_byte((v[1] / l * 0.5 + 0.5) * 255.0),
        to_byte((v[2] / l * 0.5 + 0.5) * 255.0),
    ]
}

/// Normal map resampled to `s x s`: nearest when enlarging, averaged vectors when shrinking.
pub fn resample_normals(c: &claudius_assets::Companion, s: usize) -> Vec<[u8; 3]> {
    let n = c.size;
    let mut out = Vec::with_capacity(s * s);
    for v in 0..s {
        for u in 0..s {
            let (x0, x1) = (u * n / s, ((u + 1) * n / s).max(u * n / s + 1));
            let (y0, y1) = (v * n / s, ((v + 1) * n / s).max(v * n / s + 1));
            let mut sum = [0.0f32; 3];
            for y in y0..y1.min(n) {
                for x in x0..x1.min(n) {
                    let d = decode_normal(c.rgba[y * n + x]);
                    for k in 0..3 {
                        sum[k] += d[k];
                    }
                }
            }
            out.push(encode_normal(sum));
        }
    }
    out
}

/// Emitted colour of a texture at its own (colour) resolution and that size, if it emits.
/// labPBR: specular alpha 0..254 is the strength (255 = none); an `_e` texture wins.
fn emission_texels(t: &Texture) -> Option<(Vec<[u8; 3]>, usize)> {
    let n = t.size;
    if let Some(e) = &t.emissive {
        let px = (0..n * n)
            .map(|i| {
                let (x, y) = (i % n, i / n);
                let c = e.rgba[(y * e.size / n) * e.size + x * e.size / n];
                [c[0], c[1], c[2]]
            })
            .collect();
        return Some((px, n));
    }
    let sp = t.spec.as_ref()?;
    let mut any = false;
    let px: Vec<[u8; 3]> = (0..n * n)
        .map(|i| {
            let (x, y) = (i % n, i / n);
            let a = sp.rgba[(y * sp.size / n) * sp.size + x * sp.size / n][3];
            let k = if a == 255 { 0.0 } else { a as f32 / 254.0 };
            if k > 0.0 {
                any = true;
            }
            let c = t.rgba[i];
            [
                to_byte(c[0] as f32 * k),
                to_byte(c[1] as f32 * k),
                to_byte(c[2] as f32 * k),
            ]
        })
        .collect();
    any.then_some((px, n))
}

/// Roughness and metallic of a texture from its labPBR specular map, at the colour
/// texture's resolution: R = roughness (`(1 - smoothness)^2`, the red channel is perceptual
/// smoothness), G = 255 for metals (labPBR reserves green 230..=255 for them), B = 0.
fn material_texels(t: &Texture) -> Option<(Vec<[u8; 3]>, usize)> {
    let sp = t.spec.as_ref()?;
    let n = t.size;
    let px = (0..n * n)
        .map(|i| {
            let (x, y) = (i % n, i / n);
            let c = sp.rgba[(y * sp.size / n) * sp.size + x * sp.size / n];
            let smooth = c[0] as f32 / 255.0;
            let rough = to_byte((1.0 - smooth) * (1.0 - smooth) * 255.0);
            [rough, if c[1] >= 230 { 255 } else { 0 }, 0]
        })
        .collect();
    Some((px, n))
}

/// Plain RGB resample: nearest when enlarging, box average when shrinking.
pub fn resample_rgb(px: &[[u8; 3]], n: usize, s: usize) -> Vec<[u8; 3]> {
    let mut out = Vec::with_capacity(s * s);
    for v in 0..s {
        for u in 0..s {
            let (x0, x1) = (u * n / s, ((u + 1) * n / s).max(u * n / s + 1));
            let (y0, y1) = (v * n / s, ((v + 1) * n / s).max(v * n / s + 1));
            let mut sum = [0u32; 3];
            let mut cnt = 0u32;
            for y in y0..y1.min(n) {
                for x in x0..x1.min(n) {
                    let c = px[y * n + x];
                    for k in 0..3 {
                        sum[k] += c[k] as u32;
                    }
                    cnt += 1;
                }
            }
            let cnt = cnt.max(1);
            out.push([
                ((sum[0] + cnt / 2) / cnt) as u8,
                ((sum[1] + cnt / 2) / cnt) as u8,
                ((sum[2] + cnt / 2) / cnt) as u8,
            ]);
        }
    }
    out
}

/// Which PBR layer [`render_tile_pbr`] draws.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PbrLayer {
    Normal,
    Emission,
    /// Grey image: 255 = fully rough. Blocks without a specular map are rough (255).
    Roughness,
    /// Grey image: 255 = metal (labPBR specular green >= 230). Default 0.
    Metallic,
}

/// Same tile grid, texture lookup and random rotation as [`render_tile_textured`], but
/// draws the normal map (tangent space; the vector is rotated with the texture) or the
/// emitted colour instead of the shaded albedo. Blocks without data get a flat normal or
/// black. `None` if the tile holds no data.
pub fn render_tile_pbr(
    inp: &ShadeInputs,
    atlas: &Atlas,
    edge_chunks: u32,
    tx: u32,
    tz: u32,
    layer: PbrLayer,
) -> Option<Tile> {
    let blocks = (edge_chunks * 16) as usize;
    let (x0, z0) = (tx as usize * blocks, tz as usize * blocks);
    let s = atlas.scale;
    let side = blocks * s;
    let covered: Vec<bool> = (0..blocks * blocks)
        .map(|n| block_shade(inp, x0 + n % blocks, z0 + n / blocks).is_some())
        .collect();
    let count = covered.iter().filter(|&&c| c).count();
    if count == 0 {
        return None;
    }
    let all = count == blocks * blocks;
    let ch = if all { 3 } else { 4 };
    let mut data = vec![0u8; side * side * ch];
    let source = match layer {
        PbrLayer::Normal => &atlas.normal,
        PbrLayer::Emission => &atlas.emission,
        PbrLayer::Roughness | PbrLayer::Metallic => &atlas.material,
    };
    let default: [u8; 3] = match layer {
        PbrLayer::Normal => [128, 128, 255],
        PbrLayer::Emission | PbrLayer::Metallic => [0, 0, 0],
        PbrLayer::Roughness => [255, 255, 255],
    };
    for pz in 0..side {
        let (bz, v) = (pz / s, pz % s);
        for px in 0..side {
            let (bx, u) = (px / s, px % s);
            if !covered[bz * blocks + bx] {
                continue;
            }
            let i = (z0 + bz) * REGION + x0 + bx;
            let (mut ru, mut rv) = (u, v);
            let mut rot = 0u32;
            if inp.tex_mul[i] & TEX_ROTATE != 0 {
                rot = cell_rotation(inp, x0 + bx, z0 + bz);
                (ru, rv) = match rot {
                    0 => (u, v),
                    1 => (s - 1 - v, u),
                    2 => (s - 1 - u, s - 1 - v),
                    _ => (v, s - 1 - u),
                };
            }
            let mut c = default;
            let t = inp.tex[i];
            if layer == PbrLayer::Roughness && inp.cells[i][2] == KIND_WATER {
                c = [25, 25, 25]; // water is smooth
            }
            // Water keeps the flat defaults; only real block textures have companions.
            if t != NO_TEXTURE && inp.cells[i][2] != KIND_WATER {
                if let Some(Some(tile)) = source.get(t as usize) {
                    c = tile[rv * s + ru];
                    match layer {
                        PbrLayer::Roughness => c = [c[0]; 3],
                        PbrLayer::Metallic => c = [c[1]; 3],
                        _ => {}
                    }
                    if layer == PbrLayer::Normal && rot != 0 {
                        let x = c[0] as f32 / 255.0 * 2.0 - 1.0;
                        let y = c[1] as f32 / 255.0 * 2.0 - 1.0;
                        let (nx, ny) = match rot {
                            1 => (-y, x),
                            2 => (-x, -y),
                            _ => (y, -x),
                        };
                        c[0] = to_byte((nx * 0.5 + 0.5) * 255.0);
                        c[1] = to_byte((ny * 0.5 + 0.5) * 255.0);
                    }
                }
            }
            let d = (pz * side + px) * ch;
            data[d..d + 3].copy_from_slice(&c);
            if ch == 4 {
                data[d + 3] = 255;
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

/// Render one tile of the textured style straight from the shading inputs (a whole
/// region at 16 px/block would be 200 MB, so tiles are produced one at a time).
/// `None` if the tile holds no data.
pub fn render_tile_textured(
    inp: &ShadeInputs,
    atlas: &Atlas,
    edge_chunks: u32,
    tx: u32,
    tz: u32,
) -> Option<Tile> {
    let blocks = (edge_chunks * 16) as usize;
    let (x0, z0) = (tx as usize * blocks, tz as usize * blocks);
    let s = atlas.scale;
    let side = blocks * s;

    let mut shades: Vec<Option<BlockShade>> = Vec::with_capacity(blocks * blocks);
    for z in 0..blocks {
        for x in 0..blocks {
            shades.push(block_shade(inp, x0 + x, z0 + z));
        }
    }
    let covered = shades.iter().filter(|b| b.is_some()).count();
    if covered == 0 {
        return None;
    }
    let all = covered == blocks * blocks;
    let ch = if all { 3 } else { 4 };
    let mut data = vec![0u8; side * side * ch];
    let sample = |idx: u32, flat: u32, u: usize, v: usize| -> [f32; 3] {
        if idx == NO_TEXTURE {
            unpack(flat)
        } else {
            let c = atlas.tiles[idx as usize][v * s + u];
            [c[0] as f32, c[1] as f32, c[2] as f32]
        }
    };
    // Mean colour of the water texture, so the texture only adds variation.
    let mut water_mean = [1.0f32; 3];
    if let Some(i) = (0..blocks * blocks).find_map(|n| {
        let (bx, bz) = (n % blocks, n / blocks);
        let i = (z0 + bz) * REGION + x0 + bx;
        (shades[n].as_ref().is_some_and(|b| b.kind == KIND_WATER) && inp.tex[i] != NO_TEXTURE)
            .then_some(inp.tex[i])
    }) {
        let t = &atlas.tiles[i as usize];
        let mut sum = [0.0f32; 3];
        for c in t {
            for k in 0..3 {
                sum[k] += c[k] as f32;
            }
        }
        for k in 0..3 {
            water_mean[k] = (sum[k] / t.len() as f32).max(1.0);
        }
    }
    // Per block (not per texel): the block's data and rotation are looked up once, then the
    // s x s texels are filled.
    for bz in 0..blocks {
        for bx in 0..blocks {
            let Some(b) = &shades[bz * blocks + bx] else {
                continue; // stays transparent
            };
            let i = (z0 + bz) * REGION + x0 + bx;
            let c = inp.cells[i];
            let rot = if inp.tex_mul[i] & TEX_ROTATE != 0 {
                cell_rotation(inp, x0 + bx, z0 + bz)
            } else {
                0
            };
            // Colour factor of everything that is not water: tint or texture multiplier times
            // the shade, folded into one number per channel.
            let fac: Option<[f32; 3]> = if b.kind == KIND_WATER {
                None
            } else if b.kind >= KIND_GRASS {
                Some(std::array::from_fn(|k| b.tint[k] * b.shade / 255.0))
            } else if inp.tex[i] != NO_TEXTURE {
                let m = unpack(inp.tex_mul[i]);
                Some(std::array::from_fn(|k| m[k] * b.shade / 255.0))
            } else {
                Some([b.shade; 3])
            };
            for v in 0..s {
                let pz = bz * s + v;
                for u in 0..s {
                    let px = bx * s + u;
                    let (ru, rv) = match rot {
                        0 => (u, v),
                        1 => (s - 1 - v, u),
                        2 => (s - 1 - u, s - 1 - v),
                        _ => (v, s - 1 - u),
                    };
                    let mut col = sample(inp.tex[i], c[0], ru, rv);
                    let d = (pz * side + px) * ch;
                    if let Some(f) = fac {
                        let mut rgb = [col[0] * f[0], col[1] * f[1], col[2] * f[2]];
                        // a flat decal (rail, redstone wire) lies over the ground
                        let ov = inp.overlay_tex[i];
                        if ov != NO_TEXTURE {
                            if let Some(Some(al)) = atlas.alpha.get(ov as usize) {
                                let a = al[v * s + u] as f32 / 255.0;
                                if a > 0.0 {
                                    let oc = atlas.tiles[ov as usize][v * s + u];
                                    let flags = inp.overlay_mul[i];
                                    let mut m = unpack(flags);
                                    if flags & (OV_GRASS | OV_FOLIAGE) != 0 && b.kind >= KIND_GRASS
                                    {
                                        m = b.tint;
                                    }
                                    for k in 0..3 {
                                        let top = oc[k] as f32 * m[k] / 255.0 * b.shade;
                                        rgb[k] = top * a + rgb[k] * (1.0 - a);
                                    }
                                }
                            }
                        }
                        data[d] = to_byte(rgb[0]);
                        data[d + 1] = to_byte(rgb[1]);
                        data[d + 2] = to_byte(rgb[2]);
                    } else {
                        let floor = sample(inp.floor_tex[i], c[1], ru, rv);
                        // Surface = biome water colour modulated by the (mean-normalised) texture.
                        let surf = if inp.tex[i] == NO_TEXTURE {
                            b.tint
                        } else {
                            let w = sample(inp.tex[i], 0, u, v);
                            [
                                b.tint[0] * w[0] / water_mean[0],
                                b.tint[1] * w[1] / water_mean[1],
                                b.tint[2] * w[2] / water_mean[2],
                            ]
                        };
                        for k in 0..3 {
                            col[k] = floor[k] * (1.0 - b.water_alpha) + surf[k] * b.water_alpha;
                        }
                        data[d] = to_byte(col[0] * b.shade);
                        data[d + 1] = to_byte(col[1] * b.shade);
                        data[d + 2] = to_byte(col[2] * b.shade);
                    }
                    if ch == 4 {
                        data[d + 3] = 255;
                    }
                }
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

/// CPU shading in one step.
pub fn shade_region(around: &Around, pal: &BlockPalette) -> Shaded {
    shade_cpu(&prepare(around, pal))
}

mod layers;
mod tiles;
pub use layers::*;
pub use tiles::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_edges_follow_the_2048_rule() {
        assert_eq!(tile_edge_chunks(1, 2048), Some(32)); // 512 px: whole region
        assert_eq!(tile_edge_chunks(4, 2048), Some(32)); // 2048 px
        assert_eq!(tile_edge_chunks(8, 2048), Some(16)); // 2048 px, 2x2 tiles per region
        assert_eq!(tile_edge_chunks(16, 2048), Some(8)); // 4x4 tiles
        assert_eq!(tile_edge_chunks(16, 100), None); // not even one chunk fits (256 px)
        assert_eq!(tile_edge_chunks(16, 256), Some(1));
    }

    fn shaded_with(cells: &[(usize, usize)]) -> Shaded {
        let mut rgba = vec![[0u8; 4]; REGION_BLOCKS * REGION_BLOCKS];
        for &(x, z) in cells {
            rgba[z * REGION_BLOCKS + x] = [10, 20, 30, 255];
        }
        Shaded { rgba }
    }

    #[test]
    fn empty_tiles_are_skipped_and_full_tiles_are_rgb() {
        let s = shaded_with(&[(0, 0)]);
        assert!(cut_tile(&s, 1, 1, 16, 1).is_none());
        let t = cut_tile(&s, 0, 0, 16, 1).unwrap();
        assert!(!t.opaque);
        assert_eq!(t.data.len(), 256 * 256 * 4);
        assert_eq!(&t.data[..4], &[10, 20, 30, 255]);
        assert_eq!(t.data[4 + 3], 0); // pixel (1,0) has no data

        let all: Vec<(usize, usize)> = (0..16).flat_map(|z| (0..16).map(move |x| (x, z))).collect();
        let s = shaded_with(&all);
        let t = cut_tile(&s, 0, 0, 1, 1).unwrap();
        assert!(t.opaque);
        assert_eq!(t.data.len(), 16 * 16 * 3);
    }

    #[test]
    fn scaling_repeats_pixels() {
        let s = shaded_with(&[(0, 0)]);
        let t = cut_tile(&s, 0, 0, 1, 4).unwrap();
        assert_eq!((t.width, t.height), (64, 64));
        // the 4x4 pixels of block (0,0) are coloured, pixel 4 is not
        assert_eq!(t.data[(3 * 64 + 3) * 4 + 3], 255);
        assert_eq!(t.data[(3 * 64 + 4) * 4 + 3], 0);
    }

    fn tex(size: usize, px: &[[u8; 4]]) -> Texture {
        Texture {
            size,
            rgba: px.to_vec(),
            avg: [100, 100, 100],
            normal: None,
            spec: None,
            emissive: None,
        }
    }

    #[test]
    fn resample_nearest_up_and_area_down() {
        let t = tex(
            2,
            &[
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [255, 255, 255, 255],
            ],
        );
        let up = resample(&t, 4);
        assert_eq!(up[0], [255, 0, 0]);
        assert_eq!(up[1], [255, 0, 0]);
        assert_eq!(up[2], [0, 255, 0]);
        assert_eq!(up[4 * 2], [0, 0, 255]);
        assert_eq!(up[15], [255, 255, 255]);
        // 1x1 is the linear-light average of four texels; a uniform texture stays itself.
        let flat = tex(2, &[[80, 90, 100, 255]; 4]);
        assert_eq!(resample(&flat, 1), vec![[80, 90, 100]]);
        let avg = resample(&t, 1)[0];
        assert!(
            avg[0] > 100 && avg[0] < 200,
            "linear-light mean, got {avg:?}"
        );
    }

    #[test]
    fn transparent_texels_take_the_average_colour() {
        let t = tex(1, &[[255, 0, 0, 0]]);
        assert_eq!(resample(&t, 2)[0], [100, 100, 100]);
    }

    #[test]
    fn downscale_averages_and_weights_by_alpha() {
        let t = Tile {
            width: 2,
            height: 2,
            tx: 0,
            tz: 0,
            data: vec![
                200, 0, 0, 255, 0, 0, 0, 0, //
                200, 0, 0, 255, 0, 0, 0, 0,
            ],
            opaque: false,
        };
        let d = downscale_tile(&t, 2);
        assert_eq!((d.width, d.height), (1, 1));
        assert_eq!(&d.data[..3], &[200, 0, 0]); // transparent texels do not darken
        assert_eq!(d.data[3], 128);
        let same = downscale_tile(&t, 1);
        assert_eq!(same.data, t.data);
        assert_eq!(tile_hash(&t), tile_hash(&same));
    }

    #[test]
    fn textured_tile_samples_the_atlas() {
        let mut inp = ShadeInputs {
            relief: vec![0; PADDED * PADDED],
            biome: vec![0; PADDED * PADDED],
            cells: vec![[0; 4]; REGION * REGION],
            table: vec![[0x91BD59, 0x77AB2F, 0x3F76E4, 0]],
            tex: vec![NO_TEXTURE; REGION * REGION],
            floor_tex: vec![NO_TEXTURE; REGION * REGION],
            tex_mul: vec![0xFF_FFFF; REGION * REGION],
            side_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_mul: vec![0xFF_FFFF; REGION * REGION],
            origin: [0, 0],
        };
        inp.cells[0] = [0x808080, 0, KIND_PLAIN, 0];
        inp.tex[0] = 0;
        let atlas = Atlas {
            scale: 2,
            tiles: vec![vec![[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]]],
            normal: Vec::new(),
            emission: Vec::new(),
            material: Vec::new(),
            alpha: Vec::new(),
        };
        let t = render_tile_textured(&inp, &atlas, 1, 0, 0).unwrap();
        assert_eq!((t.width, t.height), (32, 32));
        assert!(!t.opaque);
        let px = |x: usize, y: usize| &t.data[(y * 32 + x) * 4..(y * 32 + x) * 4 + 4];
        assert_eq!(px(0, 0), &[255, 0, 0, 255]);
        assert_eq!(px(1, 0), &[0, 255, 0, 255]);
        assert_eq!(px(0, 1), &[0, 0, 255, 255]);
        assert_eq!(px(1, 1), &[255, 255, 255, 255]);
        assert_eq!(px(2, 0)[3], 0); // block (1,0) has no data
        assert!(render_tile_textured(&inp, &atlas, 1, 1, 1).is_none());
    }

    #[test]
    fn a_decal_lies_over_the_ground_and_lets_it_show_through() {
        let mut inp = ShadeInputs {
            relief: vec![0; PADDED * PADDED],
            biome: vec![0; PADDED * PADDED],
            cells: vec![[0; 4]; REGION * REGION],
            table: vec![[0x91BD59, 0x77AB2F, 0x3F76E4, 0]],
            tex: vec![NO_TEXTURE; REGION * REGION],
            floor_tex: vec![NO_TEXTURE; REGION * REGION],
            tex_mul: vec![0xFF_FFFF; REGION * REGION],
            side_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_mul: vec![0xFF_FFFF; REGION * REGION],
            origin: [0, 0],
        };
        // block (0, 0): ground texture 0 (all grey) with decal texture 1 on it
        inp.cells[0] = [0x808080, 0, KIND_PLAIN, 0];
        inp.tex[0] = 0;
        inp.overlay_tex[0] = 1;
        // block (1, 0): the same ground without a decal
        inp.cells[1] = [0x808080, 0, KIND_PLAIN, 0];
        inp.tex[1] = 0;
        let atlas = Atlas {
            scale: 2,
            tiles: vec![
                vec![[100, 100, 100]; 4],
                vec![[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]],
            ],
            normal: Vec::new(),
            emission: Vec::new(),
            material: Vec::new(),
            // the decal covers the first texel, half of the second, nothing of the others
            alpha: vec![None, Some(vec![255, 128, 0, 0])],
        };
        let t = render_tile_textured(&inp, &atlas, 1, 0, 0).unwrap();
        let px = |x: usize, y: usize| &t.data[(y * 32 + x) * 4..(y * 32 + x) * 4 + 3];
        assert_eq!(px(0, 0), &[255, 0, 0], "opaque decal texel");
        let mixed = px(1, 0);
        assert!(
            mixed[1] > 100 && mixed[1] < 255 && mixed[0] < 100,
            "half over the ground: {mixed:?}"
        );
        assert_eq!(
            px(0, 1),
            &[100, 100, 100],
            "ground shows where the decal is empty"
        );
        assert_eq!(px(1, 1), &[100, 100, 100]);
        // a cell without a decal is just the ground
        assert_eq!(px(2, 0), &[100, 100, 100]);
    }
    #[test]
    fn flat_normals_stay_flat_and_emission_needs_strength() {
        let c = claudius_assets::Companion {
            size: 2,
            rgba: vec![[128, 128, 40, 255]; 4],
        };
        for s in [2usize, 4, 1] {
            for px in resample_normals(&c, s) {
                assert!((px[0] as i32 - 128).abs() <= 1 && (px[1] as i32 - 128).abs() <= 1);
                assert!(px[2] >= 254);
            }
        }
        let tex = |alpha: u8| Texture {
            size: 1,
            rgba: vec![[200, 100, 50, 255]],
            avg: [200, 100, 50],
            normal: None,
            spec: Some(claudius_assets::Companion {
                size: 1,
                rgba: vec![[0, 0, 0, alpha]],
            }),
            emissive: None,
        };
        assert!(
            emission_texels(&tex(255)).is_none(),
            "255 means no emission"
        );
        let (px, n) = emission_texels(&tex(127)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(px[0], [100, 50, 25]);
    }

    #[test]
    fn indexed_layers_reproduce_the_baked_texture() {
        // One plain block with a 2x2 texture, random rotation on, rendered both ways.
        let mut inp = ShadeInputs {
            relief: vec![0; PADDED * PADDED],
            biome: vec![0; PADDED * PADDED],
            cells: vec![[0; 4]; REGION * REGION],
            table: vec![[0; 4]],
            tex: vec![NO_TEXTURE; REGION * REGION],
            floor_tex: vec![NO_TEXTURE; REGION * REGION],
            tex_mul: vec![0xFF_FFFF; REGION * REGION],
            side_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_mul: vec![0xFF_FFFF; REGION * REGION],
            origin: [0, 0],
        };
        let cell = |x: usize, z: usize| z * REGION + x;
        let blocks: Vec<(usize, usize)> =
            (0..4).flat_map(|z| (0..4).map(move |x| (x, z))).collect();
        for &(x, z) in &blocks {
            let i = cell(x, z);
            inp.cells[i] = [0x808080, 0, KIND_PLAIN, 0];
            inp.tex[i] = 0;
            inp.tex_mul[i] = 0xFF_FFFF | TEX_ROTATE;
        }
        let tile = vec![[255u8, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
        let atlas = Atlas {
            scale: 2,
            tiles: vec![tile.clone()],
            normal: Vec::new(),
            emission: Vec::new(),
            material: Vec::new(),
            alpha: Vec::new(),
        };
        let baked = render_tile_textured(&inp, &atlas, 1, 0, 0).unwrap();
        let idx = indexed_layer("block_index", &inp).unwrap();
        let var = indexed_layer("variant", &inp).unwrap();
        let tnt = indexed_layer("tint", &inp).unwrap();
        // atlas image of the single texture, 2 px
        let info = AtlasInfo {
            cols: 1,
            rows: 1,
            tex_px: 2,
            count: 1,
            width: 2,
            height: 2,
        };
        let atlas_img: Vec<u8> = tile.iter().flatten().copied().collect();
        let mut seen_rotation = false;
        for &(x, z) in &blocks {
            let i = cell(x, z);
            let index = u16::from_be_bytes([idx.data[i * 2], idx.data[i * 2 + 1]]);
            let variant = var.data[i];
            seen_rotation |= variant != 0;
            let t = [tnt.data[i * 3], tnt.data[i * 3 + 1], tnt.data[i * 3 + 2]];
            for v in 0..2 {
                for u in 0..2 {
                    let want = reconstruct_albedo(&atlas_img, &info, index, variant, t, u, v);
                    let (px, pz) = (x * 2 + u, z * 2 + v);
                    let o = (pz * baked.width as usize + px) * 4;
                    assert_eq!(
                        &baked.data[o..o + 3],
                        &want,
                        "block ({x},{z}) texel ({u},{v})"
                    );
                }
            }
        }
        assert!(
            seen_rotation,
            "the test should cover at least one rotated block"
        );
    }

    #[test]
    fn water_cells_show_their_floor_and_carry_the_water_layer() {
        let mut inp = ShadeInputs {
            relief: vec![0; PADDED * PADDED],
            biome: vec![0; PADDED * PADDED],
            cells: vec![[0; 4]; REGION * REGION],
            table: vec![[0, 0, 0x2040A0, 0]],
            tex: vec![NO_TEXTURE; REGION * REGION],
            floor_tex: vec![NO_TEXTURE; REGION * REGION],
            tex_mul: vec![0xFF_FFFF; REGION * REGION],
            side_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_mul: vec![0xFF_FFFF; REGION * REGION],
            origin: [0, 0],
        };
        inp.cells[0] = [0x3F76E4, 0x808080, KIND_WATER, 4];
        inp.tex[0] = 1;
        inp.floor_tex[0] = 2;
        inp.cells[1] = [0x808080, 0, KIND_PLAIN, 0];
        let idx = indexed_layer("block_index", &inp).unwrap();
        assert_eq!(
            u16::from_be_bytes([idx.data[0], idx.data[1]]),
            2,
            "floor texture"
        );
        let tint = indexed_layer("tint", &inp).unwrap();
        assert_eq!(&tint.data[0..3], &[255, 255, 255]);
        let w = indexed_layer("water", &inp).unwrap();
        assert_eq!(&w.data[0..3], &[0x20, 0x40, 0xA0]);
        assert!(w.data[3] >= 89, "alpha at least 0.35");
        assert_eq!(&w.data[4..8], &[0, 0, 0, 0], "dry block has no water");
    }

    #[test]
    fn pbr_atlas_holds_the_textures_companions() {
        let dir = std::env::temp_dir().join("claudius_pbr_atlas_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = Texture {
            size: 1,
            rgba: vec![[10, 10, 10, 255]],
            avg: [10, 10, 10],
            normal: None,
            spec: Some(claudius_assets::Companion {
                size: 1,
                rgba: vec![[255, 230, 0, 255]],
            }),
            emissive: None,
        };
        let a = Atlas {
            scale: 1,
            tiles: Vec::new(),
            normal: Vec::new(),
            emission: Vec::new(),
            material: vec![material_texels(&t).map(|(px, n)| resample_rgb(&px, n, 1))],
            alpha: Vec::new(),
        };
        let info = AtlasInfo {
            cols: 1,
            rows: 1,
            tex_px: 1,
            count: 1,
            width: 1,
            height: 1,
        };
        write_grid(&dir.join("m.png"), &info, &a.material, [255, 0, 0]).unwrap();
        let img = std::fs::read(dir.join("m.png")).unwrap();
        assert!(img.starts_with(&[0x89, b'P', b'N', b'G']));
        assert_eq!(
            a.material[0].as_ref().unwrap()[0],
            [0, 255, 0],
            "smooth, metallic"
        );
    }

    #[test]
    fn java_random_matches_the_jdk() {
        // new Random(42): first nextInt() is -1170105035, so next(31) % 100 == 30 and % 10 == 0
        assert_eq!(java_next_int(42, 100), 30);
        assert_eq!(java_next_int(42, 10), 0);
        // power-of-two bounds take the high bits: (4 * 1562431130) >> 31 == 2
        assert_eq!(java_next_int(42, 4), 2);
        assert_eq!(game_seed(0, 0, 0), 0);
        let mut seen = [0u32; 4];
        for x in -20..20 {
            for z in -20..20 {
                seen[game_rotation(1, x, 70, z) as usize] += 1;
            }
        }
        assert!(seen.iter().all(|&n| n > 250), "{seen:?}");
        assert!((-20..20).all(|x| game_rotation(2, x, 70, 3).is_multiple_of(2)));
    }

    #[test]
    fn rotation_is_hashed_from_world_coordinates() {
        let mut inp = ShadeInputs {
            relief: Vec::new(),
            biome: Vec::new(),
            cells: Vec::new(),
            table: Vec::new(),
            tex: Vec::new(),
            floor_tex: Vec::new(),
            tex_mul: Vec::new(),
            side_tex: Vec::new(),
            overlay_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_mul: vec![0xFF_FFFF; REGION * REGION],
            origin: [-512 * 47, 512 * 2],
        };
        // the same world block gives the same rotation whichever region it is addressed from
        let a = world_rotation(&inp, 5, 9);
        assert_eq!(
            a,
            texture_rotation((-512i32 * 47 + 5) as u32, (512 * 2 + 9) as u32)
        );
        inp.origin = [-512 * 47 + 5, 512 * 2 + 9];
        assert_eq!(world_rotation(&inp, 0, 0), a);
        // different regions at the same local position do not repeat the pattern
        let mut pattern = |origin: [i32; 2]| {
            inp.origin = origin;
            (0..64)
                .map(|i| world_rotation(&inp, i % 8, i / 8))
                .collect::<Vec<_>>()
        };
        assert_ne!(pattern([0, 0]), pattern([512, 0]));
    }

    #[test]
    fn side_index_packs_slot_and_tint_flag() {
        let mut inp = ShadeInputs {
            relief: vec![0; PADDED * PADDED],
            biome: vec![0; PADDED * PADDED],
            cells: vec![[0; 4]; REGION * REGION],
            table: vec![[0; 4]],
            tex: vec![NO_TEXTURE; REGION * REGION],
            floor_tex: vec![NO_TEXTURE; REGION * REGION],
            tex_mul: vec![0xFF_FFFF; REGION * REGION],
            side_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_tex: vec![NO_TEXTURE; REGION * REGION],
            overlay_mul: vec![0xFF_FFFF; REGION * REGION],
            origin: [0, 0],
        };
        inp.cells[..3].fill([0x808080, 0, KIND_PLAIN, 0]);
        inp.side_tex[0] = 7;
        inp.side_tex[1] = 9 | SIDE_TINT;
        let s = indexed_layer("side_index", &inp).unwrap();
        let v = |i: usize| u16::from_be_bytes([s.data[i * 2], s.data[i * 2 + 1]]);
        assert_eq!(v(0), 7);
        assert_eq!(v(1), 0x8000 | 9);
        assert_eq!(v(2), NO_BLOCK_TEXTURE, "no side texture");
        assert_eq!(v(3), NO_BLOCK_TEXTURE, "no data");
    }

    #[test]
    fn roughness_and_metal_from_specular() {
        let tex = |r: u8, g: u8| Texture {
            size: 1,
            rgba: vec![[10, 10, 10, 255]],
            avg: [10, 10, 10],
            normal: None,
            spec: Some(claudius_assets::Companion {
                size: 1,
                rgba: vec![[r, g, 0, 255]],
            }),
            emissive: None,
        };
        assert_eq!(material_texels(&tex(0, 0)).unwrap().0[0], [255, 0, 0]);
        assert_eq!(material_texels(&tex(255, 230)).unwrap().0[0], [0, 255, 0]);
        let half = material_texels(&tex(128, 20)).unwrap().0[0];
        assert!(
            (half[0] as i32 - 64).abs() <= 2,
            "smoothness 0.5 -> roughness 0.25"
        );
    }

    #[test]
    fn height_encoding_roundtrips_every_block() {
        for (lo, hi) in [(-64, 320), (0, 256)] {
            for y in lo..=hi {
                assert_eq!(decode_height(encode_height(y, lo, hi), lo, hi), y);
            }
        }
        assert_eq!(encode_height(-64, -64, 320), 0);
        assert_eq!(encode_height(320, -64, 320), 65535);
    }

    #[test]
    fn file_names() {
        let t = Tile {
            width: 1,
            height: 1,
            tx: 2,
            tz: 3,
            data: vec![],
            opaque: true,
        };
        assert_eq!(tile_file_name(-1, 4, &t, 1), "r.-1.4.png");
        assert_eq!(tile_file_name(-1, 4, &t, 4), "r.-1.4.2.3.png");
    }
}
