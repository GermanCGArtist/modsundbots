//! Block colours from the game's own assets (DESIGN.md 5.3, M1 subset).
//!
//! Nothing here knows block names: blockstate JSON -> model JSON -> texture of the
//! face that looks up -> average colour. Only the few blocks that have no model at all
//! (air, water, lava, ...) are named in code.

use serde_json::Value;
use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub mod engine;
mod model;
pub use model::Dir;
mod entity;
mod states;
pub use states::{FaceLook, StateDetail, StateLook};

pub const WATER_COLOR: [u8; 3] = [0x3F, 0x76, 0xE4];
pub const GRASS_DEFAULT: [u8; 3] = [0x91, 0xBD, 0x59];
pub const FOLIAGE_DEFAULT: [u8; 3] = [0x77, 0xAB, 0x2F];
const LAVA_COLOR: [u8; 3] = [207, 92, 15];

/// Which biome colour map multiplies the (grey) texture. M1 uses plains defaults;
/// per-biome tinting arrives with the G-buffer biome field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tint {
    None,
    Grass,
    Foliage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Not drawn and not a surface (air, light, barrier, ...).
    Air,
    /// Opaque enough to be the visible surface.
    Solid,
    /// Plants, rails, panes, glass...: the map looks through them to the ground below.
    SeeThrough,
    /// Water and water-filled plants.
    Water,
}

#[derive(Clone, Copy, Debug)]
pub struct BlockInfo {
    /// Average texture colour (untinted).
    pub color: [u8; 3],
    pub tint: Tint,
    pub kind: Kind,
}

impl BlockInfo {
    /// Colour with the default plains biome tint applied.
    pub fn flat_color(&self) -> [u8; 3] {
        let t = match self.tint {
            Tint::None => return self.color,
            Tint::Grass => GRASS_DEFAULT,
            Tint::Foliage => FOLIAGE_DEFAULT,
        };
        mul(self.color, t)
    }
}

fn mul(a: [u8; 3], b: [u8; 3]) -> [u8; 3] {
    let m = |x: u8, y: u8| ((x as u32 * y as u32 + 127) / 255) as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// Per-biome colours (DESIGN.md 5.3 "Biome tinting"). Index 0 is "unknown": plains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BiomeColors {
    pub grass: [u8; 3],
    pub foliage: [u8; 3],
    pub water: [u8; 3],
}

impl BiomeColors {
    pub const PLAINS: BiomeColors = BiomeColors {
        grass: GRASS_DEFAULT,
        foliage: FOLIAGE_DEFAULT,
        water: WATER_COLOR,
    };
}

/// A PBR companion image (`_n`, `_s`, `_e`): first square frame, RGBA8. It can have a
/// different size than the colour texture, so it is sampled in UV space.
#[derive(Clone, Debug)]
pub struct Companion {
    pub size: usize,
    pub rgba: Vec<[u8; 4]>,
}

/// First (square) frame of a block texture, RGBA8.
#[derive(Clone, Debug)]
pub struct Texture {
    /// Width = height in pixels (16 for the default pack).
    pub size: usize,
    pub rgba: Vec<[u8; 4]>,
    /// Alpha-weighted average colour; stands in for transparent texels (leaves, ...).
    pub avg: [u8; 3],
    /// labPBR normal map (`<name>_n.png`): red/green = XY, blue = AO, alpha = height.
    pub normal: Option<Companion>,
    /// labPBR specular map (`<name>_s.png`): alpha = emission (255 = none).
    pub spec: Option<Companion>,
    /// OptiFine-style emissive texture (`<name>_e.png`).
    pub emissive: Option<Companion>,
}

pub struct BlockPalette {
    blocks: HashMap<String, BlockInfo>,
    textures: Vec<Texture>,
    /// Block name -> (index into `textures`, colour multiplier for fixed tints).
    block_tex: HashMap<String, (u32, [u8; 3])>,
    /// Block name -> (index into `textures` of a side face, whether the biome tint applies to it).
    block_side: HashMap<String, (u32, bool)>,
    /// Blocks whose blockstate randomly rotates the model (grass, dirt, stone, ...).
    rot: HashMap<String, u8>,
    /// Atlas index of the still-water texture.
    water_tex: Option<u32>,
    /// Sorted biome names; biome id = index + 1.
    biome_names: Vec<String>,
    biome_colors: Vec<BiomeColors>,
    /// Per block: the properties that decide its model (see `states.rs`).
    relevant: HashMap<String, states::Relevant>,
    /// Per `name[prop=value,...]` (or plain name): the sides that differ from the block's old look.
    looks: HashMap<String, StateLook>,
    /// Textures `0..map_textures` serve maps; the rest are sides only slices use.
    map_textures: usize,
    /// Skipped blocks that are flat decals (rails, redstone wire): a textured map draws them.
    overlay: std::collections::HashSet<String>,
    /// Solid blocks that are flat with holes (rails, pressure plates): a textured map draws the
    /// block below them first.
    holey: std::collections::HashSet<String>,
    /// `id` from the jar's `version.json`, e.g. `26.1.1`.
    pub jar_version: Option<String>,
}

/// `minecraft:piston[facing=up]` -> `piston`.
/// Blocks the game renamed between versions, `(older name, newer name)`. A world saved by one
/// version and drawn with the jar of another still finds its blocks: the palette uses whichever
/// of the two names its jar knows.
const RENAMED: &[(&str, &str)] = &[
    // 1.14: signs came in every wood
    ("sign", "oak_sign"),
    ("wall_sign", "oak_wall_sign"),
    // 1.17
    ("grass_path", "dirt_path"),
    // 1.20.3: "grass" is short grass, to tell it from the block
    ("grass", "short_grass"),
    // 1.21.9: chains of other metals
    ("chain", "iron_chain"),
    // names of the 1.13 snapshots
    ("slime", "slime_block"),
    ("magma", "magma_block"),
];

/// The name of the same block in the other naming of [`RENAMED`], if the jar only knows that one.
fn renamed_partner(short: &str, known: impl Fn(&str) -> bool) -> Option<&'static str> {
    if known(short) {
        return None;
    }
    RENAMED.iter().find_map(|&(old, new)| {
        let other = if short == old {
            new
        } else if short == new {
            old
        } else {
            return None;
        };
        known(other).then_some(other)
    })
}

fn base_name(key: &str) -> &str {
    let short = key.strip_prefix("minecraft:").unwrap_or(key);
    short.split_once('[').map_or(short, |(n, _)| n)
}

impl BlockPalette {
    /// Read every block of the jar's `minecraft` namespace.
    pub fn from_jar(path: &Path) -> Result<Self, String> {
        Self::from_jar_with_packs(path, &[])
    }

    /// Like `from_jar`, with resource packs (zip or folder) layered on top; later packs
    /// take priority, as in the game's resource pack list (lowest first).
    pub fn from_jar_with_packs(path: &Path, packs: &[PathBuf]) -> Result<Self, String> {
        Self::from_jar_detailed(path, packs, StateDetail::Keys)
    }

    /// Like [`from_jar_with_packs`](Self::from_jar_with_packs), also working out the looks of
    /// block states: the tops for textured maps, all sides for slices.
    pub fn from_jar_detailed(
        path: &Path,
        packs: &[PathBuf],
        detail: StateDetail,
    ) -> Result<Self, String> {
        let packs = packs
            .iter()
            .map(|p| Pack::open(p))
            .collect::<Result<Vec<_>, _>>()?;
        let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let zip = zip::ZipArchive::new(file).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut jar = Jar {
            packs,
            zip,
            json: HashMap::new(),
            tex: HashMap::new(),
            tex_list: Vec::new(),
            tex_names: Vec::new(),
            tex_index: HashMap::new(),
            block_tex: HashMap::new(),
            block_side: HashMap::new(),
            rot: Default::default(),
            models: HashMap::new(),
            tint_pair: HashMap::new(),
        };
        let mut names: Vec<String> = jar
            .zip
            .file_names()
            .filter_map(|n| n.ok())
            .filter_map(|n| {
                n.strip_prefix("assets/minecraft/blockstates/")
                    .and_then(|n| n.strip_suffix(".json"))
                    .map(str::to_owned)
            })
            .collect();
        for p in jar.packs.iter_mut() {
            names.extend(p.list("assets/minecraft/blockstates/", ".json"));
        }
        names.sort();
        names.dedup();
        if names.is_empty() {
            return Err(format!(
                "{} has no assets/minecraft/blockstates (not a client jar?)",
                path.display()
            ));
        }
        names.sort();
        let jar_version = jar
            .json("version.json")
            .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_owned));
        let mut blocks = HashMap::with_capacity(names.len());
        for n in &names {
            let info = jar.derive(n);
            blocks.insert(n.clone(), info);
        }
        let water_tex = jar
            .texture("block/water_still")
            .map(|st| jar.tex_slot("block/water_still", st));
        let built = jar.build_states(&names, &blocks, detail);
        let (biome_names, biome_colors) = jar.load_biomes();
        let slots: Vec<(String, Rc<TexStats>)> = jar
            .tex_names
            .iter()
            .cloned()
            .zip(jar.tex_list.iter().cloned())
            .collect();
        let mut textures = Vec::with_capacity(slots.len());
        for (name, t) in slots {
            let mut load = |suffix: &str| {
                if name.starts_with('~') {
                    return None; // a generated sprite has no companion files
                }
                jar.read(&format!("assets/minecraft/textures/{name}{suffix}.png"))
                    .and_then(|b| decode_companion(&b))
            };
            let (normal, spec, emissive) = (load("_n"), load("_s"), load("_e"));
            textures.push(Texture {
                size: t.size,
                rgba: t.rgba.clone(),
                avg: t.color,
                normal,
                spec,
                emissive,
            });
        }
        Ok(Self {
            blocks,
            textures,
            block_tex: jar.block_tex,
            block_side: jar.block_side,
            rot: jar.rot,
            water_tex,
            biome_names,
            biome_colors,
            relevant: built.relevant,
            looks: built.looks,
            map_textures: built.map_textures,
            overlay: built.overlay,
            holey: built.holey,
            jar_version,
        })
    }

    /// Name of a block state as the extractor should remember it: `name` alone when the block's
    /// look does not depend on its properties, else `name[prop=value,...]` with just the
    /// properties that matter, in a fixed order. A value the blockstate file never mentions
    /// becomes `*`.
    pub fn state_key<'a>(
        &self,
        name: &'a str,
        props: &[(String, String)],
    ) -> std::borrow::Cow<'a, str> {
        let name = self.canonical(name);
        let Some(rel) = self.relevant.get(base_name(&name)) else {
            return name;
        };
        let chosen: Vec<(String, String)> = rel
            .iter()
            .map(|(p, values)| {
                let v = props
                    .iter()
                    .find(|(k, _)| k == p)
                    .map(|(_, v)| v.as_str())
                    .filter(|v| values.iter().any(|x| x == v))
                    .unwrap_or("*");
                (p.clone(), v.to_owned())
            })
            .collect();
        std::borrow::Cow::Owned(states::key_of(&name, &chosen))
    }

    /// The name this jar knows the block by (worlds of other versions use other names, see
    /// [`RENAMED`]); unknown blocks keep theirs.
    pub fn canonical<'a>(&self, name: &'a str) -> std::borrow::Cow<'a, str> {
        let namespaced = name.strip_prefix("minecraft:").unwrap_or(name);
        if namespaced.contains(':') {
            return std::borrow::Cow::Borrowed(name); // another mod's block
        }
        let short = base_name(name);
        match renamed_partner(short, |n| self.blocks.contains_key(n)) {
            Some(other) => std::borrow::Cow::Owned(format!(
                "minecraft:{other}{}",
                name.find('[').map_or("", |i| &name[i..])
            )),
            None => std::borrow::Cow::Borrowed(name),
        }
    }

    /// Keys of all block states that have a side of their own (sorted).
    pub fn state_keys(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.looks.keys().map(String::as_str).collect();
        v.sort_unstable();
        v
    }

    /// What differs from the block's name-level lookup for a state (`None` = nothing).
    pub fn state_look(&self, key: &str) -> Option<&StateLook> {
        self.looks
            .get(key.strip_prefix("minecraft:").unwrap_or(key))
    }

    /// The texture, tint and multiplier of one side of a block state; falls back to the
    /// name-level top texture. Looking at a block from `dir` means seeing its `dir` side.
    pub fn face_look(&self, key: &str, dir: Dir) -> Option<FaceLook> {
        if let Some(f) = self.state_look(key).and_then(|l| l.faces[dir as usize]) {
            return Some(f);
        }
        let name = base_name(key);
        let (top, top_mul) = *self.block_tex.get(name)?;
        let (slot, tinted) = match self.block_side.get(name) {
            Some(&(s, tinted)) if !matches!(dir, Dir::Up | Dir::Down) => (s, tinted),
            _ => (top, true),
        };
        let (tint, mul) = if tinted {
            (
                self.blocks.get(name).map_or(Tint::None, |i| i.tint),
                top_mul,
            )
        } else {
            (Tint::None, [255; 3])
        };
        Some(FaceLook { slot, tint, mul })
    }

    /// Like [`info`](Self::info), but with the tint and the average colour of the top of the
    /// state (a snowy grass block is not green). Flat maps use `info`, so they do not change.
    pub fn textured_info(&self, key: &str) -> BlockInfo {
        let base = self.info(key);
        match self.state_look(key) {
            Some(StateLook {
                faces: f,
                color: Some(color),
            }) => match f[Dir::Up as usize] {
                Some(face) => BlockInfo {
                    color: *color,
                    tint: face.tint,
                    kind: base.kind,
                },
                None => base,
            },
            _ => base,
        }
    }

    /// Names of the flat decal blocks (sorted).
    pub fn overlay_names(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self
            .overlay
            .iter()
            .chain(&self.holey)
            .map(String::as_str)
            .collect();
        v.sort_unstable();
        v
    }

    /// Whether a solid block is flat with holes (a rail): the block below it shows through.
    pub fn is_holey(&self, key: &str) -> bool {
        self.holey.contains(base_name(key))
    }

    /// Whether a skipped block is a flat decal that a textured map draws over the ground.
    pub fn is_overlay(&self, key: &str) -> bool {
        self.overlay.contains(base_name(key))
    }

    /// Whether a decal may hang above the ground (a wall sign, a glass roof over a room) and is
    /// still seen from above.
    pub fn hangs(&self, key: &str) -> bool {
        let name = base_name(key);
        self.overlay.contains(name)
            && (name.ends_with("wall_sign")
                || name.ends_with("wall_hanging_sign")
                || name.ends_with("glass")
                || name.ends_with("glass_pane"))
    }

    /// Texture slot, colour multiplier and biome tint of a decal seen from above. For a tinted
    /// decal the multiplier is the plains colour; the renderer takes the biome colour of the cell.
    pub fn overlay_look(&self, key: &str) -> Option<(u32, [u8; 3], Tint)> {
        let (slot, mul) = self.texture_of(key)?;
        let name = base_name(key);
        // redstone dust is a grey texture the game colours by its power
        if name == "redstone_wire" {
            return Some((slot, [0xC0, 0x08, 0x08], Tint::None));
        }
        let tint = self
            .state_look(key)
            .and_then(|l| l.faces[Dir::Up as usize])
            .map(|f| f.tint)
            .or_else(|| self.blocks.get(name).map(|i| i.tint))
            .unwrap_or(Tint::None);
        Some((
            slot,
            match tint {
                Tint::Grass => GRASS_DEFAULT,
                Tint::Foliage => FOLIAGE_DEFAULT,
                Tint::None => mul,
            },
            tint,
        ))
    }
    /// Texture slots of all decals; a map needs their transparency.
    pub fn overlay_slots(&self) -> std::collections::HashSet<u32> {
        self.overlay
            .iter()
            .chain(&self.holey)
            .filter_map(|n| self.texture_of(n))
            .map(|(s, _)| s)
            .chain(
                self.looks
                    .iter()
                    .filter(|(k, _)| {
                        self.overlay.contains(base_name(k)) || self.holey.contains(base_name(k))
                    })
                    .filter_map(|(_, l)| l.faces[Dir::Up as usize])
                    .map(|f| f.slot),
            )
            .collect()
    }

    /// How many leading entries of [`textures`](Self::textures) a map needs (the rest are side
    /// views of block states, used by slices).
    pub fn map_texture_count(&self) -> usize {
        self.map_textures
    }

    /// Stable id of a biome (`minecraft:plains` or `plains`); 0 if unknown.
    pub fn biome_id(&self, name: &str) -> u16 {
        let short = name.strip_prefix("minecraft:").unwrap_or(name);
        match self.biome_names.binary_search_by(|n| n.as_str().cmp(short)) {
            Ok(i) => (i + 1) as u16,
            Err(_) => 0,
        }
    }

    /// Colours of a biome id from [`biome_id`](Self::biome_id).
    pub fn biome_colors(&self, id: u16) -> BiomeColors {
        match id {
            0 => BiomeColors::PLAINS,
            n => self
                .biome_colors
                .get(n as usize - 1)
                .copied()
                .unwrap_or(BiomeColors::PLAINS),
        }
    }

    /// Name (without namespace) of a biome id from [`biome_id`](Self::biome_id).
    pub fn biome_name(&self, id: u16) -> Option<&str> {
        (id as usize)
            .checked_sub(1)
            .and_then(|i| self.biome_names.get(i))
            .map(|s| s.as_str())
    }

    pub fn biome_count(&self) -> usize {
        self.biome_names.len()
    }

    /// Hash of everything that decides how ids and colours are assigned. Caches of
    /// extracted data store it, so they are dropped when the jar (or this logic) changes.
    pub fn fingerprint(&self) -> u64 {
        let mut h: u64 = 0xCBF2_9CE4_8422_2325;
        let mut eat = |b: &[u8]| {
            for &x in b {
                h ^= x as u64;
                h = h.wrapping_mul(0x0000_0100_0000_01B3);
            }
        };
        eat(self.jar_version.as_deref().unwrap_or("").as_bytes());
        eat(&(self.blocks.len() as u64).to_le_bytes());
        let mut ov: Vec<_> = self.overlay.iter().chain(&self.holey).collect();
        ov.sort();
        for n in ov {
            eat(n.as_bytes());
            eat(&[3]);
        }
        // the names of block states in the caches depend on which properties matter
        let mut rel: Vec<_> = self.relevant.iter().collect();
        rel.sort();
        for (name, props) in rel {
            eat(name.as_bytes());
            for (p, values) in props {
                eat(p.as_bytes());
                for v in values {
                    eat(v.as_bytes());
                    eat(&[1]);
                }
                eat(&[2]);
            }
            eat(&[0]);
        }
        for n in &self.biome_names {
            eat(n.as_bytes());
            eat(&[0]);
        }
        h
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// All distinct block textures that were found.
    pub fn textures(&self) -> &[Texture] {
        &self.textures
    }

    /// Texture index and fixed-tint multiplier (255,255,255 = none) of a block's top face.
    pub fn texture_of(&self, name: &str) -> Option<(u32, [u8; 3])> {
        if let Some(f) = self
            .state_look(name)
            .and_then(|l| l.faces[Dir::Up as usize])
        {
            return Some((f.slot, f.mul));
        }
        self.block_tex.get(base_name(name)).copied()
    }

    /// Atlas index of a block's side texture (what a cliff of it looks like) and whether the
    /// biome tint applies to it. `None` if the block has no side face of its own.
    pub fn side_texture_of(&self, name: &str) -> Option<(u32, bool)> {
        self.block_side.get(base_name(name)).copied()
    }

    /// Atlas index of the water surface texture (to be tinted with the biome water colour).
    pub fn water_texture(&self) -> Option<u32> {
        self.water_tex
    }

    /// True if the game randomly rotates this block's model (its top texture may be
    /// rotated by multiples of 90 degrees without changing the look).
    pub fn texture_rotates(&self, name: &str) -> bool {
        self.rotation_code(name) != 0
    }

    /// How the game picks the rotation of this block: 0 = never rotated; 1 = four quarter turns
    /// in the order 0, 90, 180, 270; 2 = the two turns 0 and 180; 3 = other (weights or order).
    pub fn rotation_code(&self, name: &str) -> u8 {
        self.rot.get(base_name(name)).copied().unwrap_or(0)
    }

    /// How many textures have a normal map, a specular map and an emissive map.
    pub fn pbr_counts(&self) -> (usize, usize, usize) {
        let n = |f: fn(&Texture) -> bool| self.textures.iter().filter(|t| f(t)).count();
        (
            n(|t| t.normal.is_some()),
            n(|t| t.spec.is_some()),
            n(|t| t.emissive.is_some()),
        )
    }

    /// Most common texture size in the jar (the pack's resolution).
    pub fn texture_resolution(&self) -> usize {
        let mut count: HashMap<usize, usize> = HashMap::new();
        for t in &self.textures {
            *count.entry(t.size).or_default() += 1;
        }
        count
            .into_iter()
            .max_by_key(|&(_, n)| n)
            .map_or(16, |(s, _)| s)
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Look up `minecraft:stone` (or `stone`). Unknown blocks (mods, newer versions)
    /// get a stable hash colour and count as solid: never a hole in the map.
    pub fn info(&self, name: &str) -> BlockInfo {
        let short = base_name(name);
        if name.contains(':') && !name.starts_with("minecraft:") {
            return fallback(name);
        }
        match self.blocks.get(short) {
            Some(i) => *i,
            None => {
                if is_air(short) {
                    BlockInfo {
                        color: [0, 0, 0],
                        tint: Tint::None,
                        kind: Kind::Air,
                    }
                } else {
                    fallback(name)
                }
            }
        }
    }

    /// All known block names, sorted (for `claudius colors`).
    pub fn names(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.blocks.keys().map(String::as_str).collect();
        v.sort_unstable();
        v
    }
}

fn is_air(n: &str) -> bool {
    matches!(
        n,
        "air" | "cave_air" | "void_air" | "light" | "barrier" | "structure_void" | "moving_piston"
    )
}

fn is_water(n: &str) -> bool {
    matches!(
        n,
        "water" | "bubble_column" | "kelp" | "kelp_plant" | "seagrass" | "tall_seagrass"
    )
}

fn fallback(name: &str) -> BlockInfo {
    // FNV-1a -> hue, fixed saturation/value, so the same block always gets the same colour.
    let mut h: u32 = 0x811C_9DC5;
    for b in name.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    let hue = (h % 360) as f32;
    let (s, v) = (0.45f32, 0.75f32);
    let c = v * s;
    let x = c * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match (hue / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let q = |f: f32| ((f + m) * 255.0).round() as u8;
    BlockInfo {
        color: [q(r), q(g), q(b)],
        tint: Tint::None,
        kind: Kind::Solid,
    }
}

mod jar;
use jar::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_is_stable_and_solid() {
        let a = fallback("somemod:thing");
        let b = fallback("somemod:thing");
        assert_eq!(a.color, b.color);
        assert_eq!(a.kind, Kind::Solid);
        assert_ne!(a.color, fallback("somemod:other").color);
    }

    #[test]
    fn tint_multiplies() {
        let i = BlockInfo {
            color: [147, 147, 147],
            tint: Tint::Grass,
            kind: Kind::Solid,
        };
        let c = i.flat_color();
        assert!(c[1] > c[0] && c[1] > c[2]);
    }

    #[test]
    fn hex_and_colormap() {
        assert_eq!(parse_hex("#3f76e4"), Some([0x3f, 0x76, 0xe4]));
        assert_eq!(parse_hex("3f76e4"), None);
        let mut px = vec![[0u8; 3]; 256 * 256];
        px[0] = [1, 2, 3]; // hot and wet corner: x=0, y=0
        px[255 * 256 + 255] = [9, 9, 9]; // cold and dry: x=255, y=255
        let m = ColorMap(px);
        assert_eq!(m.sample(1.0, 1.0), [1, 2, 3]);
        assert_eq!(m.sample(0.0, 1.0), [9, 9, 9]);
        assert_eq!(m.sample(2.0, 5.0), [1, 2, 3]); // clamped
    }

    #[test]
    fn sprite_objects_are_understood() {
        let v: Value =
            serde_json::from_str(r#"{"sprite":"minecraft:block/x","force_translucent":true}"#)
                .unwrap();
        assert_eq!(tex_name(&v).as_deref(), Some("minecraft:block/x"));
        assert_eq!(strip_ns("minecraft:block/x"), "block/x");
    }

    #[test]
    fn unknown_namespace_falls_back() {
        let p = BlockPalette {
            blocks: HashMap::new(),
            textures: Vec::new(),
            block_tex: HashMap::new(),
            rot: Default::default(),
            block_side: HashMap::new(),
            water_tex: None,
            biome_names: vec!["badlands".into(), "plains".into()],
            biome_colors: vec![BiomeColors::PLAINS; 2],
            relevant: HashMap::new(),
            looks: HashMap::new(),
            map_textures: 0,
            overlay: Default::default(),
            holey: Default::default(),
            jar_version: None,
        };
        assert_eq!(p.biome_id("minecraft:plains"), 2);
        assert_eq!(p.biome_id("nope"), 0);
        assert_eq!(p.biome_colors(0), BiomeColors::PLAINS);
        assert_eq!(p.info("create:cogwheel").kind, Kind::Solid);
        assert_eq!(p.info("minecraft:air").kind, Kind::Air);
    }

    /// A 2x2 PNG from four RGBA texels.
    fn tiny_png(px: [[u8; 4]; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, 2, 2);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().unwrap();
        w.write_image_data(&px.concat()).unwrap();
        drop(w);
        out
    }

    /// A tiny client jar on disk: a block with a facing (north = green top and blue front, other
    /// facings are the same model turned), a flat see-through "wire", a flat "rail" with holes.
    fn tiny_jar(tag: &str) -> PathBuf {
        use std::io::Write;
        let path =
            std::env::temp_dir().join(format!("claudius-tiny-{tag}-{}.jar", std::process::id()));
        let mut z = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        let mut add = |name: &str, bytes: &[u8]| {
            z.start_file(name, o).unwrap();
            z.write_all(bytes).unwrap();
        };
        let solid = |c: [u8; 3]| tiny_png([[c[0], c[1], c[2], 255]; 4]);
        add(
            "assets/minecraft/textures/block/side.png",
            &solid([200, 0, 0]),
        );
        add(
            "assets/minecraft/textures/block/top.png",
            &solid([0, 200, 0]),
        );
        add(
            "assets/minecraft/textures/block/front.png",
            &solid([0, 0, 200]),
        );
        let hole = [0, 0, 0, 0];
        let wire = [90, 90, 90, 255];
        add(
            "assets/minecraft/textures/block/wire.png",
            &tiny_png([wire, hole, hole, hole]),
        );
        add(
            "assets/minecraft/textures/block/rail.png",
            &tiny_png([wire, wire, wire, hole]),
        );
        add(
            "assets/minecraft/models/block/pistonish.json",
            br##"{"textures":{"side":"block/side","top":"block/top","front":"block/front","particle":"#side"},
            "elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{
              "up":{"texture":"#top"},"down":{"texture":"#side"},"north":{"texture":"#front"},
              "south":{"texture":"#side"},"east":{"texture":"#side"},"west":{"texture":"#side"}}}]}"##,
        );
        add(
            "assets/minecraft/blockstates/pistonish.json",
            br##"{"variants":{"facing=north":{"model":"block/pistonish"},
              "facing=up":{"model":"block/pistonish","x":270},
              "facing=east":{"model":"block/pistonish","y":90}}}"##,
        );
        for (name, tex) in [("wire", "block/wire"), ("rail", "block/rail")] {
            add(
                &format!("assets/minecraft/models/block/{name}.json"),
                format!(
                    r##"{{"textures":{{"t":"{tex}","particle":"#t"}},"elements":[{{"from":[0,1,0],"to":[16,1,16],
                    "faces":{{"up":{{"texture":"#t"}},"down":{{"texture":"#t"}}}}}}]}}"##
                )
                .as_bytes(),
            );
            add(
                &format!("assets/minecraft/blockstates/{name}.json"),
                format!(r#"{{"variants":{{"":{{"model":"block/{name}"}}}}}}"#).as_bytes(),
            );
        }
        // a plant: two crossed planes without a top, mostly transparent
        add(
            "assets/minecraft/textures/block/plant.png",
            &tiny_png([wire, hole, hole, hole]),
        );
        add(
            "assets/minecraft/models/block/plant.json",
            br##"{"textures":{"t":"block/plant","particle":"#t"},"elements":[
              {"from":[0.8,0,8],"to":[15.2,16,8],"faces":{"north":{"texture":"#t"},"south":{"texture":"#t"}}}]}"##,
        );
        add(
            "assets/minecraft/blockstates/plant.json",
            br#"{"variants":{"":{"model":"block/plant"}}}"#,
        );
        // a thin post (a fence): opaque texture, but it covers a small part of the cell
        add(
            "assets/minecraft/models/block/post.json",
            br##"{"textures":{"t":"block/side","particle":"#t"},"elements":[{"from":[6,0,6],"to":[10,16,10],"faces":{
              "up":{"texture":"#t"},"down":{"texture":"#t"},"north":{"texture":"#t"},
              "south":{"texture":"#t"},"east":{"texture":"#t"},"west":{"texture":"#t"}}}]}"##,
        );
        add(
            "assets/minecraft/blockstates/post.json",
            br#"{"variants":{"":{"model":"block/post"}}}"#,
        );
        // leaves: a full cube whose texture has holes
        add(
            "assets/minecraft/textures/block/leafy.png",
            &tiny_png([wire, wire, wire, hole]),
        );
        add(
            "assets/minecraft/models/block/leafy.json",
            br##"{"textures":{"t":"block/leafy","particle":"#t"},"elements":[{"from":[0,0,0],"to":[16,16,16],"faces":{
              "up":{"texture":"#t"},"down":{"texture":"#t"},"north":{"texture":"#t"},
              "south":{"texture":"#t"},"east":{"texture":"#t"},"west":{"texture":"#t"}}}]}"##,
        );
        add(
            "assets/minecraft/blockstates/leafy.json",
            br#"{"variants":{"":{"model":"block/leafy"}}}"#,
        );
        z.finish().unwrap();
        path
    }

    #[test]
    fn block_states_keep_only_the_properties_that_matter() {
        let jar = tiny_jar("keys");
        let pal = BlockPalette::from_jar_with_packs(&jar, &[]).unwrap();
        let props = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let k = pal.state_key(
            "minecraft:pistonish",
            &props(&[("extended", "false"), ("facing", "up")]),
        );
        assert_eq!(k, "minecraft:pistonish[facing=up]");
        // a value the blockstate never mentions
        let k = pal.state_key("minecraft:pistonish", &props(&[("facing", "south")]));
        assert_eq!(k, "minecraft:pistonish[facing=*]");
        // blocks that do not depend on properties keep their plain name (and cost no allocation)
        let k = pal.state_key("minecraft:wire", &props(&[("power", "3")]));
        assert!(matches!(k, std::borrow::Cow::Borrowed("minecraft:wire")));
        assert!(matches!(
            pal.state_key("somemod:thing", &props(&[("a", "b")])),
            std::borrow::Cow::Borrowed(_)
        ));
        // the name-level colour of any state is the block's: flat maps do not change
        assert_eq!(
            pal.info("minecraft:pistonish[facing=up]").color,
            pal.info("pistonish").color
        );
        std::fs::remove_file(jar).ok();
    }

    #[test]
    fn a_turned_model_shows_the_face_that_now_looks_up() {
        let jar = tiny_jar("faces");
        let pal = BlockPalette::from_jar_detailed(&jar, &[], StateDetail::Sides).unwrap();
        let colour = |key: &str, dir: Dir| {
            let f = pal.face_look(key, dir).unwrap();
            pal.textures()[f.slot as usize].rgba[0]
        };
        // facing=north is the model as it is: green on top, blue on the north side
        assert_eq!(colour("pistonish[facing=north]", Dir::Up), [0, 200, 0, 255]);
        assert_eq!(
            colour("pistonish[facing=north]", Dir::North),
            [0, 0, 200, 255]
        );
        // facing=up (x 270) turns the blue front to the top
        assert_eq!(colour("pistonish[facing=up]", Dir::Up), [0, 0, 200, 255]);
        assert_eq!(colour("pistonish[facing=up]", Dir::North), [200, 0, 0, 255]);
        // facing=east (y 90) turns the front to the east
        assert_eq!(
            colour("pistonish[facing=east]", Dir::East),
            [0, 0, 200, 255]
        );
        assert_eq!(colour("pistonish[facing=east]", Dir::Up), [0, 200, 0, 255]);
        // the top of the map atlas holds the tops, the sides come after
        let up = pal.face_look("pistonish[facing=up]", Dir::Up).unwrap();
        assert!((up.slot as usize) < pal.map_texture_count());
        std::fs::remove_file(jar).ok();
    }

    #[test]
    fn a_plant_without_a_top_is_drawn_by_its_front() {
        let jar = tiny_jar("plant");
        let pal = BlockPalette::from_jar_detailed(&jar, &[], StateDetail::Tops).unwrap();
        let (slot, _, _) = pal.overlay_look("plant").unwrap();
        let t = &pal.textures()[slot as usize];
        // its front texture: one texel of four is opaque, the rest is see-through
        let opaque = t.rgba.iter().filter(|p| p[3] == 255).count();
        assert!(
            opaque > 0 && opaque <= t.rgba.len() / 2,
            "{opaque} opaque texels"
        );
        assert!(
            pal.overlay_slots().contains(&slot),
            "its transparency is kept for the map"
        );
        std::fs::remove_file(jar).ok();
    }

    #[test]
    fn renamed_blocks_find_their_other_name() {
        let jar_with = |names: &'static [&'static str]| move |n: &str| names.contains(&n);
        // a new jar, an old world
        assert_eq!(
            renamed_partner("grass", jar_with(&["short_grass", "grass_block"])),
            Some("short_grass")
        );
        assert_eq!(
            renamed_partner("grass_path", jar_with(&["dirt_path"])),
            Some("dirt_path")
        );
        // an old jar, a new world
        assert_eq!(
            renamed_partner("short_grass", jar_with(&["grass"])),
            Some("grass")
        );
        // a name the jar knows stays; so does one nobody renamed
        assert_eq!(renamed_partner("grass", jar_with(&["grass"])), None);
        assert_eq!(renamed_partner("stone", jar_with(&["stone"])), None);
        assert_eq!(renamed_partner("lava_lamp", jar_with(&["grass"])), None);
    }

    #[test]
    fn grass_seen_from_above_is_two_diagonals_of_blade_tips() {
        let n = 16;
        let mut rgba = vec![[0u8; 4]; n * n];
        // a tuft: columns 4..12, tips at different heights, the rest below them
        for x in 4..12 {
            for y in (4 + x % 3)..n {
                rgba[y * n + x] = [10 * x as u8, 200, 30, 255];
            }
        }
        let front = crate::model::Sprite {
            size: n,
            rgba,
            tinted: true,
        };
        let top = states::crossed_from_above(&front);
        assert!(top.tinted);
        let opaque = top.rgba.iter().filter(|p| p[3] > 0).count();
        assert!(opaque > 0 && opaque < n * n / 3, "{opaque} texels");
        // the tip colour of column 5 sits on both diagonals
        let tip = front.rgba[(4 + 5 % 3) * n + 5];
        assert_eq!(top.rgba[5 * n + 5], tip);
        assert_eq!(top.rgba[(n - 1 - 5) * n + 5], tip);
        // nothing outside the tuft
        assert_eq!(top.rgba[0], [0, 0, 0, 0]);
    }

    #[test]
    fn the_flat_style_does_not_build_the_looks() {
        let jar = tiny_jar("keysonly");
        let pal = BlockPalette::from_jar_with_packs(&jar, &[]).unwrap();
        assert!(pal.state_look("pistonish[facing=up]").is_none());
        assert!(pal.state_keys().is_empty());
        // but the keys are the same as with the looks
        let full = BlockPalette::from_jar_detailed(&jar, &[], StateDetail::Tops).unwrap();
        assert_eq!(pal.fingerprint(), full.fingerprint());
        assert!(full.state_look("pistonish[facing=up]").is_some());
        assert!(
            full.state_look("pistonish[facing=up]").unwrap().faces[Dir::North as usize].is_none()
        );
        std::fs::remove_file(jar).ok();
    }

    #[test]
    fn flat_blocks_are_decals_and_the_ground_shows_through_holes() {
        let jar = tiny_jar("decals");
        let pal = BlockPalette::from_jar_with_packs(&jar, &[]).unwrap();
        // a see-through flat sheet is skipped by the map and drawn over the ground
        assert_eq!(pal.info("wire").kind, Kind::SeeThrough);
        assert!(pal.is_overlay("minecraft:wire"));
        assert!(!pal.is_holey("wire"));
        // a mostly opaque flat sheet is a surface block, with holes the ground shows through
        assert_eq!(pal.info("rail").kind, Kind::Solid);
        assert!(pal.is_holey("rail"));
        assert!(!pal.is_overlay("rail"));
        // a cube is neither
        assert!(!pal.is_overlay("pistonish") && !pal.is_holey("pistonish"));
        // any block whose top leaves part of the cell empty lets the ground show: a thin post
        // (fence, sign, chest) and a cube with holes in its texture (leaves)
        assert!(
            pal.is_holey("post"),
            "a post fills a small part of the cell"
        );
        assert!(pal.is_holey("leafy"), "holes in the texture");
        // crossed planes have no top: drawn flat, like a billboard
        assert_eq!(pal.info("plant").kind, Kind::SeeThrough);
        assert!(pal.is_overlay("plant"));
        assert!(pal.overlay_names().contains(&"wire") && pal.overlay_names().contains(&"rail"));
        std::fs::remove_file(jar).ok();
    }
}
