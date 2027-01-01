//! Schematics for `SCHEM_BUILD`: reads the `.litematic` files a Fleet job carries, puts their placements into world
//! space (`dev.manhattan.Schem.place` in the client) and says how to click so that a block gets the wanted state.

use crate::project::{EmbeddedSchematic, Project};
use crate::protocol::Direction;
use crate::registry;
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;

/// A decoded `.litematic` is at most this big (the client reads it without a limit).
const MAX_NBT: usize = 512 * 1024 * 1024;
const MAX_CELLS: i64 = 40_000_000;

pub type Pos = (i32, i32, i32);

// ---------------------------------------------------------------------------------------------- NBT

#[derive(Debug)]
enum Nbt {
    Num(i64),
    Str(String),
    List(Vec<Nbt>),
    Longs(Vec<u64>),
    Map(HashMap<String, Nbt>),
    Skipped,
}

impl Nbt {
    fn get(&self, key: &str) -> Option<&Nbt> {
        match self {
            Nbt::Map(m) => m.get(key),
            _ => None,
        }
    }

    fn int(&self, key: &str) -> i32 {
        match self.get(key) {
            Some(Nbt::Num(n)) => *n as i32,
            _ => 0,
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        ensure!(self.0.len() >= n, "schematic file ends early");
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }

    fn be<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }

    fn len(&mut self) -> Result<usize> {
        usize::try_from(i32::from_be_bytes(self.be()?))
            .context("negative length in a schematic file")
    }

    fn string(&mut self) -> Result<String> {
        let n = usize::from(u16::from_be_bytes(self.be()?));
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }

    fn payload(&mut self, kind: u8, depth: u32) -> Result<Nbt> {
        ensure!(depth < 64, "schematic file nested too deep");
        Ok(match kind {
            1 => Nbt::Num(i64::from(self.take(1)?[0] as i8)),
            2 => Nbt::Num(i64::from(i16::from_be_bytes(self.be()?))),
            3 => Nbt::Num(i64::from(i32::from_be_bytes(self.be()?))),
            4 => Nbt::Num(i64::from_be_bytes(self.be()?)),
            5 => {
                self.take(4)?;
                Nbt::Skipped
            }
            6 => {
                self.take(8)?;
                Nbt::Skipped
            }
            7 => {
                let n = self.len()?;
                self.take(n)?;
                Nbt::Skipped
            }
            8 => Nbt::Str(self.string()?),
            9 => {
                let k = self.take(1)?[0];
                let n = self.len()?;
                // (an element takes at least a byte, but for the empty list's end tags)
                ensure!(k == 0 || n <= self.0.len(), "schematic file ends early");
                if k == 0 {
                    Nbt::List(Vec::new())
                } else {
                    Nbt::List(
                        (0..n)
                            .map(|_| self.payload(k, depth + 1))
                            .collect::<Result<_>>()?,
                    )
                }
            }
            10 => {
                let mut m = HashMap::new();
                loop {
                    let k = self.take(1)?[0];
                    if k == 0 {
                        break Nbt::Map(m);
                    }
                    let name = self.string()?;
                    m.insert(name, self.payload(k, depth + 1)?);
                }
            }
            11 => {
                let n = self.len()?;
                self.take(n.checked_mul(4).context("bad length")?)?;
                Nbt::Skipped
            }
            12 => {
                let n = self.len()?;
                let raw = self.take(n.checked_mul(8).context("bad length")?)?;
                Nbt::Longs(
                    raw.chunks_exact(8)
                        .map(|c| u64::from_be_bytes(c.try_into().unwrap()))
                        .collect(),
                )
            }
            k => bail!("unknown NBT tag {k} in a schematic file"),
        })
    }
}

// ---------------------------------------------------------------------------------------- .litematic

struct Region {
    name: String,
    pos: [i32; 3],
    /// Signed as stored: a negative size grows the other way from `pos`.
    size: [i32; 3],
    /// State ids; a block this version does not know is None and counted in `unknown`.
    palette: Vec<Option<u32>>,
    bits: Vec<u64>,
    bits_per: usize,
    /// What the file holds beside blocks and no bot builds: things in chests, sign texts, entities. Cells from the corner.
    extras: Vec<([i32; 3], &'static str)>,
}

/// What a block entity of a schematic holds that is not in its block state.
fn holds_more(e: &Nbt) -> Option<&'static str> {
    if matches!(e.get("Items"), Some(Nbt::List(l)) if !l.is_empty()) {
        return Some("filled container(s)");
    }
    let written = |side: &str| match e.get(side).and_then(|t| t.get("messages")) {
        Some(Nbt::List(l)) => l.iter().any(|m| match m {
            Nbt::Str(s) => !matches!(s.trim(), "" | "\"\"" | "{\"text\":\"\"}"),
            _ => true,
        }),
        _ => false,
    };
    (written("front_text") || written("back_text")).then_some("sign text(s)")
}

impl Region {
    fn min(&self, i: usize) -> i32 {
        if self.size[i] < 0 {
            self.size[i] + 1
        } else {
            0
        }
    }

    fn at(&self, lx: usize, ly: usize, lz: usize) -> Option<u32> {
        let (ax, az) = (
            self.size[0].unsigned_abs() as usize,
            self.size[2].unsigned_abs() as usize,
        );
        let index = (ly * az + lz) * ax + lx;
        let v = if self.bits.is_empty() {
            0
        } else {
            let start = index * self.bits_per;
            let (a, off) = (start >> 6, start & 63);
            let mut v = self.bits.get(a)? >> off;
            if off + self.bits_per > 64 {
                v |= self.bits.get(a + 1)? << (64 - off);
            }
            (v & ((1u64 << self.bits_per) - 1)) as usize
        };
        self.palette.get(v).copied().flatten()
    }
}

struct Litematic {
    regions: Vec<Region>,
    unknown: Vec<String>,
}

fn decode(gz: &[u8]) -> Result<Litematic> {
    let raw = crate::fleet::gunzip(gz, MAX_NBT)?;
    let mut r = Reader(&raw);
    ensure!(r.take(1)?[0] == 10, "not a .litematic file");
    r.string()?;
    let root = r.payload(10, 0)?;
    let Some(Nbt::Map(regions)) = root.get("Regions") else {
        bail!("the .litematic file has no regions")
    };
    let mut names: Vec<&String> = regions.keys().collect();
    names.sort();
    let mut out = Litematic {
        regions: Vec::new(),
        unknown: Vec::new(),
    };
    for name in names {
        let r = &regions[name];
        let xyz = |k: &str| {
            r.get(k)
                .map_or([0; 3], |c| [c.int("x"), c.int("y"), c.int("z")])
        };
        let mut palette = Vec::new();
        if let Some(Nbt::List(l)) = r.get("BlockStatePalette") {
            for e in l {
                let Some(Nbt::Str(block)) = e.get("Name") else {
                    bail!("palette entry without a name")
                };
                let mut props: Vec<(&str, &str)> = Vec::new();
                if let Some(Nbt::Map(m)) = e.get("Properties") {
                    for (k, v) in m {
                        if let Nbt::Str(v) = v {
                            props.push((k, v));
                        }
                    }
                }
                let id = registry::state_id(block, props);
                if id.is_none() && !out.unknown.contains(block) {
                    out.unknown.push(block.clone());
                }
                palette.push(id);
            }
        }
        let size = xyz("Size");
        let volume = size
            .iter()
            .map(|s| i64::from(s.unsigned_abs()))
            .try_fold(1i64, |a, s| a.checked_mul(s));
        ensure!(
            volume.is_some_and(|v| v <= MAX_CELLS),
            "region '{name}' is too big"
        );
        let bits = match r.get("BlockStates") {
            Some(Nbt::Longs(b)) => b.clone(),
            _ => Vec::new(),
        };
        let bits_per = (32 - (palette.len().max(2) as u32 - 1).leading_zeros()).max(2) as usize;
        ensure!(
            bits.is_empty() || bits.len() * 64 >= volume.unwrap() as usize * bits_per,
            "region '{name}' is cut short"
        );
        let mut extras = Vec::new();
        if let Some(Nbt::List(l)) = r.get("TileEntities") {
            extras.extend(
                l.iter()
                    .filter_map(|e| Some(([e.int("x"), e.int("y"), e.int("z")], holds_more(e)?))),
            );
        }
        if let Some(Nbt::List(l)) = r.get("Entities") {
            extras.extend(l.iter().map(|_| ([0; 3], "entity(ies)")));
        }
        out.regions.push(Region {
            name: name.clone(),
            pos: xyz("Position"),
            size,
            palette,
            bits,
            bits_per,
            extras,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------- turns and mirrors

/// Mirror first, then turn, as Minecraft does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Turn {
    /// Quarter turns clockwise.
    quarters: u8,
    /// 0 none, 1 LEFT_RIGHT (z flips), 2 FRONT_BACK (x flips).
    mirror: u8,
}

impl Turn {
    fn new(rotation: &str, mirror: &str) -> Self {
        Self {
            quarters: match rotation.trim().to_ascii_uppercase().as_str() {
                "CLOCKWISE_90" => 1,
                "CLOCKWISE_180" => 2,
                "COUNTERCLOCKWISE_90" => 3,
                _ => 0,
            },
            mirror: match mirror.trim().to_ascii_uppercase().as_str() {
                "LEFT_RIGHT" => 1,
                "FRONT_BACK" => 2,
                _ => 0,
            },
        }
    }

    fn xz(self, x: i32, z: i32) -> (i32, i32) {
        let (x, z) = match self.mirror {
            1 => (x, -z),
            2 => (-x, z),
            _ => (x, z),
        };
        match self.quarters {
            1 => (-z, x),
            2 => (-x, -z),
            3 => (z, -x),
            _ => (x, z),
        }
    }

    fn facing(self, f: &'static str) -> &'static str {
        let (x, z) = match f {
            "north" => (0, -1),
            "south" => (0, 1),
            "west" => (-1, 0),
            "east" => (1, 0),
            _ => return f,
        };
        match self.xz(x, z) {
            (0, -1) => "north",
            (0, 1) => "south",
            (-1, 0) => "west",
            _ => "east",
        }
    }

    fn rail(self, shape: &'static str) -> String {
        if let Some(up) = shape.strip_prefix("ascending_") {
            return format!("ascending_{}", self.facing(up));
        }
        let ends: Vec<&str> = shape.split('_').map(|e| self.facing(e)).collect();
        [
            "north_south",
            "east_west",
            "south_east",
            "south_west",
            "north_west",
            "north_east",
        ]
        .into_iter()
        .find(|s| s.split('_').all(|e| ends.contains(&e)))
        .unwrap_or(shape)
        .to_owned()
    }

    fn state(self, state: u32) -> u32 {
        if self == Self::default() {
            return state;
        }
        let name = registry::block_info(state).name;
        let vals = registry::state_values(state);
        let turned: Vec<(&str, String)> = vals
            .iter()
            .map(|&(k, v)| match k {
                "facing" => (k, self.facing(v).to_owned()),
                // the sides of a vine, a wire or a fence
                "north" | "south" | "west" | "east" => (self.facing(k), v.to_owned()),
                // a crafter's front and top
                "orientation" => (
                    k,
                    v.split('_')
                        .map(|d| self.facing(d))
                        .collect::<Vec<_>>()
                        .join("_"),
                ),
                "shape" if name.ends_with("rail") => (k, self.rail(v)),
                // a mirror swaps left and right
                "type" if self.mirror != 0 && name.ends_with("chest") => (
                    k,
                    match v {
                        "left" => "right",
                        "right" => "left",
                        _ => v,
                    }
                    .to_owned(),
                ),
                "hinge" if self.mirror != 0 => {
                    (k, if v == "left" { "right" } else { "left" }.to_owned())
                }
                "axis" if self.quarters % 2 == 1 => (
                    k,
                    match v {
                        "x" => "z",
                        "z" => "x",
                        _ => v,
                    }
                    .to_owned(),
                ),
                "rotation" => {
                    let r: i32 = v.parse().unwrap_or(0);
                    let r = match self.mirror {
                        1 => (8 - r).rem_euclid(16),
                        2 => (16 - r).rem_euclid(16),
                        _ => r,
                    };
                    (
                        k,
                        (r + i32::from(self.quarters) * 4)
                            .rem_euclid(16)
                            .to_string(),
                    )
                }
                _ => (k, v.to_owned()),
            })
            .collect();
        registry::state_id(name, turned.iter().map(|(k, v)| (*k, v.as_str()))).unwrap_or(state)
    }
}

// ------------------------------------------------------------------------------------------ the plan

/// Every block of the job's schematic in world space (air included).
#[derive(Debug, Default)]
pub struct Plan {
    pub cells: HashMap<Pos, u32>,
    /// The whole wanted state where a block needs more than placing: a setting, water in it, a chest's other half, a rail.
    pub finish: HashMap<Pos, u32>,
    /// What is in the files beside blocks, and no bot builds.
    pub extras: Vec<(Pos, &'static str)>,
    /// Blocks this Minecraft version does not have, and regions left out.
    pub notes: Vec<String>,
}

/// The placements a task's `placement` names: empty or "all" for every enabled one, else a comma list of names,
/// `Prefix*` or 1-based numbers.
fn select<'a>(
    all: &'a [EmbeddedSchematic],
    sel: Option<&str>,
) -> Result<Vec<&'a EmbeddedSchematic>> {
    let sel = sel.unwrap_or("").trim();
    if sel.is_empty() || sel.eq_ignore_ascii_case("all") {
        let out: Vec<_> = all.iter().filter(|s| s.enabled).collect();
        ensure!(!out.is_empty(), "the job carries no enabled schematic");
        return Ok(out);
    }
    let norm = |s: &str| -> String {
        s.trim_end_matches(".litematic")
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let mut picked: Vec<usize> = Vec::new();
    for tok in sel.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if let Ok(n) = tok.parse::<usize>() {
            ensure!(
                n >= 1 && n <= all.len(),
                "there is no placement {n} (the job carries {})",
                all.len()
            );
            picked.push(n - 1);
            continue;
        }
        let prefix = tok.ends_with('*');
        let want = tok.trim_end_matches('*').to_lowercase();
        let hits = |test: &dyn Fn(&EmbeddedSchematic) -> bool| -> Vec<usize> {
            let any: Vec<usize> = (0..all.len()).filter(|&i| test(&all[i])).collect();
            let on: Vec<usize> = any.iter().copied().filter(|&i| all[i].enabled).collect();
            if on.is_empty() { any } else { on }
        };
        let mut found = hits(&|s| {
            let n = s.name.to_lowercase();
            if prefix {
                n.starts_with(&want)
            } else {
                n == want
            }
        });
        if found.is_empty() && !prefix {
            let w = norm(tok);
            found = hits(&|s| {
                norm(&s.name) == w || s.file_name.as_deref().is_some_and(|f| norm(f) == w)
            });
        }
        ensure!(!found.is_empty(), "the job carries no schematic '{tok}'");
        picked.extend(found);
    }
    let mut seen = std::collections::HashSet::new();
    picked.retain(|i| seen.insert(*i));
    Ok(picked.into_iter().map(|i| &all[i]).collect())
}

pub fn plan(project: &Project, placement: Option<&str>) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut files: HashMap<String, Litematic> = HashMap::new();
    for pl in select(&project.embedded_schematics, placement)? {
        let inline = pl.data_base64.as_deref().filter(|d| !d.trim().is_empty());
        let key = pl
            .file_hash
            .clone()
            .filter(|_| inline.is_none())
            .unwrap_or_else(|| format!("inline {}", pl.name));
        if !files.contains_key(&key) {
            let b64 = inline
                .or_else(|| {
                    project
                        .embedded_schematic_files
                        .get(&key)
                        .map(String::as_str)
                })
                .with_context(|| {
                    format!("the job does not carry the file of schematic '{}'", pl.name)
                })?;
            let bytes = crate::fleet::base64_decode(b64)?;
            let lit = decode(&bytes).with_context(|| format!("schematic '{}'", pl.name))?;
            plan.notes
                .extend(lit.unknown.iter().map(|u| format!("unknown block {u}")));
            files.insert(key.clone(), lit);
        }
        let outer = Turn::new(&pl.rotation, &pl.mirror);
        for r in &files[&key].regions {
            let sub = pl.subs.iter().find(|s| s.name == r.name);
            if !pl.subs.is_empty() && sub.is_none_or(|s| !s.enabled) {
                continue;
            }
            let at = sub.map_or(r.pos, |s| s.pos);
            let inner = sub.map_or(Turn::default(), |s| Turn::new(&s.rotation, &s.mirror));
            let palette: HashMap<u32, (u32, Option<u32>)> = r
                .palette
                .iter()
                .flatten()
                .map(|&s| {
                    let full = outer.state(inner.state(s));
                    (s, (norm(full), needs_finish(full).then_some(full)))
                })
                .collect();
            let place = |lx: i32, ly: i32, lz: i32| {
                let (x, z) = inner.xz(lx + r.min(0), lz + r.min(2));
                let (x, z) = outer.xz(x + at[0], z + at[2]);
                (
                    x + pl.origin[0],
                    pl.origin[1] + at[1] + r.min(1) + ly,
                    z + pl.origin[2],
                )
            };
            plan.extras.extend(
                r.extras
                    .iter()
                    .map(|(c, what)| (place(c[0], c[1], c[2]), *what)),
            );
            for ly in 0..r.size[1].unsigned_abs() as usize {
                for lz in 0..r.size[2].unsigned_abs() as usize {
                    for lx in 0..r.size[0].unsigned_abs() as usize {
                        let Some(state) = r.at(lx, ly, lz) else {
                            continue;
                        };
                        let p = place(lx as i32, ly as i32, lz as i32);
                        let (state, full) = palette[&state];
                        // later placements win where they overlap, but air never overwrites a block
                        if !registry::block_info(state).is_air() || !plan.cells.contains_key(&p) {
                            plan.cells.insert(p, state);
                            match full {
                                Some(f) => plan.finish.insert(p, f),
                                None => plan.finish.remove(&p),
                            };
                        }
                        ensure!(
                            plan.cells.len() as i64 <= MAX_CELLS,
                            "the schematic is too big"
                        );
                    }
                }
            }
        }
    }
    ensure!(
        !plan.cells.is_empty(),
        "there is nothing to build in the schematic"
    );
    flatten_cut_rails(&mut plan);
    Ok(plan)
}

/// A rail that climbs to a block the schematic does not have (cut off there): it would break at once, and lies flat.
fn flatten_cut_rails(plan: &mut Plan) {
    let mut flat = Vec::new();
    for (c, full) in &plan.finish {
        let info = registry::block_info(*full);
        let up = value(*full, "shape")
            .filter(|_| info.name.ends_with("rail"))
            .and_then(|s| s.strip_prefix("ascending_"));
        let Some(d) = up.and_then(dir) else { continue };
        let n = step(d);
        let high = (c.0 + n.0, c.1 + n.1, c.2 + n.2);
        // (nor does one go up where no rail is up there: a rail turns by the ones around it when it is placed)
        let on = plan
            .cells
            .get(&(high.0, high.1 + 1, high.2))
            .is_some_and(|s| registry::block_info(*s).name.ends_with("rail"));
        if on
            && plan
                .cells
                .get(&high)
                .is_some_and(|s| registry::block_info(*s).is_solid())
        {
            continue;
        }
        let shape = if matches!(d, Direction::East | Direction::West) {
            "east_west"
        } else {
            "north_south"
        };
        let props: Vec<(&str, &str)> = registry::state_values(*full)
            .iter()
            .map(|p| {
                if p.0 == "shape" {
                    ("shape", shape)
                } else {
                    (p.0, p.1)
                }
            })
            .collect();
        flat.extend(registry::state_id(info.name, props).map(|s| (*c, s)));
    }
    plan.finish.extend(flat);
}

// ------------------------------------------------------------------------------------ comparing states

/// Set by the neighbours or by use, not by how the block was placed: never counts as a difference (`Schem.norm`).
fn derived(block: &str, prop: &str) -> bool {
    if matches!(
        prop,
        "waterlogged"
            | "distance"
            | "persistent"
            | "snowy"
            | "lit"
            | "triggered"
            | "enabled"
            | "occupied"
            | "power"
            | "powered"
            | "extended"
            | "attached"
            | "disarmed"
            | "age"
            | "stage"
            | "inverted"
            | "crafting"
            | "sculk_sensor_phase"
    ) {
        return true;
    }
    if (block.ends_with("rail") && prop == "shape") || (block == "bamboo" && prop == "leaves") {
        return true;
    }
    if matches!(
        (block, prop),
        ("pointed_dripstone", "thickness") | ("scaffolding", "bottom")
    ) {
        return true;
    }
    let connects = matches!(
        block,
        "redstone_wire"
            | "tripwire"
            | "chorus_plant"
            | "mushroom_stem"
            | "brown_mushroom_block"
            | "red_mushroom_block"
    ) || block == "iron_bars"
        || block.ends_with("fence")
        || block.ends_with("_pane")
        || block.ends_with("_bars")
        || block.ends_with("_wall");
    let config = matches!(block, "repeater" | "comparator" | "note_block")
        || block.contains("door")
        || block.ends_with("chest")
        || block.ends_with("fence_gate");
    (connects && matches!(prop, "north" | "east" | "south" | "west" | "up" | "down"))
        || (block.ends_with("stairs") && prop == "shape")
        || (block.ends_with("chest") && prop == "type")
        || (block.ends_with("fence_gate") && prop == "in_wall")
        || (config
            && (matches!(
                prop,
                "delay" | "locked" | "mode" | "note" | "instrument" | "open"
            ) || (prop == "hinge" && !block.ends_with("_door"))))
}

/// The state with every derived property at its default, so equal ids mean equal blocks.
pub fn norm(state: u32) -> u32 {
    let name = registry::block_info(state).name;
    let vals = registry::state_values(state);
    if vals.is_empty() {
        return state;
    }
    registry::state_id(name, vals.into_iter().filter(|(k, _)| !derived(name, k))).unwrap_or(state)
}

/// A block that placing alone may not make right: `finish` looks at it once the build stands.
pub(crate) fn needs_finish(state: u32) -> bool {
    let name = registry::block_info(state).name;
    name.ends_with("copper_bulb")
        || matches!(
            name,
            "repeater" | "comparator" | "note_block" | "lever" | "daylight_detector"
        )
        || name.ends_with("rail")
        || is_chest(name)
        || clicks_open(name)
        || (value(state, "waterlogged") == Some("true") && registry::block_info(state).is_solid())
}

pub fn is_chest(name: &str) -> bool {
    name.ends_with("chest") && name != "ender_chest"
}

/// Doors, trapdoors and gates a hand opens.
fn clicks_open(name: &str) -> bool {
    (name.ends_with("door") || name.ends_with("fence_gate")) && !name.starts_with("iron_")
}

/// The cell of a double chest's other half, seen from this one. None: a single chest.
pub fn other_half(state: u32) -> Option<Pos> {
    let (x, _, z) = step(dir(value(state, "facing")?)?);
    match value(state, "type")? {
        // clockwise of the front, and against it
        "left" => Some((-z, 0, x)),
        "right" => Some((z, 0, -x)),
        _ => None,
    }
}

/// What a block that stands still needs to be as the schematic has it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Finish {
    Done,
    /// So many clicks with the hand, looking this way (a gate turns to who opens it).
    Click(u32, Option<[f32; 2]>),
    Water,
    /// Out again, and placed anew.
    Again,
    /// The power off it and on again (see feeder).
    Pulse,
}

/// `at`: the block at an offset from the cell. The same block must stand there already.
pub fn finish(is: u32, want: u32, at: impl Fn(Pos) -> u32) -> Finish {
    let name = registry::block_info(want).name;
    let differs = |k: &str| value(is, k) != value(want, k);
    let n = |s: u32, k: &str| value(s, k).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let turns = |k: &str, count: u32| (n(want, k) + count - n(is, k)) % count;
    match name {
        "repeater" if differs("delay") => return Finish::Click(turns("delay", 4), None),
        "note_block" if differs("note") => return Finish::Click(turns("note", 25), None),
        "comparator" if differs("mode") => return Finish::Click(1, None),
        "daylight_detector" if differs("inverted") => return Finish::Click(1, None),
        "lever" if differs("powered") => return Finish::Click(1, None),
        _ => {}
    }
    // (redstone holds a powered one as it is)
    if clicks_open(name) && differs("open") && value(is, "powered") != Some("true") {
        return Finish::Click(1, value(want, "facing").and_then(dir).map(look));
    }
    if is_chest(name) && differs("type") {
        let single = |s: u32| value(s, "type") == Some("single");
        // the other half is still to come, and joins this one when it does
        let waits = single(is)
            && other_half(want).is_some_and(|o| {
                let o = at(o);
                registry::block_info(o).start_id != registry::block_info(want).start_id
                    || value(o, "facing") != value(want, "facing")
                    || !single(o)
            });
        return if waits { Finish::Done } else { Finish::Again };
    }
    if name.ends_with("rail") && differs("shape") {
        return Finish::Again;
    }
    if value(want, "waterlogged") == Some("true") && differs("waterlogged") {
        return Finish::Water;
    }
    if remembers(is, want) {
        return if value(is, "powered") == Some("true") {
            Finish::Pulse
        } else {
            Finish::Again
        };
    }
    Finish::Done
}

/// A copper bulb that signals lit or put out while its circuit was being built, and that stays so. (Six of them hold what a
/// calculator does, and it came up with another operation each time it was built.) A new one is dark without power and lit
/// with it, and each time the power comes on it changes.
pub fn remembers(is: u32, want: u32) -> bool {
    registry::block_info(is).start_id == registry::block_info(want).start_id
        && registry::block_info(want).name.ends_with("copper_bulb")
        && value(is, "powered") == value(want, "powered")
        && value(is, "lit") != value(want, "lit")
        && (value(is, "powered") == Some("true") || value(want, "lit") == Some("false"))
}

/// The repeater, comparator, torch or wire that powers this block: taken out and put back, the power goes off it and on.
pub fn feeder(c: Pos, at: impl Fn(Pos) -> u32) -> Option<Pos> {
    [
        (1, 0, 0),
        (-1, 0, 0),
        (0, 0, 1),
        (0, 0, -1),
        (0, 1, 0),
        (0, -1, 0),
    ]
    .into_iter()
    .find_map(|d| {
        let q = (c.0 + d.0, c.1 + d.1, c.2 + d.2);
        let s = at(q);
        // (a repeater's front is where its power comes from)
        let faces = |k: &str| value(s, k).and_then(dir).map(step) == Some(d);
        let on = match registry::block_info(s).name {
            "repeater" | "comparator" => value(s, "powered") == Some("true") && faces("facing"),
            "redstone_torch" => d.1 <= 0 && value(s, "lit") == Some("true"),
            "redstone_wall_torch" => value(s, "lit") == Some("true"),
            "redstone_wire" => {
                let to = match d {
                    (1, 0, 0) => "west",
                    (-1, 0, 0) => "east",
                    (0, 0, 1) => "north",
                    (0, 0, -1) => "south",
                    _ => "",
                };
                d.1 >= 0
                    && value(s, "power") != Some("0")
                    && (d.1 == 1 || value(s, to) != Some("none"))
            }
            _ => false,
        };
        on.then_some(q)
    })
}

/// A fluid the schematic wants a source of, and the bucket for it. (A bubble column is water over soul sand or magma.)
pub fn source(want: u32) -> Option<&'static str> {
    match registry::block_info(want).name {
        "bubble_column" => Some("water_bucket"),
        "water" if value(want, "level") == Some("0") => Some("water_bucket"),
        "lava" if value(want, "level") == Some("0") => Some("lava_bucket"),
        _ => None,
    }
}

pub fn same(world_state: u32, want: u32) -> bool {
    // (a bamboo is a sapling until the next one stands on it)
    if registry::block_info(world_state).name == "bamboo_sapling"
        && registry::block_info(want).name == "bamboo"
    {
        return true;
    }
    world_state == want
        || (registry::block_info(world_state).start_id == registry::block_info(want).start_id
            && norm(world_state) == want)
}

fn value(state: u32, prop: &str) -> Option<&'static str> {
    registry::state_values(state)
        .into_iter()
        .find(|(k, _)| *k == prop)
        .map(|(_, v)| v)
}

/// "bottom", "top" or "double" for a slab.
pub fn slab_type(state: u32) -> Option<&'static str> {
    if registry::block_info(state).name.ends_with("_slab") {
        value(state, "type")
    } else {
        None
    }
}

/// The same block with less of it than wanted (one slab of a double, fewer snow layers or candles): one more click
/// on the block itself adds to it.
pub fn unfinished(world_state: u32, want: u32) -> bool {
    let (is, w) = (
        registry::block_info(world_state),
        registry::block_info(want),
    );
    if is.start_id != w.start_id || world_state == want {
        return false;
    }
    if w.name.ends_with("_slab") {
        return value(want, "type") == Some("double");
    }
    [
        "layers",
        "candles",
        "pickles",
        "eggs",
        "flower_amount",
        "segment_amount",
    ]
    .iter()
    .any(|k| {
        let n = |s| value(s, k).and_then(|v| v.parse::<u32>().ok());
        matches!((n(world_state), n(want)), (Some(a), Some(b)) if a < b)
    })
}

/// The half another half brings along (a door's top, a bed's head): never placed itself.
pub fn comes_along(state: u32) -> bool {
    let name = registry::block_info(state).name;
    (name.ends_with("_door") && value(state, "half") == Some("upper"))
        || (name.ends_with("_bed") && value(state, "part") == Some("head"))
        || (matches!(name, "tall_grass" | "large_fern" | "sunflower" | "lilac" | "rose_bush" | "peony")
            && value(state, "half") == Some("upper"))
        // a piston's arm comes with its power
        || matches!(name, "piston_head" | "moving_piston")
}

/// The item that places the block; None when no item does.
pub fn item_for(state: u32) -> Option<String> {
    let name = registry::block_info(state).name;
    let item = match name {
        "redstone_wire" => "redstone".to_owned(),
        "tripwire" => "string".to_owned(),
        "wheat" => "wheat_seeds".to_owned(),
        "beetroots" => "beetroot_seeds".to_owned(),
        "carrots" => "carrot".to_owned(),
        "potatoes" => "potato".to_owned(),
        "cocoa" => "cocoa_beans".to_owned(),
        "kelp_plant" => "kelp".to_owned(),
        "bamboo_sapling" => "bamboo".to_owned(),
        _ => name
            .replace("wall_hanging_", "hanging_")
            .replace("wall_", ""),
    };
    let item = if registry::find_item_by_name(name).is_some() {
        name.to_owned()
    } else {
        item
    };
    registry::find_item_by_name(&item).map(|i| i.name.to_owned())
}

/// Hangs on or stands on another block: built after the blocks it needs.
pub fn is_attached(state: u32) -> bool {
    let b = registry::block_info(state);
    (b.is_passable() && !b.is_fluid())
        || b.name.ends_with("_door")
        || b.name.ends_with("_bed")
        || b.name.ends_with("lantern")
        || b.name == "ladder"
        || b.name.ends_with("carpet")
}

/// Stands on the block under it and nowhere else: clicked onto a wall with the floor still to come the server refuses it.
pub fn stands(state: u32) -> bool {
    let b = registry::block_info(state);
    let name = b.name;
    if name.ends_with("_door") {
        return value(state, "half") != Some("upper");
    }
    if name.ends_with("carpet")
        || name.ends_with("rail")
        || name.ends_with("candle")
        || matches!(
            name,
            "repeater" | "comparator" | "snow" | "cake" | "sea_pickle" | "cactus" | "bamboo"
        )
    {
        return true;
    }
    let hangs = name.contains("wall_")
        || name.contains("hanging")
        || name.contains("vine")
        || name.ends_with("lichen")
        || name.ends_with("_vein")
        || matches!(
            name,
            "cobweb"
                | "tripwire"
                | "tripwire_hook"
                | "spore_blossom"
                | "resin_clump"
                | "fire"
                | "lily_pad"
                | "light"
                | "structure_void"
                | "cocoa"
        );
    b.is_passable() && !b.is_air() && !b.is_fluid() && !hangs && value(state, "face").is_none()
}

// --------------------------------------------------------------------------------- how to click for a state

/// One way to click: on `face` of the block on the other side of it, at height `y` of that block, looking `look`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Click {
    pub face: Direction,
    /// Height of the clicked point on a side face (0..1): the lower or upper half decides slabs and stairs.
    pub y: f32,
    /// Yaw and pitch the server should see; None: at the clicked point.
    pub look: Option<[f32; 2]>,
    /// Where on a top or bottom face (x, z): the side of a door its hinge is on.
    pub spot: [f32; 2],
}

const MIDDLE: [f32; 2] = [0.5, 0.5];

/// Where to click under a door for its hinge.
fn hinge_spot(want: u32) -> [f32; 2] {
    let right = value(want, "hinge") == Some("right");
    match (value(want, "facing"), right) {
        (Some("north"), true) | (Some("south"), false) => [0.8, 0.5],
        (Some("north"), false) | (Some("south"), true) => [0.2, 0.5],
        (Some("east"), true) | (Some("west"), false) => [0.5, 0.8],
        (Some("east"), false) | (Some("west"), true) => [0.5, 0.2],
        _ => MIDDLE,
    }
}

fn dir(name: &str) -> Option<Direction> {
    Some(match name {
        "north" => Direction::North,
        "south" => Direction::South,
        "west" => Direction::West,
        "east" => Direction::East,
        "up" => Direction::Up,
        "down" => Direction::Down,
        _ => return None,
    })
}

fn opposite(d: Direction) -> Direction {
    match d {
        Direction::North => Direction::South,
        Direction::South => Direction::North,
        Direction::West => Direction::East,
        Direction::East => Direction::West,
        Direction::Up => Direction::Down,
        Direction::Down => Direction::Up,
    }
}

pub fn step(d: Direction) -> Pos {
    match d {
        Direction::North => (0, 0, -1),
        Direction::South => (0, 0, 1),
        Direction::West => (-1, 0, 0),
        Direction::East => (1, 0, 0),
        Direction::Up => (0, 1, 0),
        Direction::Down => (0, -1, 0),
    }
}

fn look(d: Direction) -> [f32; 2] {
    match d {
        Direction::South => [0.0, 0.0],
        Direction::West => [90.0, 0.0],
        Direction::North => [180.0, 0.0],
        Direction::East => [-90.0, 0.0],
        Direction::Up => [0.0, -90.0],
        Direction::Down => [0.0, 90.0],
    }
}

/// The clicks for a rail: on the block under it, looking along it. Curves and slopes come from the rails beside it.
pub fn rail_clicks(want: u32) -> Vec<Click> {
    let along = match value(want, "shape") {
        Some("east_west" | "ascending_east" | "ascending_west") => Direction::East,
        _ => Direction::South,
    };
    vec![Click {
        face: Direction::Up,
        y: 0.5,
        look: Some(look(along)),
        spot: MIDDLE,
    }]
}

/// The clicks that should give `want`, the likeliest first. What a click gives is decided by the server: the build
/// compares the block that came and tries the next one.
pub fn clicks(want: u32) -> Vec<Click> {
    use Direction::*;
    let name = registry::block_info(want).name;
    let facing = value(want, "facing").and_then(dir);
    let sides = [North, South, West, East];
    // the height on a side face, and the faces, for the half wanted
    let upper = matches!(value(want, "type").or(value(want, "half")), Some("top"));
    let lower = matches!(
        value(want, "type").or(value(want, "half")),
        Some("bottom" | "double")
    );
    let y = if upper {
        0.75
    } else if lower {
        0.25
    } else {
        0.5
    };
    let mut faces: Vec<Direction> = if upper {
        vec![Down]
    } else if lower {
        vec![Up]
    } else {
        vec![Up, Down]
    };
    faces.extend(sides);
    if let Some(a) = value(want, "axis") {
        faces = match a {
            "x" => vec![East, West],
            "z" => vec![South, North],
            _ => vec![Up, Down],
        };
    }
    let on_wall = name.contains("wall_")
        || matches!(
            name,
            "ladder" | "tripwire_hook" | "end_rod" | "lightning_rod"
        )
        || name.ends_with("lightning_rod")
        || name.ends_with("shulker_box")
        || name.starts_with("amethyst")
        || name.ends_with("amethyst_bud");
    match value(want, "face") {
        Some("floor") => faces = vec![Up],
        Some("ceiling") => faces = vec![Down],
        Some("wall") => faces = facing.into_iter().collect(),
        _ => {}
    }
    match value(want, "hanging") {
        Some("true") => faces = vec![Down],
        Some("false") if name.ends_with("lantern") => faces = vec![Up],
        _ => {}
    }
    if on_wall && value(want, "face").is_none() {
        if let Some(f) = facing {
            faces = vec![f];
        }
    }
    if stands(want) {
        faces = vec![Up];
    }
    if name == "hopper" {
        faces = match facing {
            Some(Down) | None => vec![Up, Down],
            Some(f) => vec![opposite(f)],
        };
    }
    let spot = if name.ends_with("_door") {
        hinge_spot(want)
    } else {
        MIDDLE
    };
    let looks: Vec<Option<[f32; 2]>> =
        if let Some(r) = value(want, "rotation").and_then(|r| r.parse::<f32>().ok()) {
            let deg = r * 22.5;
            vec![Some([deg - 180.0, 0.0]), Some([deg, 0.0])]
        } else if let Some((front, top)) = value(want, "orientation")
            .and_then(|o| o.split_once('_'))
            .and_then(|(f, t)| Some((dir(f)?, dir(t)?)))
        {
            // a crafter faces the player; one that faces up or down has its top away from the player, or towards
            let [_, pitch] = look(opposite(front));
            let ahead = match front {
                Direction::Up => top,
                Direction::Down => opposite(top),
                f => opposite(f),
            };
            vec![Some([look(ahead)[0], pitch])]
        } else if let Some(f) = facing.filter(|_| !on_wall && name != "hopper") {
            // stairs, doors, beds, gates and campfires face where the player looks; the rest face the player
            let along = name.ends_with("stairs")
                || name.ends_with("door") && !name.ends_with("trapdoor")
                || name.ends_with("_bed")
                || name.ends_with("fence_gate")
                || name.ends_with("campfire")
                || name == "observer"
                || value(want, "face") == Some("floor")
                || value(want, "face") == Some("ceiling");
            let (a, b) = if name.ends_with("anvil") {
                // across the look
                let (x, _, z) = step(f);
                let left = [North, South, West, East]
                    .into_iter()
                    .find(|d| step(*d) == (z, 0, -x))
                    .unwrap_or(f);
                (left, opposite(left))
            } else if along || name == "calibrated_sculk_sensor" {
                (f, opposite(f))
            } else {
                (opposite(f), f)
            };
            vec![Some(look(a)), Some(look(b))]
        } else {
            vec![None]
        };
    let mut out = Vec::new();
    for l in looks {
        for &face in &faces {
            // a trapdoor clicked on a side faces that side, whatever the player looks at
            if name.ends_with("trapdoor") && sides.contains(&face) && Some(face) != facing {
                continue;
            }
            out.push(Click {
                face,
                y,
                look: l,
                spot,
            });
        }
    }
    out
}

/// A block without a body that still takes a click on its side: what is placed goes beside it. Only for a block that holds by
/// itself; a sign hangs on another sign too.
pub fn takes_click(on: &str, want: u32) -> bool {
    let sign = on.ends_with("_sign");
    if registry::block_info(want).name.ends_with("wall_sign") {
        return sign;
    }
    if registry::block_info(want).name == "bamboo" {
        return on == "bamboo_sapling";
    }
    if on == "tripwire" {
        return registry::block_info(want).name.ends_with("carpet");
    }
    !is_attached(want)
        && !stands(want)
        && (sign
            || on.ends_with("rail")
            || on.ends_with("torch")
            || on.ends_with("_button")
            || on.ends_with("pressure_plate")
            || matches!(on, "lever" | "redstone_wire" | "tripwire_hook"))
}

/// Turns by the player's head, not the body: the server moves that with the player's next tick only, so the look has to be
/// there before the click.
pub fn turns_by_head(name: &str) -> bool {
    matches!(
        name,
        "observer" | "piston" | "sticky_piston" | "dispenser" | "dropper" | "barrel" | "crafter"
    ) || name.ends_with("command_block")
}

/// The block opens or switches when clicked: the click needs the player to sneak.
pub fn opens(name: &str) -> bool {
    matches!(
        name,
        "crafting_table" | "furnace" | "blast_furnace" | "smoker" | "barrel" | "dispenser" | "dropper" | "hopper" | "lever" | "repeater"
            | "comparator" | "note_block" | "enchanting_table" | "brewing_stand" | "beacon" | "loom" | "cartography_table" | "stonecutter"
            | "grindstone" | "smithing_table" | "lectern" | "jukebox" | "crafter" | "daylight_detector" | "cake" | "flower_pot" | "respawn_anchor"
            | "beehive" | "bee_nest" | "chain_command_block" | "command_block" | "structure_block" | "dragon_egg" | "cauldron" | "candle"
            | "composter" | "chiseled_bookshelf" | "decorated_pot" | "bell" | "redstone_wire"
            // (without sneaking a click on its top goes on sideways)
            | "scaffolding"
    ) || name.ends_with("chest")
        || name.ends_with("shulker_box")
        || name.ends_with("anvil")
        || name.ends_with("door")
        || name.ends_with("fence_gate")
        || name.ends_with("_button")
        || name.ends_with("_bed")
        || name.ends_with("_sign")
        || name.ends_with("_shelf")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn s(name: &str, props: &[(&str, &str)]) -> u32 {
        registry::state_id(name, props.iter().copied()).unwrap()
    }

    fn put(out: &mut Vec<u8>, kind: u8, name: &str) {
        out.push(kind);
        out.extend((name.len() as u16).to_be_bytes());
        out.extend(name.as_bytes());
    }

    fn xyz(out: &mut Vec<u8>, name: &str, v: [i32; 3]) {
        put(out, 10, name);
        for (k, n) in ["x", "y", "z"].iter().zip(v) {
            put(out, 3, k);
            out.extend(n.to_be_bytes());
        }
        out.push(0);
    }

    /// A one-region .litematic, base64.
    pub fn litematic(
        size: [i32; 3],
        palette: &[(&str, &[(&str, &str)])],
        blocks: &[u64],
    ) -> String {
        use std::io::Write;
        let mut o = Vec::new();
        put(&mut o, 10, "");
        put(&mut o, 10, "Regions");
        put(&mut o, 10, "main");
        xyz(&mut o, "Position", [0, 0, 0]);
        xyz(&mut o, "Size", size);
        put(&mut o, 9, "BlockStatePalette");
        o.push(10);
        o.extend((palette.len() as i32).to_be_bytes());
        for (name, props) in palette {
            put(&mut o, 8, "Name");
            o.extend((name.len() as u16).to_be_bytes());
            o.extend(name.as_bytes());
            put(&mut o, 10, "Properties");
            for (k, v) in *props {
                put(&mut o, 8, k);
                o.extend((v.len() as u16).to_be_bytes());
                o.extend(v.as_bytes());
            }
            o.extend([0, 0]);
        }
        let per = (32 - (palette.len().max(2) as u32 - 1).leading_zeros()).max(2) as usize;
        let mut longs = vec![0u64; (blocks.len() * per).div_ceil(64)];
        for (i, b) in blocks.iter().enumerate() {
            let (a, off) = ((i * per) >> 6, (i * per) & 63);
            longs[a] |= b << off;
            if off + per > 64 {
                longs[a + 1] |= b >> (64 - off);
            }
        }
        put(&mut o, 12, "BlockStates");
        o.extend((longs.len() as i32).to_be_bytes());
        for l in longs {
            o.extend(l.to_be_bytes());
        }
        o.extend([0, 0, 0]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&o).unwrap();
        crate::fleet::base64_encode(&gz.finish().unwrap())
    }

    #[test]
    fn state_ids_round_trip() {
        for (name, props) in [
            ("oak_stairs", vec![("facing", "east"), ("half", "top")]),
            ("oak_log", vec![("axis", "x")]),
            ("stone", vec![]),
        ] {
            let id = s(name, &props);
            assert_eq!(registry::block_info(id).name, name);
            for p in props {
                assert!(registry::state_values(id).contains(&p));
            }
        }
        // a block's default, and a property the block does not have
        assert_eq!(value(s("oak_log", &[("facing", "up")]), "axis"), Some("y"));
    }

    #[test]
    fn turns_match_minecraft() {
        let t = Turn::new("CLOCKWISE_90", "NONE");
        assert_eq!((t.xz(1, 0), t.facing("north")), ((0, 1), "east"));
        assert_eq!(
            value(t.state(s("oak_log", &[("axis", "x")])), "axis"),
            Some("z")
        );
        assert_eq!(Turn::new("NONE", "LEFT_RIGHT").facing("north"), "south");
        assert_eq!(Turn::new("NONE", "FRONT_BACK").facing("north"), "north");
        assert_eq!(
            value(t.state(s("oak_sign", &[("rotation", "15")])), "rotation"),
            Some("3")
        );
    }

    #[test]
    fn places_a_turned_schematic_in_the_world() {
        // 3 x 1 x 2: stone, stairs to the east, air / air, air, a block this version does not have
        let data = litematic(
            [3, 1, 2],
            &[
                ("minecraft:air", &[]),
                ("minecraft:stone", &[]),
                ("minecraft:oak_stairs", &[("facing", "east")]),
                ("minecraft:no_such_block", &[]),
            ],
            &[1, 2, 0, 0, 0, 3],
        );
        let mut p = Project::default();
        p.embedded_schematics.push(EmbeddedSchematic {
            name: "hut".into(),
            origin: [100, 64, 100],
            rotation: "CLOCKWISE_90".into(),
            mirror: "NONE".into(),
            enabled: true,
            data_base64: Some(data),
            ..Default::default()
        });
        let plan = plan(&p, Some("HUT")).unwrap();
        assert_eq!(plan.cells[&(100, 64, 100)], s("stone", &[]));
        assert!(same(
            s(
                "oak_stairs",
                &[("facing", "south"), ("shape", "inner_left")]
            ),
            plan.cells[&(100, 64, 101)]
        ));
        assert!(!same(
            s("oak_stairs", &[("facing", "east")]),
            plan.cells[&(100, 64, 101)]
        ));
        assert_eq!((plan.cells.len(), plan.notes.len()), (5, 1));
        assert!(super::plan(&p, Some("tower")).is_err());
    }

    #[test]
    fn a_cut_or_wrong_file_is_an_error_not_a_panic() {
        assert!(decode(b"not gzip").is_err());
        let good = crate::fleet::base64_decode(&litematic(
            [2, 1, 1],
            &[("minecraft:stone", &[])],
            &[0, 0],
        ))
        .unwrap();
        let raw = crate::fleet::gunzip(&good, 1 << 20).unwrap();
        for n in 0..raw.len() {
            let mut r = Reader(&raw[3..n.max(3)]);
            assert!(r.payload(10, 0).is_err(), "cut at {n}");
        }
    }

    #[test]
    fn clicks_choose_face_height_and_look() {
        let c = clicks(s("oak_log", &[("axis", "x")]));
        assert!(
            c.iter()
                .all(|c| matches!(c.face, Direction::East | Direction::West))
        );
        let c = clicks(s("oak_stairs", &[("facing", "west"), ("half", "top")]))[0];
        assert_eq!((c.face, c.look), (Direction::Down, Some([90.0, 0.0])));
        let c = clicks(s("furnace", &[("facing", "west")]))[0];
        assert_eq!(c.look, Some([-90.0, 0.0]));
        assert_eq!(
            clicks(s("wall_torch", &[("facing", "north")]))[0].face,
            Direction::North
        );
        assert_eq!(
            item_for(s("oak_wall_sign", &[])).as_deref(),
            Some("oak_sign")
        );
        assert_eq!(
            item_for(s("cobblestone_wall", &[])).as_deref(),
            Some("cobblestone_wall")
        );
    }

    #[test]
    fn rails_and_chest_halves_turn_too() {
        let quarter = Turn {
            quarters: 1,
            mirror: 0,
        };
        let shape = |v| s("rail", &[("shape", v)]);
        assert_eq!(quarter.state(shape("north_south")), shape("east_west"));
        assert_eq!(
            quarter.state(shape("ascending_north")),
            shape("ascending_east")
        );
        assert_eq!(quarter.state(shape("south_east")), shape("south_west"));
        let flipped = Turn {
            quarters: 0,
            mirror: 2,
        };
        let chest = |f, t| s("chest", &[("facing", f), ("type", t)]);
        assert_eq!(
            flipped.state(chest("north", "left")),
            chest("north", "right")
        );
    }

    #[test]
    fn a_rail_goes_up_only_to_a_rail() {
        let up = s("rail", &[("shape", "ascending_east")]);
        let mut plan = Plan::default();
        plan.finish.insert((0, 64, 0), up);
        plan.cells.insert((0, 64, 0), up);
        plan.cells.insert((1, 64, 0), s("stone", &[]));
        plan.cells
            .insert((1, 65, 0), s("rail", &[("shape", "east_west")]));
        flatten_cut_rails(&mut plan);
        assert_eq!(plan.finish[&(0, 64, 0)], up);
        plan.cells.remove(&(1, 65, 0));
        flatten_cut_rails(&mut plan);
        assert_eq!(
            plan.finish[&(0, 64, 0)],
            s("rail", &[("shape", "east_west")])
        );
    }

    #[test]
    fn what_a_standing_block_still_needs() {
        let air = |_: Pos| 0;
        let rep = |d| s("repeater", &[("delay", d)]);
        assert_eq!(finish(rep("4"), rep("1"), air), Finish::Click(1, None));
        assert_eq!(finish(rep("1"), rep("4"), air), Finish::Click(3, None));
        assert_eq!(
            finish(
                s("note_block", &[("note", "24")]),
                s("note_block", &[("note", "2")]),
                air
            ),
            Finish::Click(3, None)
        );
        assert_eq!(finish(rep("2"), rep("2"), air), Finish::Done);
        let gate = |o| s("oak_fence_gate", &[("facing", "east"), ("open", o)]);
        assert_eq!(
            finish(gate("false"), gate("true"), air),
            Finish::Click(1, Some(look(Direction::East)))
        );
        let wet = |w| s("oak_leaves", &[("waterlogged", w)]);
        assert_eq!(finish(wet("false"), wet("true"), air), Finish::Water);
    }

    #[test]
    fn a_double_chest_waits_for_its_half_and_then_joins_it() {
        let chest = |t| s("chest", &[("facing", "north"), ("type", t)]);
        // facing north, the left half has the other one in the east
        assert_eq!(other_half(chest("left")), Some((1, 0, 0)));
        assert_eq!(other_half(chest("right")), Some((-1, 0, 0)));
        assert_eq!(finish(chest("single"), chest("left"), |_| 0), Finish::Done);
        assert_eq!(
            finish(chest("single"), chest("left"), |_| chest("single")),
            Finish::Again
        );
        assert_eq!(
            finish(chest("left"), chest("left"), |_| chest("right")),
            Finish::Done
        );
        assert_eq!(
            finish(chest("left"), chest("single"), |_| chest("right")),
            Finish::Again
        );
    }

    #[test]
    fn a_door_is_clicked_on_its_hinge_side() {
        let door = |h| {
            clicks(s(
                "oak_door",
                &[("facing", "north"), ("half", "lower"), ("hinge", h)],
            ))[0]
                .spot
        };
        assert!(door("right")[0] > 0.5 && door("left")[0] < 0.5);
    }

    #[test]
    fn what_stands_on_the_floor_is_not_clicked_onto_a_wall() {
        let ups = |st| {
            clicks(st)
                .iter()
                .all(|c| c.face as u8 == Direction::Up as u8)
        };
        for n in [
            "redstone_wire",
            "repeater",
            "torch",
            "short_grass",
            "white_carpet",
            "stone_pressure_plate",
            "snow",
        ] {
            assert!(ups(s(n, &[])), "{n}");
        }
        for (n, p) in [
            ("wall_torch", ("facing", "east")),
            ("ladder", ("facing", "east")),
            ("lever", ("face", "wall")),
            ("stone", ("", "")),
        ] {
            let st = if p.0.is_empty() {
                s(n, &[])
            } else {
                s(n, &[p])
            };
            assert!(!ups(st), "{n}");
        }
    }

    #[test]
    fn an_anvil_stands_across_the_look() {
        // looking west it faces north
        assert_eq!(
            clicks(s("anvil", &[("facing", "north")]))[0].look,
            Some(look(Direction::West))
        );
        assert_eq!(
            clicks(s("anvil", &[("facing", "east")]))[0].look,
            Some(look(Direction::North))
        );
    }
}
