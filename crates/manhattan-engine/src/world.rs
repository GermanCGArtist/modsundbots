//! Protocol 777 chunk decoding and local voxel world cache.

use crate::protocol::Direction;
use crate::registry::{self, BlockInfo};
use crate::wire::{
    num, read_bytes, read_i16, read_i32, read_u8, read_u64, read_varlong_u64, unpack_block_pos,
    unpack_chunk_pos, unpack_section_pos,
};
use crate::work::Box3;
use anyhow::{Result, ensure};

#[derive(Debug, Clone)]
pub enum SectionStorage {
    Uniform(u32),
    Blocks(Box<[u32; 4096]>),
}

impl SectionStorage {
    #[inline]
    pub fn get(&self, lx: usize, ly: usize, lz: usize) -> u32 {
        match self {
            Self::Uniform(state) => *state,
            Self::Blocks(arr) => arr[(ly << 8) | (lz << 4) | lx],
        }
    }

    pub fn set(&mut self, lx: usize, ly: usize, lz: usize, state: u32) {
        match self {
            Self::Uniform(prev) => {
                if *prev == state {
                    return;
                }
                let mut arr = Box::new([*prev; 4096]);
                arr[(ly << 8) | (lz << 4) | lx] = state;
                *self = Self::Blocks(arr);
            }
            Self::Blocks(arr) => {
                arr[(ly << 8) | (lz << 4) | lx] = state;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChunkColumn {
    pub min_y: i32,
    pub sections: Vec<SectionStorage>,
}

impl ChunkColumn {
    pub fn get(&self, lx: usize, y: i32, lz: usize) -> Option<u32> {
        let rel_y = y - self.min_y;
        if rel_y < 0 {
            return None;
        }
        let sec_idx = (rel_y >> 4) as usize;
        let ly = (rel_y & 15) as usize;
        self.sections.get(sec_idx).map(|s| s.get(lx, ly, lz))
    }

    pub fn set(&mut self, lx: usize, y: i32, lz: usize, state: u32) -> bool {
        let rel_y = y - self.min_y;
        if rel_y < 0 {
            return false;
        }
        let sec_idx = (rel_y >> 4) as usize;
        let ly = (rel_y & 15) as usize;
        if let Some(sec) = self.sections.get_mut(sec_idx) {
            sec.set(lx, ly, lz, state);
            true
        } else {
            false
        }
    }
}

#[derive(Default, Debug)]
pub struct World {
    pub view_dirty: Option<std::collections::HashSet<(i32, i32, i32)>>,
    pub chunks: crate::fasthash::FxHashMap<(i32, i32), ChunkColumn>,
    /// where this bot died (x, z), newest last: the path search steers round them (a 2-bot trench run lost
    /// one bot 14 times in the same 130 blocks of shore, walking the same route after every respawn)
    pub danger: Vec<(i32, i32)>,
    /// Boxes nothing may be dug or placed in (locks and protected areas of the current job).
    pub kept_boxes: Vec<Box3>,
    /// Block names the current task preserves, without the `minecraft:` prefix.
    pub kept_names: Vec<String>,
    /// Boxes being flooded: their walls and floor are not dug.
    pub basins: Vec<Box3>,
    /// The schematic being built: its blocks that stand as they should are not dug.
    pub built: Option<std::sync::Arc<crate::schem::Plan>>,
    /// The build closed round the bot: it may dig its way out (the blocks are put back).
    pub let_out: bool,
    /// The boxes of the Fleet section under way or done last: only in them a container is dug. None outside Fleet work.
    pub work_boxes: Option<Vec<Box3>>,
    /// The areas of other jobs: no water is plugged there.
    pub foreign: Vec<Box3>,
    /// While a source outside the job is being plugged: nothing is dug but in these boxes.
    pub plug_only: Option<Vec<Box3>>,
    /// Tunnel work: nothing but these boxes and the bot's own blocks is dug (`is_kept`).
    pub dig_only: Option<Vec<Box3>>,
    /// At work in a tunnel: the lowest and highest cell to stand in by column, in the tunnel and close beside it. A bot
    /// went up the hillside, or out by a shaft of fallen sand, and dug the top layer from there; another went down into
    /// a cave under the floor and stood there for minutes.
    pub roof: Option<crate::fasthash::FxHashMap<(i32, i32), (i32, i32)>>,
    /// Blocks this bot placed to get about: pillars, steps, bridges.
    pub own_placed: std::collections::HashSet<(i32, i32, i32)>,
    /// Cells of the schematic that were as planned and changed, and machine blocks that came to stand where none belongs:
    /// how often it was looked whether they came back.
    pub moved: std::collections::HashMap<(i32, i32, i32), u32>,
}

/// A block that holds items, which would be lost or strewn about.
fn holds_items(name: &str) -> bool {
    name.ends_with("chest")
        || name.ends_with("shulker_box")
        || name.ends_with("furnace")
        || matches!(
            name,
            "barrel" | "smoker" | "hopper" | "dispenser" | "dropper" | "brewing_stand" | "crafter"
        )
}

/// A death spot's reach in blocks, and what a step inside costs on top of the 10 of a plain one.
const DANGER_RADIUS: i32 = 24;
const DANGER_STEP_COST: i32 = 40;
const DANGER_KEEP: usize = 16;

impl World {
    /// Remember a death spot; one near an older one replaces it, the oldest drops past the cap.
    pub fn note_death(&mut self, x: i32, z: i32) {
        self.danger
            .retain(|&(dx, dz)| (dx - x).abs().max((dz - z).abs()) > DANGER_RADIUS / 2);
        self.danger.push((x, z));
        if self.danger.len() > DANGER_KEEP {
            self.danger.remove(0);
        }
    }

    /// Extra path cost of standing at (x, z): 0 away from every death spot, up to the step cost at one.
    #[inline]
    pub fn danger_cost(&self, x: i32, z: i32) -> i32 {
        let mut best = 0;
        for &(dx, dz) in &self.danger {
            let d = (dx - x).abs().max((dz - z).abs());
            if d < DANGER_RADIUS {
                best = best.max(DANGER_STEP_COST * (DANGER_RADIUS - d) / DANGER_RADIUS + 1);
            }
        }
        best
    }

    #[allow(dead_code)]
    #[inline]
    pub fn is_air_state(state: u32) -> bool {
        registry::block_info(state).is_air()
    }

    #[inline]
    pub fn info(&self, x: i32, y: i32, z: i32) -> Option<&'static BlockInfo> {
        self.get_block(x, y, z).map(registry::block_info)
    }

    pub fn get_block(&self, x: i32, y: i32, z: i32) -> Option<u32> {
        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;
        self.chunks.get(&(cx, cz))?.get(lx, y, lz)
    }

    pub fn set_block(&mut self, x: i32, y: i32, z: i32, state: u32) -> bool {
        let cx = x >> 4;
        let cz = z >> 4;
        let lx = (x & 15) as usize;
        let lz = (z & 15) as usize;
        let want = self
            .built
            .as_ref()
            .and_then(|p| p.cells.get(&(x, y, z)).copied());
        let Some(col) = self.chunks.get_mut(&(cx, cz)) else {
            return false;
        };
        if let Some(q) = &mut self.view_dirty {
            q.insert((cx, y >> 4, cz));
        }
        if let Some((want, before)) = want.zip(col.get(lx, y, lz)) {
            let (w, is) = (registry::block_info(want), registry::block_info(state));
            let gone = !w.is_air()
                && !w.is_fluid()
                && crate::schem::same(before, want)
                && !crate::schem::same(state, want);
            let came = w.is_air()
                && registry::block_info(before).is_air()
                && is.is_solid()
                && crate::inventory::does_something(is.name);
            if gone || came {
                self.moved.insert((x, y, z), 0);
            }
        }
        col.set(lx, y, lz, state)
    }

    pub fn is_air(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z).is_some_and(BlockInfo::is_air)
    }

    pub fn is_passable(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z)
            .is_some_and(|b| b.is_air() || b.is_passable())
    }

    /// In a column of the tunnel being worked in, or up to 5 beside it.
    pub fn by_tunnel(&self, x: i32, z: i32) -> bool {
        self.roof.as_ref().is_some_and(|r| r.contains_key(&(x, z)))
    }

    pub fn off_tunnel(&self, x: i32, y: i32, z: i32) -> bool {
        self.roof.as_ref().is_some_and(|r| {
            r.get(&(x, z))
                .is_some_and(|(low, top)| y < *low || y > *top)
        })
    }

    pub fn is_solid(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z).is_some_and(BlockInfo::is_solid)
    }

    /// Solid and no fence or wall: a floor to stand on.
    pub fn holds(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z).is_some_and(|b| b.is_solid() && !b.tall)
    }

    pub fn is_water(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z).is_some_and(BlockInfo::is_wet)
    }

    pub fn is_lava(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z).is_some_and(BlockInfo::is_lava)
    }

    pub fn is_fluid(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z).is_some_and(BlockInfo::is_fluid)
    }

    pub fn is_fluid_source(&self, x: i32, y: i32, z: i32) -> bool {
        self.get_block(x, y, z)
            .is_some_and(|s| registry::block_info(s).is_fluid_source(s))
    }

    pub fn is_falling(&self, x: i32, y: i32, z: i32) -> bool {
        self.info(x, y, z).is_some_and(BlockInfo::is_falling)
    }

    /// On locked land or in one of the project's protected areas.
    pub fn is_protected(&self, x: i32, y: i32, z: i32) -> bool {
        self.kept_boxes.iter().any(|b| b.covers(x, y, z))
    }

    /// A block the work must leave alone: on locked land, in one of the project's protected areas, or of a kind
    /// the task preserves. Every dig asks (drive_break), so travel, pillars and carving keep off it too.
    /// So is a container outside the section's boxes: bots on their way dug through the chests they had just used.
    pub fn is_kept(&self, x: i32, y: i32, z: i32) -> bool {
        self.is_kept_beside_build(x, y, z)
            || self
                .built
                .as_ref()
                .filter(|_| !self.let_out)
                .and_then(|p| p.cells.get(&(x, y, z)))
                .is_some_and(|&want| {
                    !registry::block_info(want).is_air()
                        && self
                            .get_block(x, y, z)
                            .is_some_and(|s| crate::schem::same(s, want))
                })
    }

    /// `is_kept`, but for the blocks of the schematic that stand as planned.
    pub fn is_kept_beside_build(&self, x: i32, y: i32, z: i32) -> bool {
        self.is_protected(x, y, z)
            || self
                .plug_only
                .as_ref()
                .is_some_and(|w| !w.iter().any(|b| b.covers(x, y, z)))
            || self.dig_only.as_ref().is_some_and(|d| {
                // (torches light the tunnel: they stay)
                (!d.iter().any(|b| b.covers(x, y, z)) && !self.own_placed.contains(&(x, y, z)))
                    || self
                        .block_name(x, y, z)
                        .is_some_and(|n| n.ends_with("torch"))
            })
            || self.work_boxes.as_ref().is_some_and(|w| {
                !w.iter().any(|b| b.covers(x, y, z))
                    && self.block_name(x, y, z).is_some_and(holds_items)
            })
            || (self.basins.iter().any(|b| {
                x >= b.x - 1
                    && x <= b.east + 1
                    && y >= b.y - 1
                    && y <= b.top
                    && z >= b.z - 1
                    && z <= b.south + 1
            }) && !self.basins.iter().any(|b| b.covers(x, y, z)))
            || (!self.kept_names.is_empty()
                && self
                    .block_name(x, y, z)
                    .is_some_and(|n| self.kept_names.iter().any(|k| k == n)))
    }

    /// A block here would keep a container shut: a chest under a solid block, or a shulker box against one, does not
    /// open. Only outside the section's boxes, as for digging (a build may want a block there).
    pub fn would_shut_container(&self, x: i32, y: i32, z: i32) -> bool {
        self.work_boxes
            .as_ref()
            .is_some_and(|w| !w.iter().any(|b| b.covers(x, y, z)))
            && (self
                .block_name(x, y - 1, z)
                .is_some_and(|n| n.ends_with("chest"))
                || [
                    (1, 0, 0),
                    (-1, 0, 0),
                    (0, 1, 0),
                    (0, -1, 0),
                    (0, 0, 1),
                    (0, 0, -1),
                ]
                .into_iter()
                .any(|(dx, dy, dz)| {
                    self.block_name(x + dx, y + dy, z + dz)
                        .is_some_and(|n| n.ends_with("shulker_box"))
                }))
    }

    pub fn is_unbreakable(&self, x: i32, y: i32, z: i32) -> bool {
        // beds count as unbreakable: the base beds hold the bots' respawn points (a bot carving its way out
        // of the base broke the bed it had just set its spawn at)
        self.info(x, y, z)
            .is_some_and(|b| b.is_unbreakable() || b.name.ends_with("_bed"))
            || self.is_kept(x, y, z)
    }

    pub fn block_name(&self, x: i32, y: i32, z: i32) -> Option<&'static str> {
        self.info(x, y, z).map(|b| b.name)
    }

    /// Water that only runs along the dug tunnel. It holds nothing back and dries up once the leak is closed: plugged
    /// where it ran, it became wall after wall across the tunnel.
    pub fn runs_in_tunnel(&self, x: i32, y: i32, z: i32) -> bool {
        self.dig_only.as_ref().is_some_and(|d| d.iter().any(|b| b.covers(x, y, z)))
            // (a plant in water lets water out like a source)
            && self.info(x, y, z).is_some_and(|b| b.name == "water")
            && !self.is_fluid_source(x, y, z)
    }

    fn holds_fluid(&self, x: i32, y: i32, z: i32) -> bool {
        self.leaks(x, y, z) && !self.runs_in_tunnel(x, y, z)
    }

    /// Fluid; beside a tunnel also a plant in water. (Water ran in for the rest of the job from a glow lichen.)
    pub fn leaks(&self, x: i32, y: i32, z: i32) -> bool {
        self.is_fluid(x, y, z)
            || self.dig_only.is_some()
                && !self.is_solid(x, y, z)
                && self.get_block(x, y, z).is_some_and(|s| {
                    matches!(
                        registry::block_info(s).name,
                        "kelp" | "kelp_plant" | "seagrass" | "tall_seagrass"
                    ) || registry::state_values(s).contains(&("waterlogged", "true"))
                })
    }

    pub fn touches_fluid(&self, x: i32, y: i32, z: i32) -> bool {
        [
            (1, 0, 0),
            (-1, 0, 0),
            (0, 1, 0),
            (0, -1, 0),
            (0, 0, 1),
            (0, 0, -1),
        ]
        .into_iter()
        .any(|(dx, dy, dz)| self.holds_fluid(x + dx, y + dy, z + dz))
    }

    pub fn touches_fluid_side_or_top(&self, x: i32, y: i32, z: i32) -> bool {
        [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, 1), (0, 0, -1)]
            .into_iter()
            .any(|(dx, dy, dz)| self.holds_fluid(x + dx, y + dy, z + dz))
    }

    /// A change at `c` (its block dug, or one placed) brings sand or gravel down that hangs beside it with nothing under
    /// it, as it often does in a cave's wall, and with that opens a fluid: a bot dug one gravel block of a wall, the
    /// rest of it fell, and the pond behind ran into the finished pit (S1 End Portal: 4,000 cells of water).
    pub fn loosens_fluid(&self, c: (i32, i32, i32), dug: bool) -> bool {
        let mut gone = Vec::new();
        if dug {
            gone.push(c);
        }
        let mut open = vec![c];
        while let Some(p) = open.pop() {
            for (dx, dy, dz) in [
                (1, 0, 0),
                (-1, 0, 0),
                (0, 1, 0),
                (0, -1, 0),
                (0, 0, 1),
                (0, 0, -1),
            ] {
                let n = (p.0 + dx, p.1 + dy, p.2 + dz);
                let under = (n.0, n.1 - 1, n.2);
                if !self.is_falling(n.0, n.1, n.2)
                    || gone.contains(&n)
                    || (self.is_solid(under.0, under.1, under.2) || under == c && !dug)
                        && !gone.contains(&under)
                {
                    continue;
                }
                // (more than that comes down: nobody knows what it opens)
                if self.touches_fluid_side_or_top(n.0, n.1, n.2) || gone.len() > 200 {
                    return true;
                }
                gone.push(n);
                open.push(n);
            }
        }
        false
    }

    pub fn adjacent_fluid_cells(&self, x: i32, y: i32, z: i32) -> Vec<(i32, i32, i32)> {
        [
            (1, 0, 0),
            (-1, 0, 0),
            (0, 1, 0),
            (0, -1, 0),
            (0, 0, 1),
            (0, 0, -1),
        ]
        .into_iter()
        .map(|(dx, dy, dz)| (x + dx, y + dy, z + dz))
        .filter(|&(nx, ny, nz)| self.holds_fluid(nx, ny, nz))
        .collect()
    }

    pub fn has_falling_above(&self, x: i32, y: i32, z: i32) -> bool {
        self.is_falling(x, y + 1, z)
    }

    /// Returns a solid neighbor position and click face to place a block AT `(tx, ty, tz)`.
    pub fn find_place_support(
        &self,
        tx: i32,
        ty: i32,
        tz: i32,
    ) -> Option<((i32, i32, i32), Direction)> {
        let candidates = [
            ((tx, ty - 1, tz), Direction::Up),
            ((tx - 1, ty, tz), Direction::East),
            ((tx + 1, ty, tz), Direction::West),
            ((tx, ty, tz - 1), Direction::South),
            ((tx, ty, tz + 1), Direction::North),
            ((tx, ty + 1, tz), Direction::Down),
        ];
        candidates
            .into_iter()
            .find(|&((sx, sy, sz), _)| self.is_solid(sx, sy, sz))
    }

    pub fn is_box_loaded(&self, b: &Box3) -> bool {
        for cz in (b.z >> 4)..=(b.south >> 4) {
            for cx in (b.x >> 4)..=(b.east >> 4) {
                if !self.chunks.contains_key(&(cx, cz)) {
                    return false;
                }
            }
        }
        true
    }

    pub fn apply_chunk_packet(&mut self, data: &[u8]) -> Result<(i32, i32)> {
        let (cx, cz, col) = decode_chunk_packet(data)?;
        if let Some(q) = &mut self.view_dirty {
            for i in 0..col.sections.len() {
                q.insert((cx, (col.min_y >> 4) + i as i32, cz));
            }
        }
        self.chunks.insert((cx, cz), col);
        Ok((cx, cz))
    }

    pub fn apply_block_update(&mut self, mut data: &[u8]) -> Result<((i32, i32, i32), u32)> {
        ensure!(data.len() >= 8, "short BlockUpdate");
        let raw_pos = i64::from_be_bytes(read_bytes(&mut data, 8)?.try_into()?);
        let state = num(&mut data)? as u32;
        let (x, y, z) = unpack_block_pos(raw_pos);
        watch_log("block", x, y, z, state);
        self.set_block(x, y, z, state);
        Ok(((x, y, z), state))
    }

    pub fn apply_section_blocks_update(&mut self, mut data: &[u8]) -> Result<Vec<(i32, i32, i32)>> {
        ensure!(data.len() >= 8, "short SectionBlocksUpdate");
        let raw_sec = i64::from_be_bytes(read_bytes(&mut data, 8)?.try_into()?);
        let (sx, sy, sz) = unpack_section_pos(raw_sec);
        let count = num(&mut data)?;
        let base_x = sx * 16;
        let base_y = sy * 16;
        let base_z = sz * 16;
        let mut cells = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            let entry = read_varlong_u64(&mut data)?;
            let state = (entry >> 12) as u32;
            let local = (entry & 0xFFF) as u16;
            let lx = i32::from((local >> 8) & 15);
            let lz = i32::from((local >> 4) & 15);
            let ly = i32::from(local & 15);
            watch_log("section", base_x + lx, base_y + ly, base_z + lz, state);
            self.set_block(base_x + lx, base_y + ly, base_z + lz, state);
            cells.push((base_x + lx, base_y + ly, base_z + lz));
        }
        Ok(cells)
    }

    pub fn apply_forget_chunk(&mut self, mut data: &[u8]) -> Result<(i32, i32)> {
        let raw = read_u64(&mut data)?;
        let (cx, cz) = unpack_chunk_pos(raw);
        self.chunks.remove(&(cx, cz));
        Ok((cx, cz))
    }
}

fn decode_block_palette_container(b: &mut &[u8]) -> Result<SectionStorage> {
    let bits = read_u8(b)?;
    if bits == 0 {
        let val = num(b)? as u32;
        return Ok(SectionStorage::Uniform(val));
    }
    let palette = if bits <= 8 {
        let pal_len = num(b)?;
        let mut pal = Vec::with_capacity(pal_len);
        for _ in 0..pal_len {
            pal.push(num(b)? as u32);
        }
        Some(pal)
    } else {
        None
    };

    let eff_bits = if bits <= 4 { 4 } else { usize::from(bits) };
    let vpl = 64 / eff_bits;
    ensure!(vpl > 0, "invalid block palette bits {bits}");
    let longs = 4096usize.div_ceil(vpl);
    let mask = if eff_bits == 64 {
        u64::MAX
    } else {
        (1u64 << eff_bits) - 1
    };

    let mut out = Box::new([0u32; 4096]);
    let mut idx = 0usize;
    for _ in 0..longs {
        let word = read_u64(b)?;
        for slot in 0..vpl {
            if idx >= 4096 {
                break;
            }
            let raw = ((word >> (slot * eff_bits)) & mask) as usize;
            out[idx] = match &palette {
                Some(pal) => *pal.get(raw).unwrap_or(&0),
                None => raw as u32,
            };
            idx += 1;
        }
    }
    Ok(SectionStorage::Blocks(out))
}

fn skip_biome_palette_container(b: &mut &[u8]) -> Result<()> {
    let bits = read_u8(b)?;
    if bits == 0 {
        let _val = num(b)?;
        return Ok(());
    }
    if bits <= 3 {
        let pal_len = num(b)?;
        for _ in 0..pal_len {
            let _ = num(b)?;
        }
    }
    let eff_bits = usize::from(bits);
    let vpl = 64 / eff_bits;
    ensure!(vpl > 0, "invalid biome palette bits {bits}");
    let longs = 64usize.div_ceil(vpl);
    let _ = read_bytes(b, longs * 8)?;
    Ok(())
}

pub fn decode_chunk_packet(mut data: &[u8]) -> Result<(i32, i32, ChunkColumn)> {
    let cx = read_i32(&mut data)?;
    let cz = read_i32(&mut data)?;

    // Heightmaps: Map<Heightmap$Types, long[]>
    let hm_count = num(&mut data)?;
    for _ in 0..hm_count {
        let _kind = num(&mut data)?;
        let long_len = num(&mut data)?;
        let _ = read_bytes(&mut data, long_len * 8)?;
    }

    // Raw chunk section buffer
    let buf_len = num(&mut data)?;
    let mut sec_buf = read_bytes(&mut data, buf_len)?;
    let mut sections = Vec::new();
    while !sec_buf.is_empty() {
        let _non_empty_blocks = read_i16(&mut sec_buf)?;
        let _fluid_count = read_i16(&mut sec_buf)?;
        let storage = decode_block_palette_container(&mut sec_buf)?;
        skip_biome_palette_container(&mut sec_buf)?;
        sections.push(storage);
    }
    let min_y = if sections.len() == 24 { -64 } else { 0 };
    Ok((cx, cz, ChunkColumn { min_y, sections }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_work_digs_its_boxes_and_own_blocks_only() {
        let mut w = World::default();
        assert!(!w.is_kept(5, 70, 5));
        w.dig_only = Some(vec![Box3::from_bounds([0, 64, 0, 9, 67, 3])]);
        assert!(!w.is_kept(5, 64, 2) && !w.is_kept(9, 67, 3));
        assert!(w.is_kept(5, 68, 2) && w.is_kept(10, 64, 2) && w.is_kept(5, 63, 2));
        w.own_placed.insert((10, 64, 2));
        assert!(!w.is_kept(10, 64, 2) && w.is_kept(10, 65, 2));
        assert!(w.is_unbreakable(5, 68, 2));
    }
    use crate::wire::{pack_block_pos, var};

    fn push_varlong(out: &mut Vec<u8>, mut v: u64) {
        while v >= 128 {
            out.push((v as u8) | 128);
            v >>= 7;
        }
        out.push(v as u8);
    }

    #[test]
    fn decode_sections_palettes_and_updates() {
        let mut sec_bytes = Vec::new();
        // 24 sections: section 0 (y=-64..-49) uses 4-bit linear palette with dirt=9 at (x=3,y=-60,z=5 -> ly=4)
        // remaining 23 sections uniform air (0)
        sec_bytes.extend(1i16.to_be_bytes()); // non_empty
        sec_bytes.extend(0i16.to_be_bytes()); // fluid_count
        sec_bytes.push(4); // bits
        sec_bytes.extend(var(2)); // palette len
        sec_bytes.extend(var(0)); // palette[0] = air
        sec_bytes.extend(var(9)); // palette[1] = dirt
        let target_idx = (4usize << 8) | (5usize << 4) | 3usize;
        let vpl = 16usize; // 64 / 4
        let longs = 4096usize / vpl;
        for li in 0..longs {
            let mut word = 0u64;
            for slot in 0..vpl {
                if li * vpl + slot == target_idx {
                    word |= 1u64 << (slot * 4);
                }
            }
            sec_bytes.extend(word.to_be_bytes());
        }
        // biome uniform
        sec_bytes.push(0);
        sec_bytes.extend(var(1));

        for s in 1..24 {
            sec_bytes.extend(0i16.to_be_bytes());
            sec_bytes.extend(0i16.to_be_bytes());
            if s == 1 {
                // test 9-bit global palette on section 1 (y=-48..-33)
                sec_bytes.push(9);
                let vpl9 = 64 / 9; // 7
                let longs9 = 4096usize.div_ceil(vpl9);
                let g_idx = (1usize << 8) | (2usize << 4) | 7usize; // ly=1, lz=2, lx=7 -> y=-47
                for li in 0..longs9 {
                    let mut word = 0u64;
                    for slot in 0..vpl9 {
                        if li * vpl9 + slot == g_idx {
                            word |= 42u64 << (slot * 9);
                        }
                    }
                    sec_bytes.extend(word.to_be_bytes());
                }
            } else {
                sec_bytes.push(0);
                sec_bytes.extend(var(0));
            }
            sec_bytes.push(0);
            sec_bytes.extend(var(0));
        }

        let mut pkt = Vec::new();
        pkt.extend(1i32.to_be_bytes()); // cx = 1
        pkt.extend((-1i32).to_be_bytes()); // cz = -1
        pkt.extend(var(1)); // 1 heightmap
        pkt.extend(var(4)); // MOTION_BLOCKING
        pkt.extend(var(2)); // 2 longs
        pkt.extend(0u64.to_be_bytes());
        pkt.extend(0u64.to_be_bytes());
        pkt.extend(var(sec_bytes.len()));
        pkt.extend(&sec_bytes);
        pkt.extend(var(0)); // 0 block entities

        let mut world = World::default();
        let (cx, cz) = world.apply_chunk_packet(&pkt).unwrap();
        assert_eq!((cx, cz), (1, -1));
        assert_eq!(world.get_block(19, -60, -11), Some(9));
        assert_eq!(world.get_block(18, -60, -11), Some(0));
        assert_eq!(world.get_block(23, -47, -14), Some(42));

        // BlockUpdate clears (19, -60, -11)
        let mut bu = Vec::new();
        bu.extend(pack_block_pos(19, -60, -11).to_be_bytes());
        bu.extend(var(0));
        world.apply_block_update(&bu).unwrap();
        assert_eq!(world.get_block(19, -60, -11), Some(0));

        // SectionBlocksUpdate sets (20, -59, -10) in section (1, -4, -1)
        let sec_pos =
            ((1i64 & 0x3F_FFFF) << 42) | (((-1i64) & 0x3F_FFFF) << 20) | ((-4i64) & 0xF_FFFF);
        let mut sbu = Vec::new();
        sbu.extend(sec_pos.to_be_bytes());
        sbu.extend(var(1));
        let local = (4u64 << 8) | (6u64 << 4) | 5u64; // lx=4, lz=6, ly=5 -> (20, -59, -10)
        push_varlong(&mut sbu, (9u64 << 12) | local);
        world.apply_section_blocks_update(&sbu).unwrap();
        assert_eq!(world.get_block(20, -59, -10), Some(9));

        let water_id = registry::find_block_by_name("water").unwrap().start_id;
        let sand_id = registry::find_block_by_name("sand").unwrap().start_id;
        let torch_id = registry::find_block_by_name("wall_torch").unwrap().start_id;
        world.set_block(21, -59, -10, water_id);
        world.set_block(20, -58, -10, sand_id);
        world.set_block(22, -59, -10, torch_id);
        assert!(world.touches_fluid(20, -59, -10));
        assert!(world.has_falling_above(20, -59, -10));
        assert!(world.is_passable(22, -59, -10));
        assert!(!world.is_solid(22, -59, -10));
        assert_eq!(
            world.find_place_support(20, -58, -10),
            Some(((20, -59, -10), Direction::Up))
        );
    }
}

/// Debug: MANHATTAN_WATCH="x,z" logs every block update the engine applies in that column.
fn watch_log(kind: &str, x: i32, y: i32, z: i32, state: u32) {
    static WATCH: std::sync::OnceLock<Option<(i32, i32)>> = std::sync::OnceLock::new();
    let w = WATCH.get_or_init(|| {
        let v = std::env::var("MANHATTAN_WATCH").ok()?;
        let mut it = v.split(',').map(|p| p.trim().parse::<i32>().ok());
        Some((it.next()??, it.next()??))
    });
    if *w == Some((x, z)) {
        println!(
            "{{\"event\":\"watch\",\"kind\":\"{kind}\",\"pos\":[{x},{y},{z}],\"block\":\"{}\",\"ms\":{}}}",
            crate::registry::block_info(state).name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        );
    }
}
