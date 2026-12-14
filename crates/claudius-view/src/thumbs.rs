//! Small pictures of every single layer, for looking at layers over a whole map.
//!
//! One region and 16 layers ("slab") give one cache entry: 16 pictures of 64x64 px (8 blocks per
//! px). Its key is the content of the sections it can see, so a change at the surface leaves the
//! deep slabs alone, and unchanged regions are shared by all days.

use super::tiles::{Res, GHOST_DEPTH};
use claudius_assets::{BlockPalette, Kind, Tint};
use claudius_core::RegionPos;
use claudius_extract::{Class, Classifier};
use claudius_render::PaletteClassifier;
use claudius_store::{Cache, StoreSource};
use claudius_world::{ChunkColumn, ChunkSource};

/// Edge of a thumbnail in px; a region is 512 blocks, so 8 blocks per px.
pub const EDGE: usize = 64;
const PIXELS: usize = EDGE * EDGE;
const LAYERS: i32 = 16;

pub struct Thumbs<'a> {
    pub cache: &'a Cache,
    pub pal: &'a BlockPalette,
}

#[derive(Clone, Copy)]
pub struct Slabs<'a> {
    pub src: &'a StoreSource,
    pub dim: &'a str,
    pub ghost: bool,
}

impl Slabs<'_> {
    fn depth(&self) -> i32 {
        if self.ghost {
            GHOST_DEPTH
        } else {
            0
        }
    }
}

#[derive(Clone, Copy)]
struct Block {
    class: Class,
    color: [u8; 3],
    tint: Tint,
    water: bool,
}

impl Thumbs<'_> {
    /// Cache key of slab `s` (layers `16*s ..= 16*s+15`), `None` if the region is not there.
    fn key(&self, v: Slabs, r: RegionPos, s: i32) -> Res<Option<[u8; 32]>> {
        let window = v
            .src
            .window(s * LAYERS - v.depth(), s * LAYERS + LAYERS - 1);
        let Some(content) = window.key(v.dim, r)? else {
            return Ok(None);
        };
        let mut h = blake3::Hasher::new();
        h.update(b"slab1");
        h.update(&self.pal.fingerprint().to_le_bytes());
        h.update(&s.to_le_bytes());
        h.update(&[u8::from(v.ghost)]);
        h.update(&content);
        Ok(Some(*h.finalize().as_bytes()))
    }

    /// The 64x64 RGBA picture of layer `y` of a region, `None` if there is nothing to see.
    pub fn layer(&self, v: Slabs, r: RegionPos, y: i32) -> Res<Option<Vec<u8>>> {
        let s = y.div_euclid(LAYERS);
        let Some(key) = self.key(v, r, s)? else {
            return Ok(None);
        };
        let blob = match self.cache.get(&key)? {
            Some(b) => b,
            None => {
                let b = self.draw(v, r, s, s)?.remove(0);
                self.cache.put(&key, &b)?;
                b
            }
        };
        unpack(&blob, y.rem_euclid(LAYERS) as usize)
    }

    /// Draw every missing slab of `first..=last` in one pass over the region. Returns how many
    /// were drawn.
    pub fn fill(&self, v: Slabs, r: RegionPos, first: i32, last: i32) -> Res<u32> {
        let mut missing = Vec::new();
        for s in first..=last {
            if let Some(key) = self.key(v, r, s)? {
                if !self.cache.contains(&key)? {
                    missing.push((s, key));
                }
            }
        }
        let (Some(&(from, _)), Some(&(to, _))) = (missing.first(), missing.last()) else {
            return Ok(0);
        };
        let blobs = self.draw(v, r, from, to)?;
        for &(s, key) in &missing {
            self.cache.put(&key, &blobs[(s - from) as usize])?;
        }
        Ok(missing.len() as u32)
    }

    /// The packed slabs `first..=last` of a region.
    fn draw(&self, v: Slabs, r: RegionPos, first: i32, last: i32) -> Res<Vec<Vec<u8>>> {
        let (y0, y1) = (first * LAYERS, last * LAYERS + LAYERS - 1);
        let layers = (y1 - y0 + 1) as usize;
        // Per layer and px: sums of red, green, blue and the number of columns.
        let mut sums = vec![[0u16; 4]; layers * PIXELS];
        let window = v.src.window(y0 - v.depth(), y1);
        window.for_each_chunk(v.dim, r, &mut |c| self.chunk(v, &c, y0, y1, &mut sums))?;
        (0..(last - first + 1) as usize)
            .map(|i| pack(&sums[i * LAYERS as usize * PIXELS..][..LAYERS as usize * PIXELS]))
            .collect()
    }

    fn chunk(&self, v: Slabs, c: &ChunkColumn, y0: i32, y1: i32, sums: &mut [[u16; 4]]) {
        let cls = PaletteClassifier(self.pal);
        let low = (y0 - v.depth()).div_euclid(16);
        let high = y1.div_euclid(16);
        let mut sections: Vec<Option<(usize, Vec<Block>)>> = (low..=high).map(|_| None).collect();
        let biomes: Vec<Vec<[[u8; 3]; 3]>> = c
            .sections
            .iter()
            .map(|s| {
                s.biomes
                    .palette
                    .iter()
                    .map(|b| {
                        let c = self.pal.biome_colors(self.pal.biome_id(b));
                        [c.grass, c.foliage, c.water]
                    })
                    .collect()
            })
            .collect();
        for (i, s) in c.sections.iter().enumerate() {
            let sy = i32::from(s.y);
            if !(low..=high).contains(&sy) {
                continue;
            }
            let blocks = s
                .blocks
                .palette
                .iter()
                .map(|b| {
                    let key = self.pal.state_key(&b.name, &b.properties);
                    let info = self.pal.info(&key);
                    Block {
                        class: cls.classify(&key),
                        color: info.color,
                        tint: info.tint,
                        water: info.kind == Kind::Water,
                    }
                })
                .collect();
            sections[(sy - low) as usize] = Some((i, blocks));
        }
        let ox = c.x.rem_euclid(32) as usize * 16;
        let oz = c.z.rem_euclid(32) as usize * 16;
        for z in 0..16 {
            for x in 0..16 {
                let px = (oz + z) / 8 * EDGE + (ox + x) / 8;
                // The last solid block and the water on top of it: (y, colour).
                let mut solid: Option<(i32, [f32; 3])> = None;
                let mut liquid: Option<(i32, [f32; 3])> = None;
                for y in low * 16..=y1 {
                    if let Some((i, blocks)) = &sections[(y.div_euclid(16) - low) as usize] {
                        let s = &c.sections[*i];
                        let ly = y.rem_euclid(16) as usize;
                        let cell = (ly * 16 + z) * 16 + x;
                        let at = s.blocks.indices().map_or(0, |v| v[cell] as usize);
                        let b = blocks[at.min(blocks.len() - 1)];
                        if b.class != Class::Skip {
                            let cell = ((ly >> 2) * 4 + (z >> 2)) * 4 + (x >> 2);
                            let at = s.biomes.indices().map_or(0, |v| v[cell] as usize);
                            let biome = biomes[*i][at.min(biomes[*i].len() - 1)];
                            let tint = if b.water {
                                Some(biome[2])
                            } else {
                                match b.tint {
                                    Tint::Grass => Some(biome[0]),
                                    Tint::Foliage => Some(biome[1]),
                                    Tint::None => None,
                                }
                            };
                            let color = match tint {
                                // Water: the biome colour is the colour; the floor shows through.
                                Some(t) if b.water => t.map(f32::from),
                                Some(t) => std::array::from_fn(|k| {
                                    f32::from(b.color[k]) * f32::from(t[k]) / 255.0
                                }),
                                None => b.color.map(f32::from),
                            };
                            if b.class == Class::Liquid {
                                liquid = Some((y, color));
                            } else {
                                solid = Some((y, color));
                                liquid = None;
                            }
                        }
                    }
                    if y < y0 {
                        continue;
                    }
                    let seen = match (solid, liquid) {
                        (Some((sy, floor)), Some((ly, water))) => {
                            let a = (1.0 - (-(ly - sy) as f32 / 6.0).exp()).max(0.35);
                            Some((
                                ly,
                                std::array::from_fn(|k| floor[k] * (1.0 - a) + water[k] * a),
                            ))
                        }
                        (Some(s), None) => Some(s),
                        (None, l) => l,
                    };
                    let Some((top, color)) = seen else { continue };
                    let depth = y - top;
                    if depth > v.depth() {
                        continue;
                    }
                    let f = if depth == 0 {
                        1.0
                    } else {
                        0.55 - 0.35 * (depth as f32 / GHOST_DEPTH as f32)
                    };
                    let sum = &mut sums[(y - y0) as usize * PIXELS + px];
                    for k in 0..3 {
                        sum[k] += (color[k] * f) as u16;
                    }
                    sum[3] += 1;
                }
            }
        }
    }
}

/// 16 layers: 16 lengths (u32), then each picture zstd compressed (length 0 = empty).
fn pack(sums: &[[u16; 4]]) -> Res<Vec<u8>> {
    let mut head = Vec::with_capacity(LAYERS as usize * 4);
    let mut body = Vec::new();
    let mut rgba = vec![0u8; PIXELS * 4];
    for layer in sums.as_chunks::<PIXELS>().0 {
        let mut any = false;
        for (px, s) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(layer) {
            let n = s[3];
            *px = if n == 0 {
                [0; 4]
            } else {
                any = true;
                let c = |k: usize| (s[k] / n).min(255) as u8;
                [c(0), c(1), c(2), (u32::from(n) * 255 / 64) as u8]
            };
        }
        let data = if any {
            zstd::bulk::compress(&rgba, 3)?
        } else {
            Vec::new()
        };
        head.extend((data.len() as u32).to_le_bytes());
        body.extend(data);
    }
    head.extend(body);
    Ok(head)
}

fn unpack(blob: &[u8], layer: usize) -> Res<Option<Vec<u8>>> {
    let head = LAYERS as usize * 4;
    let len = |i: usize| -> Res<usize> {
        let b = blob.get(i * 4..i * 4 + 4).ok_or("damaged thumbnail")?;
        Ok(u32::from_le_bytes(b.try_into()?) as usize)
    };
    let mut at = head;
    for i in 0..layer {
        at += len(i)?;
    }
    let n = len(layer)?;
    if n == 0 {
        return Ok(None);
    }
    let data = blob.get(at..at + n).ok_or("damaged thumbnail")?;
    Ok(Some(zstd::bulk::decompress(data, PIXELS * 4)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slab_keeps_its_layers_apart() {
        let mut sums = vec![[0u16; 4]; LAYERS as usize * PIXELS];
        sums[3 * PIXELS + 5] = [640, 1280, 1920, 64];
        let blob = pack(&sums).unwrap();
        assert!(unpack(&blob, 2).unwrap().is_none());
        let px = unpack(&blob, 3).unwrap().unwrap();
        assert_eq!(&px[20..24], &[10, 20, 30, 255]);
        assert!(unpack(&blob, 15).unwrap().is_none());
    }
}
