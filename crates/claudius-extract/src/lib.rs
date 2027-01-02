//! Top-down extraction (DESIGN.md 5.2, M1 subset).
//!
//! For every (x, z) column of a region, find the visible surface: the first block that
//! is not skipped when looking down, and, if that is liquid, the solid floor below it.
//! Everything after this stage works on the `Gbuffer` only and knows nothing about NBT.

use claudius_core::{Error, RegionPos, Result};
use claudius_world::{BlockState, ChunkColumn, ChunkSource, Paletted};
use std::collections::HashMap;

pub const REGION_BLOCKS: usize = 512;
const CELLS: usize = REGION_BLOCKS * REGION_BLOCKS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Looked through (air, plants, ...).
    Skip,
    /// Ends the ray.
    Solid,
    /// Water: recorded as the surface, the ray continues to the floor.
    Liquid,
}

/// Decides what a block means for the map. Implemented on top of the asset palette,
/// so this crate needs no block names.
pub trait Classifier: Sync {
    fn classify(&self, block: &str) -> Class;

    /// The name a block state is remembered by in the G-buffer. Blocks whose look depends on
    /// their properties (a piston's `facing`, a rail's `shape`) keep the properties that matter,
    /// e.g. `minecraft:piston[extended=false,facing=up]`; `classify` gets this key.
    fn state_key<'a>(
        &self,
        name: &'a str,
        _props: &[(String, String)],
    ) -> std::borrow::Cow<'a, str> {
        std::borrow::Cow::Borrowed(name)
    }

    /// Whether a skipped block is a flat decal that lies on the surface below it.
    fn overlay(&self, _key: &str) -> bool {
        false
    }

    /// Whether a solid block is flat with holes (a rail), so that the block below it matters.
    fn holey(&self, _key: &str) -> bool {
        false
    }

    /// Whether a decal may hang above the surface instead of lying on it (a wall sign): it is
    /// then still seen from above.
    fn hangs(&self, _key: &str) -> bool {
        false
    }

    /// Stable global id of a biome name (0 = unknown). Ids are stored in the G-buffer, so
    /// neighbouring regions agree on them.
    fn biome_id(&self, _biome: &str) -> u16 {
        0
    }
}

/// Bump when extraction output changes meaning; invalidates on-disk caches.
pub const EXTRACT_VERSION: u64 = 6;

pub mod cache;
pub mod slice;

/// One region, one cell per block column, row-major (`z * 512 + x`, region-local).
pub struct Gbuffer {
    pub region: RegionPos,
    /// Interned block names; index 0 is "no data".
    pub names: Vec<String>,
    /// Visible block (the liquid if there is one). 0 = column has no data.
    pub block: Vec<u16>,
    /// Block under the liquid (equals `block` where there is no liquid).
    pub floor_block: Vec<u16>,
    /// Y of the visible surface (top of the liquid, or of the solid block).
    pub height: Vec<i16>,
    /// Y of the solid ground (equals `height` where there is no liquid).
    pub floor_height: Vec<i16>,
    /// Liquid blocks between surface and floor.
    pub water_depth: Vec<u8>,
    /// Biome id (see [`Classifier::biome_id`]) at the visible surface.
    pub biome: Vec<u16>,
    /// Sky light (0..15) of the block just above the visible surface.
    pub sky_light: Vec<u8>,
    /// Block light (0..15) of the block just above the visible surface.
    pub block_light: Vec<u8>,
    /// A flat block lying on the visible surface (rails, redstone wire), which the map looks
    /// through but a textured map draws over the ground. 0 = none.
    pub overlay: Vec<u16>,
    /// Under a flat block with holes (a rail, a pressure plate) as the visible block: the block
    /// below it, which shows through the holes in a textured map. 0 = none.
    pub under: Vec<u16>,
    /// When `under` is a liquid (a fence standing in water): the floor below the liquid and
    /// the liquid's depth. 0 otherwise.
    pub wet_floor: Vec<u16>,
    pub wet_depth: Vec<u8>,
    /// Chunks that were decoded / failed to decode.
    pub chunks: u32,
    /// Chunks present in the file, whether or not fully generated.
    pub seen: u32,
    pub errors: u32,
}

impl Gbuffer {
    pub(crate) fn new(region: RegionPos) -> Self {
        Self {
            region,
            names: vec![String::new()],
            block: vec![0; CELLS],
            floor_block: vec![0; CELLS],
            height: vec![0; CELLS],
            floor_height: vec![0; CELLS],
            water_depth: vec![0; CELLS],
            biome: vec![0; CELLS],
            sky_light: vec![0; CELLS],
            block_light: vec![0; CELLS],
            overlay: vec![0; CELLS],
            under: vec![0; CELLS],
            wet_floor: vec![0; CELLS],
            wet_depth: vec![0; CELLS],
            chunks: 0,
            seen: 0,
            errors: 0,
        }
    }

    pub fn name(&self, id: u16) -> &str {
        &self.names[id as usize]
    }

    /// Number of columns that have data.
    pub fn covered(&self) -> usize {
        self.block.iter().filter(|&&b| b != 0).count()
    }
}

/// Block name -> (class, interned id), valid for one region.
struct Interner {
    map: HashMap<String, (Class, u16)>,
    /// Ids of decal blocks (0 = not a decal), by key.
    overlays: HashMap<String, u16>,
    names: Vec<String>,
}

impl Interner {
    fn new() -> Self {
        Interner {
            map: HashMap::new(),
            overlays: HashMap::new(),
            names: vec![String::new()],
        }
    }

    fn get(&mut self, block: &BlockState, cls: &dyn Classifier) -> (Class, u16) {
        let key = cls.state_key(&block.name, &block.properties);
        if let Some(&v) = self.map.get(key.as_ref()) {
            return v;
        }
        let class = cls.classify(&key);
        let id = if class == Class::Skip {
            0
        } else {
            // u16 holds 65k distinct names; a world has a few thousand at most.
            self.names.push(key.to_string());
            (self.names.len() - 1) as u16
        };
        self.map.insert(key.into_owned(), (class, id));
        (class, id)
    }

    /// Id of a skipped block that is a decal (see [`Gbuffer::overlay`]), else 0.
    fn overlay_id(&mut self, block: &BlockState, cls: &dyn Classifier) -> u16 {
        let key = cls.state_key(&block.name, &block.properties);
        if let Some(&id) = self.overlays.get(key.as_ref()) {
            return id;
        }
        let id = if cls.overlay(&key) || cls.holey(&key) {
            self.names.push(key.to_string());
            (self.names.len() - 1) as u16
        } else {
            0
        };
        self.overlays.insert(key.into_owned(), id);
        id
    }
}

struct SectionView<'a> {
    /// Block Y of the section's lowest layer.
    base_y: i32,
    blocks: &'a Paletted<BlockState>,
    biomes: &'a Paletted<String>,
    class: Vec<Class>,
    id: Vec<u16>,
    /// Per palette entry: the decal id of a skipped decal block, else 0.
    overlay: Vec<u16>,
    /// Per palette entry: a solid block that is flat with holes.
    holey: Vec<bool>,
    /// Holey blocks that are a full cube with gaps (leaves): they stay the ground below a fence.
    leafy: Vec<bool>,
    /// Decals that may hang above the surface.
    hangs: Vec<bool>,
    biome_id: Vec<u16>,
    block_light: Option<&'a Vec<u8>>,
    sky_light: Option<&'a Vec<u8>>,
}

fn nibble(a: Option<&Vec<u8>>, i: usize) -> u8 {
    a.map_or(0, |a| (a[i >> 1] >> ((i & 1) * 4)) & 15)
}

/// (sky, block) light at block (x, y, z) of the chunk. Above the highest section the sky is open.
fn light_at(views: &[SectionView], x: usize, y: i32, z: usize) -> (u8, u8) {
    let base = y.div_euclid(16) * 16;
    match views.iter().find(|v| v.base_y == base) {
        Some(v) => {
            let i = (((y - base) as usize) * 16 + z) * 16 + x;
            (nibble(v.sky_light, i), nibble(v.block_light, i))
        }
        None if views.iter().all(|v| v.base_y < base) => (15, 0),
        None => (0, 0),
    }
}

impl SectionView<'_> {
    #[inline]
    fn palette_index(&self, cell: usize) -> usize {
        let i = self.blocks.indices().map_or(0, |v| v[cell] as usize);
        i.min(self.class.len() - 1)
    }

    /// Biome id at local block (x, ly, z): biomes are stored in 4x4x4 cells.
    fn biome_at(&self, x: usize, ly: usize, z: usize) -> u16 {
        let cell = ((ly >> 2) * 4 + (z >> 2)) * 4 + (x >> 2);
        let i = self.biomes.indices().map_or(0, |v| v[cell] as usize);
        self.biome_id
            .get(i)
            .or_else(|| self.biome_id.last())
            .copied()
            .unwrap_or(0)
    }
}

/// Extraction settings that change what ends up in the G-buffer.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExtractOptions {
    /// Ignore everything above this block Y (looks below the Nether roof, or into a cave).
    pub max_y: Option<i32>,
    /// Ignore everything below this block Y (a single layer, or a range of layers).
    pub min_y: Option<i32>,
}

/// Extract one region. Chunks that are not fully generated are ignored.
pub fn extract_region(
    src: &dyn ChunkSource,
    dimension: &str,
    region: RegionPos,
    cls: &dyn Classifier,
) -> Result<Gbuffer> {
    extract_region_with(src, dimension, region, cls, ExtractOptions::default())
}

/// [`extract_region`] with options.
pub fn extract_region_with(
    src: &dyn ChunkSource,
    dimension: &str,
    region: RegionPos,
    cls: &dyn Classifier,
    opts: ExtractOptions,
) -> Result<Gbuffer> {
    let mut g = Gbuffer::new(region);
    let mut interner = Interner::new();
    let mut decoded = 0;
    let mut seen = 0;
    let errors = src.for_each_chunk_from_top(dimension, region, &mut |chunk, last| {
        let ground = if chunk.is_full() {
            extract_chunk(&mut g, &mut interner, chunk, cls, opts)
        } else {
            None
        };
        // Columns that reach below the sections at hand are drawn again with more of them.
        if ground == Some(false) && !last {
            return false;
        }
        seen += 1;
        decoded += u32::from(ground.is_some());
        true
    })?;
    g.chunks = decoded;
    g.seen = seen;
    g.errors = errors;
    g.names = interner.names;
    if g.names.len() > u16::MAX as usize {
        return Err(Error::Unsupported(
            "more than 65535 block names in a region".into(),
        ));
    }
    Ok(g)
}

/// Write one chunk's 16x16 columns into the region buffer. `None` if it does not belong here,
/// else whether every column ended on solid ground, so that deeper sections change nothing.
///
/// Calling it again with more sections below the same ones gives the result of a single call
/// with all of them: a column that did not end yet is written anew.
fn extract_chunk(
    g: &mut Gbuffer,
    interner: &mut Interner,
    chunk: &ChunkColumn,
    cls: &dyn Classifier,
    opts: ExtractOptions,
) -> Option<bool> {
    if chunk.x.div_euclid(32) != g.region.x || chunk.z.div_euclid(32) != g.region.z {
        return None;
    }
    let mut ended = 0;
    let ox = chunk.x.rem_euclid(32) as usize * 16;
    let oz = chunk.z.rem_euclid(32) as usize * 16;

    let mut views: Vec<SectionView> = chunk
        .sections
        .iter()
        .map(|s| {
            let mut class = Vec::with_capacity(s.blocks.palette.len());
            let mut id = Vec::with_capacity(s.blocks.palette.len());
            let mut overlay = Vec::with_capacity(s.blocks.palette.len());
            let mut holey = Vec::with_capacity(s.blocks.palette.len());
            let mut leafy = Vec::with_capacity(s.blocks.palette.len());
            let mut hangs = Vec::with_capacity(s.blocks.palette.len());
            for b in &s.blocks.palette {
                let (c, i) = interner.get(b, cls);
                class.push(c);
                id.push(i);
                let is_holey =
                    c == Class::Solid && cls.holey(&cls.state_key(&b.name, &b.properties));
                holey.push(is_holey);
                leafy.push(b.name.contains("leaves"));
                hangs.push(c == Class::Skip && cls.hangs(&cls.state_key(&b.name, &b.properties)));
                // a skipped decal, or a holey block that may end up as a decal over water
                overlay.push(if c == Class::Skip || is_holey {
                    interner.overlay_id(b, cls)
                } else {
                    0
                });
            }
            let biome_id = s.biomes.palette.iter().map(|b| cls.biome_id(b)).collect();
            SectionView {
                base_y: s.y as i32 * 16,
                blocks: &s.blocks,
                biomes: &s.biomes,
                class,
                id,
                overlay,
                holey,
                leafy,
                hangs,
                biome_id,
                block_light: s.block_light.as_ref(),
                sky_light: s.sky_light.as_ref(),
            }
        })
        .filter(|v| !v.class.is_empty())
        .collect();
    views.sort_by_key(|a| std::cmp::Reverse(a.base_y)); // top first
    let mut lowest = views.last().map_or(0, |v| v.base_y);
    if let Some(m) = opts.min_y {
        lowest = lowest.max(m);
    }

    for z in 0..16 {
        for x in 0..16 {
            let out = (oz + z) * REGION_BLOCKS + ox + x;
            let mut liquid: Option<(u16, i32)> = None;
            let mut solid: Option<(u16, i32)> = None;
            // A decal (rail, wire) seen above the surface: (id, y).
            let mut decal: Option<(u16, i32, bool)> = None;
            // The visible block is flat with holes: keep looking for the ground below it.
            let mut ground: Option<(u16, i32)> = None;
            // A liquid the holey block stands in: (id, y of its surface).
            let mut wet: Option<(u16, i32)> = None;
            let mut holey_top = false;
            // Biome of the visible surface: first non-skipped block found.
            let mut biome: Option<u16> = None;
            'down: for v in &views {
                if v.blocks.is_uniform() && v.class[0] == Class::Skip {
                    continue; // all air
                }
                let top = opts.max_y.map_or(15, |m| (m - v.base_y).min(15));
                let bottom = opts.min_y.map_or(0, |m| (m - v.base_y).max(0));
                if top < bottom {
                    continue; // section entirely outside the window
                }
                for ly in (bottom as usize..=top as usize).rev() {
                    let pi = v.palette_index((ly * 16 + z) * 16 + x);
                    match v.class[pi] {
                        Class::Skip => {
                            if holey_top {
                                continue;
                            }
                            // the lowest one wins: it is the one that lies on the surface
                            // (a hanging one, glass or a wall sign, stays on top)
                            if liquid.is_none()
                                && v.overlay[pi] != 0
                                && !matches!(decal, Some((_, _, true)))
                            {
                                decal = Some((v.overlay[pi], v.base_y + ly as i32, v.hangs[pi]));
                            }
                        }
                        Class::Liquid => {
                            if holey_top {
                                // it stands in water: remember it, the floor is further down
                                wet.get_or_insert((v.id[pi], v.base_y + ly as i32));
                                continue;
                            }
                            if liquid.is_none() {
                                liquid = Some((v.id[pi], v.base_y + ly as i32));
                                biome.get_or_insert_with(|| v.biome_at(x, ly, z));
                            }
                        }
                        Class::Solid => {
                            if holey_top {
                                // a fence on a fence: look through to what is really below
                                if v.holey[pi] && !v.leafy[pi] {
                                    continue;
                                }
                                ground = Some((v.id[pi], v.base_y + ly as i32));
                                ended += 1;
                                break 'down;
                            }
                            solid = Some((v.id[pi], v.base_y + ly as i32));
                            biome.get_or_insert_with(|| v.biome_at(x, ly, z));
                            if v.holey[pi] && liquid.is_none() {
                                holey_top = true;
                            } else {
                                ended += 1;
                                break 'down;
                            }
                        }
                    }
                }
            }
            g.biome[out] = biome.unwrap_or(0);
            match (solid, liquid) {
                (Some((sid, sy)), None) => {
                    if let Some((did, dy, hangs)) = decal {
                        // only a decal that lies right on the surface block (or is meant to hang)
                        if dy == sy + 1 || hangs {
                            g.overlay[out] = did;
                        }
                    }
                    g.block[out] = sid;
                    g.floor_block[out] = sid;
                    g.height[out] = sy as i16;
                    g.floor_height[out] = sy as i16;
                    g.water_depth[out] = 0;
                    if let Some((gid, gy)) = ground {
                        // shading follows the ground, not the small block on it (the flat style
                        // never looks at the floor of a dry cell)
                        g.floor_height[out] = gy as i16;
                        match wet {
                            Some((wid, wy)) => {
                                g.under[out] = wid;
                                g.wet_floor[out] = gid;
                                g.wet_depth[out] = (wy - gy).clamp(0, 255) as u8;
                            }
                            None => g.under[out] = gid,
                        }
                    }
                }
                (Some((sid, sy)), Some((lid, ly))) => {
                    if let Some((did, dy, hangs)) = decal {
                        if dy == ly + 1 || hangs {
                            g.overlay[out] = did;
                        }
                    }
                    g.block[out] = lid;
                    g.floor_block[out] = sid;
                    g.height[out] = ly as i16;
                    g.floor_height[out] = sy as i16;
                    g.water_depth[out] = (ly - sy).clamp(0, 255) as u8;
                }
                (None, Some((lid, ly))) => {
                    // Liquid over nothing (void): treat the bottom of the world as floor.
                    g.block[out] = lid;
                    g.floor_block[out] = lid;
                    g.height[out] = ly as i16;
                    g.floor_height[out] = lowest as i16;
                    g.water_depth[out] = (ly - lowest).clamp(0, 255) as u8;
                }
                (None, None) => {} // stays "no data" (column is all air)
            }
            if let Some((_, sy)) = liquid.or(solid) {
                let (sky, block) = light_at(&views, x, sy + 1, z);
                g.sky_light[out] = sky;
                g.block_light[out] = block;
            }
        }
    }
    Some(ended == 256)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ByName;
    impl Classifier for ByName {
        fn classify(&self, b: &str) -> Class {
            match b {
                "minecraft:air"
                | "minecraft:grass"
                | "minecraft:redstone_wire"
                | "minecraft:wall_sign"
                | "minecraft:glass" => Class::Skip,
                "minecraft:water" => Class::Liquid,
                _ => Class::Solid,
            }
        }

        fn overlay(&self, b: &str) -> bool {
            matches!(
                b,
                "minecraft:redstone_wire" | "minecraft:wall_sign" | "minecraft:glass"
            )
        }

        fn hangs(&self, b: &str) -> bool {
            matches!(b, "minecraft:wall_sign" | "minecraft:glass")
        }

        fn holey(&self, b: &str) -> bool {
            matches!(b, "minecraft:rail" | "minecraft:oak_leaves")
        }

        fn state_key<'a>(
            &self,
            name: &'a str,
            props: &[(String, String)],
        ) -> std::borrow::Cow<'a, str> {
            // only the facing of a piston matters
            match (name, props.iter().find(|(k, _)| k == "facing")) {
                ("minecraft:piston", Some((_, v))) => format!("{name}[facing={v}]").into(),
                _ => name.into(),
            }
        }
    }

    fn bs(n: &str) -> BlockState {
        BlockState {
            name: n.to_string(),
            properties: vec![],
        }
    }

    fn section(y: i8, palette: &[&str], layers: &[(usize, usize)]) -> claudius_world::Section {
        // layers: (local y, palette index) filled for the whole 16x16 layer.
        let mut idx = vec![0u16; 4096];
        for &(ly, p) in layers {
            for i in 0..256 {
                idx[ly * 256 + i] = p as u16;
            }
        }
        claudius_world::Section {
            y,
            blocks: Paletted::new(palette.iter().map(|n| bs(n)).collect(), Some(idx)),
            biomes: Paletted::new(vec!["minecraft:plains".to_string()], None),
            block_light: None,
            sky_light: None,
        }
    }

    fn chunk(sections: Vec<claudius_world::Section>) -> ChunkColumn {
        ChunkColumn {
            data_version: 4790,
            status: "minecraft:full".into(),
            x: -1,
            z: 33,
            y_pos: None,
            sections,
        }
    }

    fn run(c: &ChunkColumn) -> Gbuffer {
        run_max(c, None)
    }

    fn run_max(c: &ChunkColumn, max_y: Option<i32>) -> Gbuffer {
        let mut g = Gbuffer::new(RegionPos { x: -1, z: 1 });
        let mut i = Interner::new();
        assert!(extract_chunk(
            &mut g,
            &mut i,
            c,
            &ByName,
            ExtractOptions { max_y, min_y: None }
        )
        .is_some());
        g.names = i.names;
        g
    }

    #[test]
    fn reading_from_the_top_gives_the_same_as_reading_everything() {
        let names = [
            "minecraft:air",
            "minecraft:stone",
            "minecraft:water",
            "minecraft:rail",
            "minecraft:redstone_wire",
            "minecraft:glass",
        ];
        // Each cell of the chunk picks its own block, mostly air, so that columns end in
        // different sections, some of them nowhere.
        let whole: Vec<_> = (0..6i8)
            .map(|y| {
                let mut s = section(y, &names, &[]);
                let cells = (0..4096u32)
                    .map(|i| {
                        let r = (i + 4096 * y as u32 + 1).wrapping_mul(2_654_435_761) >> 16;
                        if r.is_multiple_of(23) {
                            (r / 23 % 6) as u16
                        } else {
                            0
                        }
                    })
                    .collect();
                s.blocks = Paletted::new(s.blocks.palette, Some(cells));
                s
            })
            .collect();
        let all = chunk(whole);
        let want = run(&all);
        for upper in 1..6 {
            let mut g = Gbuffer::new(RegionPos { x: -1, z: 1 });
            let mut names = Interner::new();
            let mut part = chunk(Vec::new());
            let opts = ExtractOptions::default();
            for s in all.sections.iter().rev().take(upper) {
                part.sections.push(claudius_world::Section {
                    y: s.y,
                    blocks: Paletted::new(s.blocks.palette.clone(), s.blocks.indices().cloned()),
                    biomes: Paletted::new(s.biomes.palette.clone(), None),
                    block_light: None,
                    sky_light: None,
                });
            }
            assert!(extract_chunk(&mut g, &mut names, &part, &ByName, opts).is_some());
            assert!(extract_chunk(&mut g, &mut names, &all, &ByName, opts).is_some());
            g.names = names.names;
            let named = |g: &Gbuffer, ids: &[u16]| -> Vec<String> {
                ids.iter().map(|&i| g.name(i).to_string()).collect()
            };
            assert_eq!(named(&g, &g.block), named(&want, &want.block));
            assert_eq!(named(&g, &g.floor_block), named(&want, &want.floor_block));
            assert_eq!(named(&g, &g.overlay), named(&want, &want.overlay));
            assert_eq!(named(&g, &g.under), named(&want, &want.under));
            assert_eq!(named(&g, &g.wet_floor), named(&want, &want.wet_floor));
            assert_eq!(g.height, want.height);
            assert_eq!(g.floor_height, want.floor_height);
            assert_eq!(g.water_depth, want.water_depth);
            assert_eq!(g.wet_depth, want.wet_depth);
            assert_eq!(g.biome, want.biome);
            assert_eq!(g.sky_light, want.sky_light);
        }
    }

    #[test]
    fn a_chunk_is_finished_only_when_every_column_has_ground() {
        let finished = |palette: &[&str], layers: &[(usize, usize)]| {
            let mut g = Gbuffer::new(RegionPos { x: -1, z: 1 });
            let c = chunk(vec![section(0, palette, layers)]);
            extract_chunk(
                &mut g,
                &mut Interner::new(),
                &c,
                &ByName,
                ExtractOptions::default(),
            )
        };
        let names = [
            "minecraft:air",
            "minecraft:stone",
            "minecraft:water",
            "minecraft:rail",
        ];
        assert_eq!(finished(&names, &[(3, 1)]), Some(true));
        assert_eq!(finished(&names, &[]), Some(false), "nothing but air");
        assert_eq!(finished(&names, &[(3, 2)]), Some(false), "no sea floor yet");
        assert_eq!(
            finished(&names, &[(3, 3)]),
            Some(false),
            "no ground below the rail yet"
        );
        assert_eq!(finished(&names, &[(3, 3), (1, 1)]), Some(true));
    }

    #[test]
    fn a_window_sees_only_its_own_layers() {
        let s0 = section(0, &["minecraft:air", "minecraft:stone"], &[(2, 1), (9, 1)]);
        let c = chunk(vec![s0]);
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        let layer = |lo, hi| {
            let mut g = Gbuffer::new(RegionPos { x: -1, z: 1 });
            let mut names = Interner::new();
            let opts = ExtractOptions {
                min_y: Some(lo),
                max_y: Some(hi),
            };
            extract_chunk(&mut g, &mut names, &c, &ByName, opts);
            (g.block[i] != 0).then_some(g.height[i])
        };
        assert_eq!(layer(9, 9), Some(9));
        assert_eq!(layer(3, 8), None, "nothing between the two floors");
        assert_eq!(layer(0, 8), Some(2));
    }

    #[test]
    fn a_decal_on_the_surface_is_recorded_beside_the_ground() {
        // stone up to layer 4, redstone wire on it at layer 5
        let s0 = section(
            0,
            &[
                "minecraft:air",
                "minecraft:stone",
                "minecraft:redstone_wire",
            ],
            &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (5, 2)],
        );
        let g = run(&chunk(vec![s0]));
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!(g.name(g.block[i]), "minecraft:stone");
        assert_eq!(g.height[i], 4, "the wire is not the surface");
        assert_eq!(g.name(g.overlay[i]), "minecraft:redstone_wire");
        assert_eq!(g.under[i], 0);
    }

    #[test]
    fn a_wall_sign_high_above_the_ground_is_still_seen_from_above() {
        let s0 = section(
            0,
            &["minecraft:air", "minecraft:stone", "minecraft:wall_sign"],
            &[(0, 1), (1, 1), (2, 1), (5, 2)],
        );
        let g = run(&chunk(vec![s0]));
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!(g.name(g.overlay[i]), "minecraft:wall_sign");
        assert_eq!(g.height[i], 2);
    }

    #[test]
    fn a_glass_roof_is_seen_above_the_floor_and_a_rail_in_water_keeps_the_water() {
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        let s0 = section(
            0,
            &["minecraft:air", "minecraft:stone", "minecraft:glass"],
            &[(0, 1), (1, 1), (8, 2)],
        );
        let g = run(&chunk(vec![s0]));
        assert_eq!(g.height[i], 1);
        assert_eq!(g.name(g.overlay[i]), "minecraft:glass");
        // a rail (holey) standing in water
        let s1 = section(
            0,
            &[
                "minecraft:air",
                "minecraft:stone",
                "minecraft:water",
                "minecraft:rail",
            ],
            &[(0, 1), (1, 2), (2, 2), (3, 3)],
        );
        let g = run(&chunk(vec![s1]));
        // the map of the flat style still sees the rail; a textured one the water below it
        assert_eq!(g.name(g.block[i]), "minecraft:rail");
        assert_eq!(g.name(g.under[i]), "minecraft:water");
        assert_eq!(g.name(g.wet_floor[i]), "minecraft:stone");
        assert_eq!(g.wet_depth[i], 2);
    }

    #[test]
    fn a_decal_that_floats_is_not_a_decal() {
        // an air gap between the wire (layer 6) and the ground (layer 4)
        let s0 = section(
            0,
            &[
                "minecraft:air",
                "minecraft:stone",
                "minecraft:redstone_wire",
            ],
            &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1), (6, 2)],
        );
        let g = run(&chunk(vec![s0]));
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!(g.overlay[i], 0);
    }

    #[test]
    fn a_flat_block_with_holes_remembers_the_ground_below() {
        let s0 = section(
            0,
            &["minecraft:air", "minecraft:stone", "minecraft:rail"],
            &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 2)],
        );
        let g = run(&chunk(vec![s0]));
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!(
            g.name(g.block[i]),
            "minecraft:rail",
            "a flat map still draws the rail"
        );
        assert_eq!(g.height[i], 4);
        assert_eq!(g.name(g.under[i]), "minecraft:stone");
        assert_eq!(
            g.floor_height[i], 3,
            "the ground, for the shading of a textured map"
        );
        // a plain solid block has no ground entry
        let s1 = section(0, &["minecraft:air", "minecraft:stone"], &[(0, 1), (1, 1)]);
        assert_eq!(run(&chunk(vec![s1])).under[i], 0);
    }

    #[test]
    fn a_stack_of_holey_blocks_shows_the_ground_below_it_but_leaves_stay() {
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        // two rails on top of each other: the one below is no ground
        let s0 = section(
            0,
            &["minecraft:air", "minecraft:stone", "minecraft:rail"],
            &[(0, 1), (1, 1), (2, 1), (3, 2), (4, 2)],
        );
        let g = run(&chunk(vec![s0]));
        assert_eq!(g.height[i], 4);
        assert_eq!(g.name(g.under[i]), "minecraft:stone");
        // leaves over leaves: the lower leaf is what shows through
        let s1 = section(
            0,
            &["minecraft:air", "minecraft:stone", "minecraft:oak_leaves"],
            &[(0, 1), (1, 1), (2, 1), (3, 2), (4, 2)],
        );
        let g = run(&chunk(vec![s1]));
        assert_eq!(g.name(g.under[i]), "minecraft:oak_leaves");
    }

    #[test]
    fn blocks_are_remembered_by_the_properties_that_matter() {
        let mut s = section(0, &["minecraft:air", "minecraft:piston"], &[(0, 1)]);
        s.blocks = Paletted::new(
            vec![
                bs("minecraft:air"),
                BlockState {
                    name: "minecraft:piston".into(),
                    properties: vec![
                        ("extended".into(), "false".into()),
                        ("facing".into(), "up".into()),
                    ],
                },
            ],
            Some({
                let mut idx = vec![0u16; 4096];
                idx[..256].fill(1);
                idx
            }),
        );
        let g = run(&chunk(vec![s]));
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!(g.name(g.block[i]), "minecraft:piston[facing=up]");
    }

    #[test]
    fn solid_top_and_air_above() {
        // section 0: layers 0..=4 stone, rest air; section 1 all air.
        let s0 = section(
            0,
            &["minecraft:air", "minecraft:stone"],
            &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1)],
        );
        let s1 = section(1, &["minecraft:air"], &[]);
        let g = run(&chunk(vec![s0, s1]));
        // chunk x=-1 -> region x=-1, local chunk 31; z=33 -> local 1
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!(g.name(g.block[i]), "minecraft:stone");
        assert_eq!(g.height[i], 4);
        assert_eq!(g.floor_height[i], 4);
        assert_eq!(g.water_depth[i], 0);
        // a cell outside the chunk has no data
        assert_eq!(g.block[0], 0);
        assert_eq!(g.covered(), 256);
    }

    #[test]
    fn ceiling_hides_blocks_above_max_y() {
        // stone at Y 0..=4 and a "roof" layer at Y 20 (section 1, local layer 4).
        let s0 = section(
            0,
            &["minecraft:air", "minecraft:stone"],
            &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1)],
        );
        let s1 = section(1, &["minecraft:air", "minecraft:bedrock"], &[(4, 1)]);
        let c = chunk(vec![s0, s1]);
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!(run(&c).height[i], 20);
        let g = run_max(&c, Some(10));
        assert_eq!(g.name(g.block[i]), "minecraft:stone");
        assert_eq!(g.height[i], 4);
        let g = run_max(&c, Some(20));
        assert_eq!(g.height[i], 20, "the ceiling itself is included");
        let g = run_max(&c, Some(-5));
        assert_eq!(g.block[i], 0, "everything above: no data");
    }

    #[test]
    fn light_above_the_surface_is_read() {
        let mut s0 = section(
            0,
            &["minecraft:air", "minecraft:stone"],
            &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1)],
        );
        // light of the block above the surface (Y 5 = local layer 5), cell (x 5, z 3)
        let cell = (5 * 16 + 3) * 16 + 5;
        let (mut sky, mut blk) = (vec![0u8; 2048], vec![0u8; 2048]);
        sky[cell / 2] |= 12 << ((cell % 2) * 4);
        blk[cell / 2] |= 9 << ((cell % 2) * 4);
        s0.sky_light = Some(sky);
        s0.block_light = Some(blk);
        let g = run(&chunk(vec![s0]));
        let i = (16 + 3) * REGION_BLOCKS + 31 * 16 + 5;
        assert_eq!((g.sky_light[i], g.block_light[i]), (12, 9));
        // a neighbouring column has no light data
        assert_eq!((g.sky_light[i + 1], g.block_light[i + 1]), (0, 0));
    }

    #[test]
    fn water_over_sand() {
        let s0 = section(
            0,
            &["minecraft:air", "minecraft:sand", "minecraft:water"],
            &[(0, 1), (1, 1), (2, 2), (3, 2), (4, 2)],
        );
        let g = run(&chunk(vec![s0]));
        let i = 16 * REGION_BLOCKS + 31 * 16;
        assert_eq!(g.name(g.block[i]), "minecraft:water");
        assert_eq!(g.name(g.floor_block[i]), "minecraft:sand");
        assert_eq!(g.height[i], 4);
        assert_eq!(g.floor_height[i], 1);
        assert_eq!(g.water_depth[i], 3);
    }

    #[test]
    fn skipped_plants_and_negative_sections() {
        // stone at world y -64 (section -4 layer 0), grass (skipped) on top at -63.
        let s = section(
            -4,
            &["minecraft:air", "minecraft:stone", "minecraft:grass"],
            &[(0, 1), (1, 2)],
        );
        let g = run(&chunk(vec![s]));
        let i = 16 * REGION_BLOCKS + 31 * 16;
        assert_eq!(g.height[i], -64);
    }

    struct WithBiomes;
    impl Classifier for WithBiomes {
        fn classify(&self, b: &str) -> Class {
            ByName.classify(b)
        }
        fn biome_id(&self, b: &str) -> u16 {
            if b == "minecraft:plains" {
                7
            } else {
                0
            }
        }
    }

    #[test]
    fn biome_of_the_visible_block_is_recorded() {
        let s0 = section(0, &["minecraft:air", "minecraft:stone"], &[(0, 1), (1, 1)]);
        let c = chunk(vec![s0]);
        let mut g = Gbuffer::new(RegionPos { x: -1, z: 1 });
        let mut i = Interner::new();
        assert!(extract_chunk(
            &mut g,
            &mut i,
            &c,
            &WithBiomes,
            ExtractOptions {
                max_y: None,
                min_y: None
            }
        )
        .is_some());
        let idx = 16 * REGION_BLOCKS + 31 * 16;
        assert_eq!(g.biome[idx], 7);
        assert_eq!(g.biome[0], 0); // no data outside the chunk
    }

    #[test]
    fn foreign_chunk_is_rejected() {
        let mut c = chunk(vec![]);
        c.x = 5;
        let mut g = Gbuffer::new(RegionPos { x: -1, z: 1 });
        let mut i = Interner::new();
        assert!(extract_chunk(
            &mut g,
            &mut i,
            &c,
            &ByName,
            ExtractOptions {
                max_y: None,
                min_y: None
            }
        )
        .is_none());
    }
}
