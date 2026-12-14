//! Block states -> the look of each side (backlog A3). The old path took the first variant of a
//! blockstate for every state of a block; here the model(s) a state really uses are found, rotated
//! like the game does and looked at from the six sides (see `model.rs`).
//!
//! Only the properties that decide the model matter (a piston's `facing`, a rail's `shape`, not a
//! chest's `waterlogged`). [`state_key`](crate::BlockPalette::state_key) turns a block state into
//! `name[prop=value,...]` with just those properties, so the extractor can tell the states apart
//! without carrying every property of the world around.

use super::*;
use crate::engine::{json_scalar, parse_variant_key, pick_variant, Condition};
use crate::jar::block_tint;
use crate::model::{plane_footprints, render_side, Dir, ElFace, Element, ModelData, Part, Sprite};
use std::collections::{BTreeMap, BTreeSet};

/// How much of the block-state looks a palette computes (it costs time: about 2 s for all).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum StateDetail {
    /// Only which properties matter (state keys): enough for extraction and flat maps.
    #[default]
    Keys,
    /// Also the top of every state: textured maps.
    Tops,
    /// All six sides: slices.
    Sides,
}

/// Property names with the values the blockstate file mentions for them (sorted).
pub(super) type Relevant = Vec<(String, Vec<String>)>;

/// Crossed planes through the middle of the cell (grass, flowers, saplings), as opposed to the
/// planes of a field (wheat), which sit off the middle.
fn is_cross(parts: &[Part]) -> bool {
    let mut any = false;
    for e in parts.iter().flat_map(|p| p.model.elements.iter()) {
        let mid = |a: usize| (e.from[a] - e.to[a]).abs() < 1e-3 && (e.from[a] - 8.0).abs() < 0.1;
        if !(mid(0) || mid(2)) {
            return false;
        }
        any = true;
    }
    any
}

/// The parts without the block rotation: the front of a plane that the rotation turned to stand
/// edge on (a ladder facing east) is still its picture.
fn unturned(parts: &[Part]) -> Vec<Part> {
    parts
        .iter()
        .map(|p| Part {
            model: p.model.clone(),
            x: 0,
            y: 0,
            uvlock: p.uvlock,
        })
        .collect()
}

/// Planes that lie against the edge of the cell (a ladder, a vine, glow lichen) seen from above
/// are thin lines along that edge, in the colour of the front. `None` for other plants.
fn edge_strips_from_above(parts: &[Part], front: &Sprite) -> Option<Sprite> {
    let planes = plane_footprints(parts)?;
    if planes
        .iter()
        .any(|&(_, pos, _, _)| (pos - 8.0).abs() <= 6.0)
    {
        return None;
    }
    let n = front.size;
    let (mut sum, mut cnt) = ([0u32; 3], 0u32);
    for p in front.rgba.iter().filter(|p| p[3] >= 128) {
        for k in 0..3 {
            sum[k] += p[k] as u32;
        }
        cnt += 1;
    }
    if cnt == 0 {
        return None;
    }
    let colour = [
        (sum[0] / cnt) as u8,
        (sum[1] / cnt) as u8,
        (sum[2] / cnt) as u8,
        255,
    ];
    let mut rgba = vec![[0u8; 4]; n * n];
    let thick = (n / 8).max(1);
    let tex = |v: f32| ((v / 16.0 * n as f32).round() as isize).clamp(0, n as isize) as usize;
    for (along_x, pos, a, b) in planes {
        let c = tex(pos);
        // the strip sits on the cell's side of the plane, inside the cell
        let (t0, t1) = if pos > 8.0 {
            (c.saturating_sub(thick), c.max(1))
        } else {
            (c.min(n - 1), (c + thick).min(n))
        };
        for t in t0..t1.max(t0 + 1).min(n) {
            for s in tex(a)..tex(b).max(tex(a) + 1).min(n) {
                let (x, y) = if along_x { (s, t) } else { (t, s) };
                rgba[y * n + x] = colour;
            }
        }
    }
    Some(Sprite {
        size: n,
        rgba,
        tinted: front.tinted,
    })
}

/// What a plant's front looks like from straight above: its two crossed planes are seen edge on,
/// two diagonal lines, and what is nearest the viewer is the top of each column of the picture
/// (the flower head, the blade tips). The stem and the lower blades are hidden behind them.
pub(super) fn crossed_from_above(front: &Sprite) -> Sprite {
    let n = front.size;
    let mut rgba = vec![[0u8; 4]; n * n];
    for x in 0..n {
        let Some(top) = (0..n).find(|&y| front.rgba[y * n + x][3] >= 128) else {
            continue;
        };
        let px = front.rgba[top * n + x];
        // the line is a little thicker than a texel, so that it reads at map scale
        let grow: &[(usize, usize)] = if n >= 8 {
            &[(0, 0), (1, 0), (0, 1)]
        } else {
            &[(0, 0)]
        };
        for (cx, cy) in [(x, x), (x, n - 1 - x)] {
            for &(dx, dy) in grow {
                let (cx, cy) = ((cx + dx).min(n - 1), (cy + dy).min(n - 1));
                rgba[cy * n + cx] = px;
            }
        }
    }
    Sprite {
        size: n,
        rgba,
        tinted: front.tinted,
    }
}

/// Most state combinations enumerated for one block (a redstone wire has 256).
const MAX_COMBOS: usize = 2048;

/// What differs from the old single-texture lookup for one side of one block state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaceLook {
    /// Index into [`BlockPalette::textures`].
    pub slot: u32,
    /// Biome tint of the face (`Tint::None` also for the fixed tints, see `mul`).
    pub tint: Tint,
    /// Fixed colour multiplier (spruce leaves, lily pads); `[255; 3]` = none.
    pub mul: [u8; 3],
}

/// Sides of a block state that look different from what the block's name alone says.
#[derive(Clone, Debug, Default)]
pub struct StateLook {
    /// Indexed by `Dir as usize`; `None` = the old lookup is right for that side.
    pub faces: [Option<FaceLook>; 6],
    /// Average colour of the top, for cells that have no texture.
    pub color: Option<[u8; 3]>,
}

pub(super) struct StateBuild {
    /// Skipped blocks that are flat decals lying on the surface (rails, redstone wire).
    pub(super) overlay: std::collections::HashSet<String>,
    /// Solid blocks that are flat with holes (rails, pressure plates): the ground shows through.
    pub(super) holey: std::collections::HashSet<String>,
    pub(super) relevant: HashMap<String, Relevant>,
    pub(super) looks: HashMap<String, StateLook>,
    /// Textures `0..map_textures` are what a map needs (blocks and the tops of states); the rest
    /// are sides, only slices use them.
    pub(super) map_textures: usize,
}

fn vec3(v: &Value) -> Option<[f32; 3]> {
    let a = v.as_array()?;
    Some([
        a.first()?.as_f64()? as f32,
        a.get(1)?.as_f64()? as f32,
        a.get(2)?.as_f64()? as f32,
    ])
}

fn vec4(v: &Value) -> Option<[f32; 4]> {
    let a = v.as_array()?;
    Some([
        a.first()?.as_f64()? as f32,
        a.get(1)?.as_f64()? as f32,
        a.get(2)?.as_f64()? as f32,
        a.get(3)?.as_f64()? as f32,
    ])
}

fn collect_when(w: &Value, map: &mut BTreeMap<String, BTreeSet<String>>) {
    let Some(o) = w.as_object() else { return };
    for (k, v) in o {
        if k == "OR" || k == "AND" {
            for sub in v.as_array().into_iter().flatten() {
                collect_when(sub, map);
            }
        } else {
            for part in json_scalar(v).split('|') {
                map.entry(k.clone())
                    .or_default()
                    .insert(part.trim_start_matches('!').to_owned());
            }
        }
    }
}

/// Every combination of the relevant properties; a value the file does not mention is `*`.
fn combos(rel: &Relevant) -> Vec<Vec<(String, String)>> {
    let mut out: Vec<Vec<(String, String)>> = vec![Vec::new()];
    for (prop, values) in rel {
        let mut next = Vec::with_capacity(out.len() * (values.len() + 1));
        for c in &out {
            for v in values
                .iter()
                .map(String::as_str)
                .chain(std::iter::once("*"))
            {
                let mut c2 = c.clone();
                c2.push((prop.clone(), v.to_owned()));
                next.push(c2);
            }
        }
        out = next;
    }
    out
}

/// `name[prop=value,...]` (just `name` when there are no properties).
pub(super) fn key_of(name: &str, props: &[(String, String)]) -> String {
    if props.is_empty() {
        return name.to_owned();
    }
    let mut s = String::with_capacity(name.len() + 24);
    s.push_str(name);
    s.push('[');
    for (i, (p, v)) in props.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(p);
        s.push('=');
        s.push_str(v);
    }
    s.push(']');
    s
}

/// Colour data of a sprite as a texture.
fn sprite_stats(sp: &Sprite) -> TexStats {
    let (mut sa, mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64, 0u64);
    for &[r, g, b, a] in &sp.rgba {
        sa += a as u64;
        sr += r as u64 * a as u64;
        sg += g as u64 * a as u64;
        sb += b as u64 * a as u64;
    }
    let avg = |s: u64| {
        if sa == 0 {
            0
        } else {
            ((s as f64 / sa as f64) + 0.5) as u8
        }
    };
    TexStats {
        size: sp.size,
        rgba: sp.rgba.clone(),
        color: [avg(sr), avg(sg), avg(sb)],
        coverage: sa as f32 / (255.0 * sp.rgba.len().max(1) as f32),
    }
}

/// Texels under alpha 0 do not matter.
fn norm(p: [u8; 4]) -> [u8; 4] {
    if p[3] == 0 {
        [0; 4]
    } else {
        p
    }
}

fn content_hash(size: usize, rgba: &[[u8; 4]]) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325 ^ size as u64;
    for &p in rgba {
        for b in norm(p) {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        }
    }
    h
}

fn same_content(a: &TexStats, size: usize, rgba: &[[u8; 4]]) -> bool {
    a.size == size && a.rgba.iter().zip(rgba).all(|(&x, &y)| norm(x) == norm(y))
}

/// What a block looks like from above (see `top_class`).
enum Top {
    /// Nothing to see (no model).
    Nothing,
    /// Upright crossed planes without a top.
    Plane,
    /// Share (0..1) of the cell its top covers.
    Covers(f32),
}
/// Registry of the texture slots by content, so equal pictures share a slot.
/// The sprites of the six sides (`Dir as usize`) of one set of model parts.
type Sprites = [Option<Rc<Sprite>>; 6];

/// Identity of a set of parts: model, `x`, `y`, `uvlock` of each. The model is identified by
/// its address, so the memo keeps the models of every key alive: some are built on the fly
/// (chests, signs) and a freed one's address could be reused by a different model.
type PartsKey = Vec<(usize, u16, u16, bool)>;

struct Slots {
    by_hash: HashMap<u64, Vec<u32>>,
    by_sprite: HashMap<*const Sprite, u32>,
}

impl Jar {
    /// The elements of a model file with its textures resolved (child models win over parents).
    pub(super) fn model_data(&mut self, id: &str) -> Option<Rc<ModelData>> {
        let key = strip_ns(id).to_owned();
        if let Some(m) = self.models.get(&key) {
            return m.clone();
        }
        let mut textures: HashMap<String, String> = HashMap::new();
        let mut elements: Option<Vec<Value>> = None;
        let mut cur = key.clone();
        for _ in 0..16 {
            let Some(m) = self.json(&format!("assets/minecraft/models/{cur}.json")) else {
                break;
            };
            if let Some(t) = m.get("textures").and_then(Value::as_object) {
                for (k, v) in t {
                    if let Some(s) = tex_name(v) {
                        textures.entry(k.clone()).or_insert(s);
                    }
                }
            }
            if elements.is_none() {
                if let Some(e) = m.get("elements").and_then(Value::as_array) {
                    if !e.is_empty() {
                        elements = Some(e.clone());
                    }
                }
            }
            match m.get("parent").and_then(Value::as_str) {
                Some(p) => cur = strip_ns(p).to_owned(),
                None => break,
            }
        }
        let built = elements.map(|els| self.build_model(&els, &textures));
        self.models.insert(key, built.clone());
        built
    }

    fn build_model(&mut self, els: &[Value], textures: &HashMap<String, String>) -> Rc<ModelData> {
        let resolve = |t: &str| -> Option<String> {
            let mut t = t.to_owned();
            for _ in 0..16 {
                match t.strip_prefix('#') {
                    Some(key) => t = textures.get(key)?.clone(),
                    None => return Some(t),
                }
            }
            None
        };
        let mut tex_names: Vec<String> = Vec::new();
        let mut tex: Vec<Rc<TexStats>> = Vec::new();
        let mut elements = Vec::with_capacity(els.len());
        for el in els {
            let (Some(from), Some(to)) =
                (el.get("from").and_then(vec3), el.get("to").and_then(vec3))
            else {
                continue;
            };
            let mut faces: [Option<ElFace>; 6] = Default::default();
            if let Some(fo) = el.get("faces").and_then(Value::as_object) {
                for (name, f) in fo {
                    let Some(dir) = Dir::from_name(name) else {
                        continue;
                    };
                    let Some(tn) = f
                        .get("texture")
                        .and_then(tex_name)
                        .and_then(|t| resolve(&t))
                    else {
                        continue;
                    };
                    let Some(stats) = self.texture(&tn) else {
                        continue;
                    };
                    let idx = match tex_names.iter().position(|n| *n == tn) {
                        Some(i) => i,
                        None => {
                            tex_names.push(tn);
                            tex.push(stats);
                            tex.len() - 1
                        }
                    };
                    faces[dir as usize] = Some(ElFace {
                        tex: idx,
                        uv: f.get("uv").and_then(vec4),
                        rotation: f
                            .get("rotation")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .rem_euclid(360) as u16,
                        tint: f.get("tintindex").is_some(),
                    });
                }
            }
            elements.push(Element { from, to, faces });
        }
        Rc::new(ModelData { elements, tex })
    }

    fn part_of(&mut self, entry: &Value) -> Option<Part> {
        let e = match entry.as_array() {
            Some(a) => a.first()?,
            None => entry,
        };
        let model = self.model_data(e.get("model")?.as_str()?)?;
        let turn = |k: &str| {
            e.get(k)
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .rem_euclid(360) as u16
        };
        Some(Part {
            model,
            x: turn("x"),
            y: turn("y"),
            uvlock: e.get("uvlock").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Properties of a block that decide its model, with the values the blockstate mentions.
    /// Empty when the model does not depend on the state (or the combinations are too many).
    pub(super) fn relevant_props(&mut self, block: &str) -> Relevant {
        if let Some(r) = crate::entity::entity_props(block) {
            return r;
        }
        let Some(bs) = self.json(&format!("assets/minecraft/blockstates/{block}.json")) else {
            return Vec::new();
        };
        let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        if let Some(v) = bs.get("variants").and_then(Value::as_object) {
            for k in v.keys() {
                for (p, val) in parse_variant_key(k) {
                    map.entry(p.to_owned()).or_default().insert(val.to_owned());
                }
            }
        }
        if let Some(m) = bs.get("multipart").and_then(Value::as_array) {
            for e in m {
                if let Some(w) = e.get("when") {
                    collect_when(w, &mut map);
                }
            }
        }
        let n: usize = map.values().map(|s| s.len() + 1).product();
        if n > MAX_COMBOS {
            return Vec::new();
        }
        map.into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect()
    }

    /// The model parts a block state is built from: the variant that fits, or every multipart
    /// entry whose condition holds.
    pub(super) fn state_parts(&mut self, block: &str, props: &[(&str, &str)]) -> Vec<Part> {
        let Some(bs) = self.json(&format!("assets/minecraft/blockstates/{block}.json")) else {
            return Vec::new();
        };
        let mut parts = Vec::new();
        if let Some(v) = bs.get("variants").and_then(Value::as_object) {
            let keys: Vec<&str> = v.keys().map(String::as_str).collect();
            if let Some(entry) = pick_variant(&keys, props).and_then(|i| v.values().nth(i)) {
                parts.extend(self.part_of(entry));
            }
        } else if let Some(m) = bs.get("multipart").and_then(Value::as_array) {
            for e in m {
                if Condition::from_json(e.get("when")).eval(props) {
                    if let Some(apply) = e.get("apply") {
                        parts.extend(self.part_of(apply));
                    }
                }
            }
        }
        if parts.is_empty() {
            // blocks the game draws with an entity renderer have a model without geometry
            parts = self.entity_parts(block, props);
        }
        parts
    }

    /// What the block looks like from above: crossed planes (grass, flowers, saplings: no top at
    /// all, drawn like a billboard), or the share of the cell its top covers.
    fn top_class(&mut self, name: &str, rel: &Relevant) -> Top {
        let bake = if name.contains("leaves") || name.contains("vine") {
            FOLIAGE_DEFAULT
        } else {
            GRASS_DEFAULT
        };
        // The best covered top over the states: a door's lower half has no top at all, its
        // upper half has one. A block only counts as holey if no state fills the cell.
        let (mut best, mut seen, mut planes) = (None::<f32>, 0usize, 0usize);
        for combo in combos(rel).into_iter().take(64) {
            let props: Vec<(&str, &str)> = combo
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let parts = self.state_parts(name, &props);
            if parts.is_empty() {
                continue;
            }
            seen += 1;
            let els = || parts.iter().flat_map(|p| p.model.elements.iter());
            let upright_planes = els().count() > 0
                && els().all(|e| {
                    ((e.to[0] - e.from[0]).abs() < 1e-3 || (e.to[2] - e.from[2]).abs() < 1e-3)
                        && e.faces[Dir::Up as usize].is_none()
                });
            if upright_planes {
                planes += 1;
                continue;
            }
            if let Some(sp) = render_side(&parts, Dir::Up, bake) {
                let c = sp.rgba.iter().map(|p| p[3] as u32).sum::<u32>() as f32
                    / (255.0 * sp.rgba.len() as f32);
                best = Some(best.map_or(c, |b| b.max(c)));
            }
        }
        if seen > 0 && planes == seen {
            return Top::Plane;
        }
        best.map_or(Top::Nothing, Top::Covers)
    }
    fn sprite_slot(&mut self, slots: &mut Slots, sp: &Rc<Sprite>) -> u32 {
        let ptr = Rc::as_ptr(sp);
        if let Some(&s) = slots.by_sprite.get(&ptr) {
            return s;
        }
        let h = content_hash(sp.size, &sp.rgba);
        let found = slots.by_hash.get(&h).and_then(|v| {
            v.iter()
                .copied()
                .find(|&s| same_content(&self.tex_list[s as usize], sp.size, &sp.rgba))
        });
        let slot = match found {
            Some(s) => s,
            None => {
                let name = format!("~state/{h:016x}-{}", self.tex_list.len());
                let s = self.tex_slot(&name, Rc::new(sprite_stats(sp)));
                slots.by_hash.entry(h).or_default().push(s);
                s
            }
        };
        slots.by_sprite.insert(ptr, slot);
        slot
    }

    /// Work out the look of every state of every block in `names` that differs from the old
    /// single-texture lookup recorded by `derive`.
    pub(super) fn build_states(
        &mut self,
        names: &[String],
        blocks: &HashMap<String, BlockInfo>,
        detail: StateDetail,
    ) -> StateBuild {
        let mut slots = Slots {
            by_hash: HashMap::new(),
            by_sprite: HashMap::new(),
        };
        for (i, t) in self.tex_list.iter().enumerate() {
            slots
                .by_hash
                .entry(content_hash(t.size, &t.rgba))
                .or_default()
                .push(i as u32);
        }
        // sprites of one set of parts are shared by all states that use it
        let mut memo: HashMap<PartsKey, (Vec<Rc<ModelData>>, Rc<Sprites>)> = HashMap::new();
        let mut relevant = HashMap::new();
        let mut overlay = std::collections::HashSet::new();
        let mut holey = std::collections::HashSet::new();
        // (key, block, sprites)
        let mut pending: Vec<(String, String, Rc<Sprites>)> = Vec::new();
        for name in names {
            if is_air(name) || is_water(name) || name == "lava" {
                continue;
            }
            let rel = self.relevant_props(name);
            let mut plane = false;
            match (blocks.get(name).map(|b| b.kind), self.top_class(name, &rel)) {
                // skipped by the map, drawn over the ground
                (Some(Kind::SeeThrough), Top::Plane) => {
                    plane = true;
                    overlay.insert(name.clone());
                }
                (Some(Kind::SeeThrough), Top::Covers(c)) if c > 0.0 => {
                    overlay.insert(name.clone());
                }
                // the visible block, with the ground showing through its holes and gaps
                (Some(Kind::Solid), Top::Plane) => {
                    plane = true;
                    holey.insert(name.clone());
                }
                (Some(Kind::Solid), Top::Covers(c)) if c < 0.95 => {
                    holey.insert(name.clone());
                }
                _ => {}
            }
            let bake = if name.contains("leaves") || name.contains("vine") {
                FOLIAGE_DEFAULT
            } else {
                GRASS_DEFAULT
            };
            let wanted = |d: Dir| match detail {
                StateDetail::Keys => false,
                StateDetail::Tops => d == Dir::Up,
                StateDetail::Sides => true,
            };
            let all_combos = if detail == StateDetail::Keys {
                Vec::new()
            } else {
                combos(&rel)
            };
            for combo in all_combos {
                let props: Vec<(&str, &str)> = combo
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let parts = self.state_parts(name, &props);
                if parts.is_empty() {
                    continue;
                }
                let sig: PartsKey = parts
                    .iter()
                    .map(|p| (Rc::as_ptr(&p.model) as usize, p.x, p.y, p.uvlock))
                    .collect();
                let models: Vec<Rc<ModelData>> = parts.iter().map(|p| p.model.clone()).collect();
                let sprites = memo
                    .entry(sig)
                    .or_insert_with(|| {
                        let sprites = Rc::new(std::array::from_fn(|i| {
                            let d = Dir::ALL[i];
                            if plane {
                                // no top: the front of the plant stands for it, seen from above
                                // when it is a cross (grass, flowers); fields keep the front
                                return (detail != StateDetail::Keys && d == Dir::Up)
                                    .then(|| render_side(&unturned(&parts), Dir::North, bake))
                                    .flatten()
                                    .map(|sp| {
                                        Rc::new(if is_cross(&parts) {
                                            crossed_from_above(&sp)
                                        } else {
                                            edge_strips_from_above(&parts, &sp).unwrap_or(sp)
                                        })
                                    });
                            }
                            wanted(d)
                                .then(|| render_side(&parts, d, bake))
                                .flatten()
                                .map(Rc::new)
                        }));
                        (models, sprites)
                    })
                    .1
                    .clone();
                pending.push((key_of(name, &combo), name.clone(), sprites));
            }
            if !rel.is_empty() {
                relevant.insert(name.clone(), rel);
            }
        }

        // the old lookup of a side, to see what is new
        let old = |jar: &Jar, block: &str, dir: Dir| -> Option<(u32, (Tint, [u8; 3]))> {
            let pair = *jar.tint_pair.get(block)?;
            let top = jar.block_tex.get(block)?.0;
            match dir {
                Dir::Up | Dir::Down => Some((top, pair)),
                _ => match jar.block_side.get(block) {
                    Some(&(s, tinted)) => {
                        Some((s, if tinted { pair } else { (Tint::None, [255; 3]) }))
                    }
                    None => Some((top, pair)),
                },
            }
        };
        let mut looks: HashMap<String, StateLook> = HashMap::new();
        let set = |looks: &mut HashMap<String, StateLook>, key: &str, dir: Dir, f: FaceLook| {
            looks.entry(key.to_owned()).or_default().faces[dir as usize] = Some(f);
        };
        // tops first: the map atlas is the textures up to here
        for (key, block, sprites) in &pending {
            let Some(sp) = &sprites[Dir::Up as usize] else {
                continue;
            };
            let slot = self.sprite_slot(&mut slots, sp);
            let (tint, mul) = block_tint(block, sp.tinted);
            if old(self, block, Dir::Up) != Some((slot, (tint, mul))) {
                set(&mut looks, key, Dir::Up, FaceLook { slot, tint, mul });
                let color = self.tex_list[slot as usize].color;
                looks.get_mut(key).unwrap().color = Some(if mul == [255; 3] {
                    color
                } else {
                    mul_color(color, mul)
                });
            }
        }
        let map_textures = self.tex_list.len();
        for (key, block, sprites) in &pending {
            for dir in [Dir::Down, Dir::North, Dir::South, Dir::West, Dir::East] {
                let Some(sp) = &sprites[dir as usize] else {
                    continue;
                };
                let slot = self.sprite_slot(&mut slots, sp);
                let (tint, mul) = block_tint(block, sp.tinted);
                if old(self, block, dir) != Some((slot, (tint, mul))) {
                    set(&mut looks, key, dir, FaceLook { slot, tint, mul });
                }
            }
        }
        StateBuild {
            overlay,
            holey,
            relevant,
            looks,
            map_textures,
        }
    }
}

fn mul_color(a: [u8; 3], b: [u8; 3]) -> [u8; 3] {
    mul(a, b)
}
