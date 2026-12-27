//! Minecraft 26.3 block state and item registry lookup with vanilla break-tick calculation.

use std::sync::OnceLock;

const BLOCKS_TSV: &str = include_str!("../data/mc26_3_blocks.tsv");
const STATES_TSV: &str = include_str!("../data/mc26_3_states.tsv");
const ITEMS_TSV: &str = include_str!("../data/mc26_3_items.tsv");
const ENTITIES_TSV: &str = include_str!("../data/mc26_3_entities.tsv");

const FLAG_AIR: u8 = 1;
const FLAG_PASSABLE: u8 = 2;
const FLAG_WATER: u8 = 4;
const FLAG_LAVA: u8 = 8;
const FLAG_FALLING: u8 = 16;
const FLAG_UNBREAKABLE: u8 = 32;
const FLAG_REQUIRES_TOOL: u8 = 64;
/// Always full of water: a body swims and drowns in it. (Not in the table: set by name.)
const FLAG_WATER_PLANT: u8 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    None,
    Pickaxe,
    Shovel,
    Axe,
    Hoe,
    Shears,
    Sword,
}

impl ToolKind {
    fn parse(s: &str) -> Self {
        match s {
            "pickaxe" => Self::Pickaxe,
            "shovel" => Self::Shovel,
            "axe" => Self::Axe,
            "hoe" => Self::Hoe,
            "shears" => Self::Shears,
            "sword" => Self::Sword,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BlockInfo {
    pub start_id: u32,
    pub end_id: u32,
    pub name: &'static str,
    pub hardness: f32,
    pub flags: u8,
    pub tool: ToolKind,
    pub source_state_id: i32,
    /// A fence, a closed gate or a wall: 1.5 high to a player, so nobody steps up on it.
    pub tall: bool,
    /// Which of its states (counted from the first) are water, and what they are then.
    wet: Option<(fn(u32) -> bool, Box<BlockInfo>)>,
}

impl BlockInfo {
    #[inline]
    pub fn is_air(&self) -> bool {
        (self.flags & FLAG_AIR) != 0
    }

    #[inline]
    pub fn is_passable(&self) -> bool {
        (self.flags & FLAG_PASSABLE) != 0
    }

    #[inline]
    pub fn is_water(&self) -> bool {
        (self.flags & FLAG_WATER) != 0
    }

    /// Water to a body in it: water itself, and the blocks that only stand in it. (Seagrass counted as air: two bots
    /// stood in it under water and drowned without swimming a stroke.)
    #[inline]
    pub fn is_wet(&self) -> bool {
        (self.flags & (FLAG_WATER | FLAG_WATER_PLANT)) != 0
    }

    #[inline]
    pub fn is_lava(&self) -> bool {
        (self.flags & FLAG_LAVA) != 0
    }

    #[inline]
    pub fn is_fluid(&self) -> bool {
        (self.flags & (FLAG_WATER | FLAG_LAVA)) != 0
    }

    /// Water with a plant in it that takes no other block: it is broken first, and leaves water.
    #[inline]
    pub fn is_kelp(&self) -> bool {
        matches!(self.name, "kelp" | "kelp_plant")
    }

    #[inline]
    pub fn is_fluid_source(&self, state: u32) -> bool {
        self.is_fluid() && self.source_state_id >= 0 && state == self.source_state_id as u32
    }

    #[inline]
    pub fn is_solid(&self) -> bool {
        !self.is_air() && !self.is_passable() && !self.is_fluid()
    }

    #[inline]
    pub fn is_falling(&self) -> bool {
        (self.flags & FLAG_FALLING) != 0
    }

    #[inline]
    pub fn is_unbreakable(&self) -> bool {
        (self.flags & FLAG_UNBREAKABLE) != 0
    }

    #[inline]
    pub fn requires_tool(&self) -> bool {
        (self.flags & FLAG_REQUIRES_TOOL) != 0
    }
}

#[derive(Debug, Clone)]
pub struct ItemInfo {
    #[allow(dead_code)]
    pub id: u32,
    pub name: &'static str,
    pub tool: ToolKind,
    pub base_speed: f32,
    pub is_solid_placeable: bool,
    pub is_food: bool,
}

static BLOCKS: OnceLock<Vec<BlockInfo>> = OnceLock::new();
static ITEMS: OnceLock<Vec<Option<ItemInfo>>> = OnceLock::new();
static ENTITIES: OnceLock<Vec<Option<EntityInfo>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    Item,
    Hostile,
    Other,
}

#[derive(Debug, Clone)]
pub struct EntityInfo {
    #[allow(dead_code)]
    pub id: u32,
    pub name: &'static str,
    pub kind: EntityKind,
}

static FALLBACK_BLOCK: BlockInfo = BlockInfo {
    start_id: u32::MAX,
    end_id: u32::MAX,
    name: "unknown",
    hardness: 1.5,
    flags: 0,
    tool: ToolKind::None,
    source_state_id: -1,
    tall: false,
    wet: None,
};

fn blocks() -> &'static [BlockInfo] {
    BLOCKS.get_or_init(|| {
        let mut out = Vec::with_capacity(1300);
        for line in BLOCKS_TSV.lines() {
            if line.is_empty() {
                continue;
            }
            let mut cols = line.split('\t');
            let start_id: u32 = cols.next().unwrap().parse().unwrap();
            let end_id: u32 = cols.next().unwrap().parse().unwrap();
            let name = cols.next().unwrap();
            let hardness_x100: i32 = cols.next().unwrap().parse().unwrap();
            let flags: u8 = cols.next().unwrap().parse().unwrap();
            let tool = ToolKind::parse(cols.next().unwrap());
            let source_state_id: i32 = cols.next().unwrap().parse().unwrap();
            let row = BlockInfo {
                start_id,
                end_id,
                name,
                hardness: (hardness_x100 as f32) / 100.0,
                flags: if matches!(
                    name,
                    "seagrass" | "tall_seagrass" | "kelp" | "kelp_plant" | "bubble_column"
                ) {
                    flags | FLAG_WATER_PLANT
                } else {
                    flags
                },
                tool,
                source_state_id,
                tall: name.ends_with("_fence")
                    || name.ends_with("_fence_gate")
                    || name.ends_with("_wall"),
                wet: None,
            };
            // Water with such a plant in it runs out like any other and takes a block like seagrass does: water, state by
            // state. (One lichen beside S1 End Portal's pit let 1,600 cells of water into it.)
            let wet: Option<fn(u32) -> bool> = match name {
                "glow_lichen" => Some(|i| i & 2 == 0),
                "hanging_roots" => Some(|i| i == 0),
                _ => None,
            };
            let wet = wet.map(|is| {
                (
                    is,
                    Box::new(BlockInfo {
                        flags: FLAG_WATER,
                        ..row.clone()
                    }),
                )
            });
            out.push(BlockInfo { wet, ..row });
        }
        out
    })
}

fn items() -> &'static [Option<ItemInfo>] {
    ITEMS.get_or_init(|| {
        let mut out: Vec<Option<ItemInfo>> = Vec::with_capacity(1700);
        for line in ITEMS_TSV.lines() {
            if line.is_empty() {
                continue;
            }
            let mut cols = line.split('\t');
            let id: u32 = cols.next().unwrap().parse().unwrap();
            let name = cols.next().unwrap();
            let tool = ToolKind::parse(cols.next().unwrap());
            let speed_x10: u32 = cols.next().unwrap().parse().unwrap();
            let is_solid_placeable = cols.next().unwrap() == "1";
            let is_food = cols.next().unwrap() == "1";
            let idx = id as usize;
            if idx >= out.len() {
                out.resize_with(idx + 1, || None);
            }
            out[idx] = Some(ItemInfo {
                id,
                name,
                tool,
                base_speed: (speed_x10 as f32) / 10.0,
                is_solid_placeable,
                is_food,
            });
        }
        out
    })
}

#[inline]
pub fn block_info(state: u32) -> &'static BlockInfo {
    let table = blocks();
    let idx = table.partition_point(|b| b.end_id < state);
    if let Some(b) = table.get(idx) {
        if state >= b.start_id && state <= b.end_id {
            return match &b.wet {
                Some((is, water)) if is(state - b.start_id) => water,
                _ => b,
            };
        }
    }
    &FALLBACK_BLOCK
}

#[inline]
pub fn item_info(id: u32) -> Option<&'static ItemInfo> {
    items().get(id as usize).and_then(|o| o.as_ref())
}

fn entities() -> &'static [Option<EntityInfo>] {
    ENTITIES.get_or_init(|| {
        let mut out: Vec<Option<EntityInfo>> = Vec::with_capacity(200);
        for line in ENTITIES_TSV.lines() {
            if line.is_empty() {
                continue;
            }
            let mut cols = line.split('\t');
            let id: u32 = cols.next().unwrap().parse().unwrap();
            let name = cols.next().unwrap();
            let kind = match cols.next().unwrap() {
                "item" => EntityKind::Item,
                "hostile" => EntityKind::Hostile,
                _ => EntityKind::Other,
            };
            let idx = id as usize;
            if out.len() <= idx {
                out.resize(idx + 1, None);
            }
            out[idx] = Some(EntityInfo { id, name, kind });
        }
        out
    })
}

#[inline]
pub fn entity_info(id: u32) -> Option<&'static EntityInfo> {
    entities().get(id as usize).and_then(|o| o.as_ref())
}

/// The properties of one block, in the order its state ids count them (the last one fastest).
struct StateProps {
    default_offset: u32,
    props: Vec<(&'static str, Vec<&'static str>)>,
}

fn state_props(name: &str) -> Option<&'static StateProps> {
    static TABLE: OnceLock<std::collections::HashMap<&'static str, StateProps>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            STATES_TSV
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| {
                    let mut cols = l.split('\t');
                    let name = cols.next().unwrap();
                    let default_offset = cols.next().unwrap().parse().unwrap();
                    let props = cols
                        .map(|c| {
                            let (k, v) = c.split_once('=').unwrap();
                            (k, v.split(',').collect())
                        })
                        .collect();
                    (
                        name,
                        StateProps {
                            default_offset,
                            props,
                        },
                    )
                })
                .collect()
        })
        .get(name)
}

/// The state id of a block's default state with `props` set; unknown properties and values are left out, as the
/// client does. None for a block this version does not know.
pub fn state_id<'a>(
    name: &str,
    props: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<u32> {
    let info = find_block_by_name(name)?;
    let Some(sp) = state_props(info.name) else {
        return Some(info.start_id);
    };
    let mut digits = Vec::with_capacity(sp.props.len());
    let mut rest = sp.default_offset;
    for (_, vals) in sp.props.iter().rev() {
        digits.push(rest % vals.len() as u32);
        rest /= vals.len() as u32;
    }
    digits.reverse();
    for (k, v) in props {
        if let Some(i) = sp.props.iter().position(|p| p.0 == k) {
            if let Some(d) = sp.props[i].1.iter().position(|x| *x == v) {
                digits[i] = d as u32;
            }
        }
    }
    let off = sp
        .props
        .iter()
        .zip(&digits)
        .fold(0, |acc, (p, d)| acc * p.1.len() as u32 + d);
    Some(info.start_id + off)
}

/// The properties of a state as (name, value) pairs.
pub fn state_values(state: u32) -> Vec<(&'static str, &'static str)> {
    let info = block_info(state);
    let Some(sp) = state_props(info.name) else {
        return Vec::new();
    };
    let mut rest = state - info.start_id;
    let mut out: Vec<_> = sp
        .props
        .iter()
        .rev()
        .map(|(k, vals)| {
            let v = vals[(rest % vals.len() as u32) as usize];
            rest /= vals.len() as u32;
            (*k, v)
        })
        .collect();
    out.reverse();
    out
}

pub fn find_block_by_name(name: &str) -> Option<&'static BlockInfo> {
    let needle = name.strip_prefix("minecraft:").unwrap_or(name);
    blocks().iter().find(|b| b.name == needle)
}

#[allow(dead_code)]
pub fn find_item_by_name(name: &str) -> Option<&'static ItemInfo> {
    let needle = name.strip_prefix("minecraft:").unwrap_or(name);
    items()
        .iter()
        .filter_map(|o| o.as_ref())
        .find(|i| i.name == needle)
}

/// Vanilla survival break time in ticks (20 Hz). Returns `u64::MAX` for unbreakable blocks.
pub fn break_ticks(
    state: u32,
    tool_item: Option<u32>,
    efficiency_lvl: u8,
    haste_amp: Option<u8>,
    fatigue_amp: Option<u8>,
    on_ground: bool,
    in_water: bool,
) -> u64 {
    let block = block_info(state);
    if block.is_air() || (block.is_fluid() && !block.is_kelp()) {
        return 0;
    }
    let damage = break_progress(
        state,
        tool_item,
        efficiency_lvl,
        haste_amp,
        fatigue_amp,
        on_ground,
        in_water,
    );
    if damage >= 1.0 {
        1
    } else if damage <= 0.0 {
        u64::MAX
    } else {
        (1.0 / damage).ceil() as u64
    }
}

/// The share of the block a tick of digging takes: 1 or more breaks it at once, 0 never.
pub fn break_progress(
    state: u32,
    tool_item: Option<u32>,
    efficiency_lvl: u8,
    haste_amp: Option<u8>,
    fatigue_amp: Option<u8>,
    on_ground: bool,
    in_water: bool,
) -> f32 {
    let block = block_info(state);
    if block.is_unbreakable() || block.hardness < 0.0 {
        return 0.0;
    }
    if block.hardness <= 0.0 {
        return 1.0;
    }

    let item = tool_item.and_then(item_info);
    let item_tool = item.map_or(ToolKind::None, |i| i.tool);
    let is_sword_target = matches!(block.name, "cobweb" | "bamboo" | "bamboo_sapling");
    let is_shears_target =
        block.tool == ToolKind::Shears || block.name.contains("leaves") || block.name == "cobweb";

    let mut correct_tool = block.tool != ToolKind::None && item_tool == block.tool;
    if !correct_tool && item_tool == ToolKind::Shears && is_shears_target {
        correct_tool = true;
    }
    if !correct_tool && item_tool == ToolKind::Sword && is_sword_target {
        correct_tool = true;
    }

    let mut speed = if correct_tool {
        let mut s = item.map_or(1.0, |i| i.base_speed);
        if item_tool == ToolKind::Shears && block.name.contains("leaves") {
            s = 15.0;
        } else if item_tool == ToolKind::Shears && block.name == "cobweb" {
            s = 15.0;
        } else if item_tool == ToolKind::Sword && block.name == "cobweb" {
            s = 15.0;
        }
        s
    } else {
        1.0
    };

    if correct_tool && efficiency_lvl > 0 {
        speed += f32::from(efficiency_lvl).powi(2) + 1.0;
    }
    if let Some(amp) = haste_amp {
        speed *= 1.0 + 0.2 * f32::from(amp.saturating_add(1));
    }
    if let Some(amp) = fatigue_amp {
        let level = i32::from(amp.saturating_add(1)).min(4);
        speed *= 0.3f32.powi(level);
    }
    if in_water {
        speed *= 0.2;
    }
    if !on_ground {
        speed *= 0.2;
    }

    let can_harvest = !block.requires_tool() || correct_tool;
    let divisor = if can_harvest { 30.0 } else { 100.0 };
    speed / block.hardness / divisor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plant_in_water_is_water() {
        let mut seen = [0, 0];
        for state in 0..40_000 {
            let b = block_info(state);
            if matches!(b.name, "glow_lichen" | "hanging_roots") {
                let wet = state_values(state).contains(&("waterlogged", "true"));
                assert_eq!(b.is_water(), wet, "{} {state}", b.name);
                assert!(!b.is_solid());
                seen[usize::from(wet)] += 1;
            }
        }
        assert_eq!(seen, [65, 65]);
    }

    #[test]
    fn block_classifications_match_vanilla_26_3() {
        assert!(block_info(0).is_air());
        assert!(!block_info(0).is_solid());

        let stone = find_block_by_name("stone").unwrap();
        assert!(stone.is_solid());
        assert!(stone.requires_tool());
        assert_eq!(stone.tool, ToolKind::Pickaxe);

        let dirt = find_block_by_name("dirt").unwrap();
        assert!(dirt.is_solid());
        assert!(!dirt.requires_tool());
        assert_eq!(dirt.tool, ToolKind::Shovel);

        let sand = find_block_by_name("sand").unwrap();
        assert!(sand.is_falling());
        assert!(sand.is_solid());

        let bedrock = find_block_by_name("bedrock").unwrap();
        assert!(bedrock.is_unbreakable());

        let water = find_block_by_name("water").unwrap();
        assert!(water.is_water());
        assert!(water.is_fluid());
        assert!(!water.is_solid());
        assert!(water.is_fluid_source(water.source_state_id as u32));
        assert!(!water.is_fluid_source((water.source_state_id + 1) as u32));
        // plants that only grow in water are water: bots with their head in tall seagrass drowned, sure they had air
        for name in [
            "seagrass",
            "tall_seagrass",
            "kelp",
            "kelp_plant",
            "bubble_column",
        ] {
            let plant = find_block_by_name(name).unwrap();
            assert!(plant.is_water() && !plant.is_solid(), "{name}");
        }

        let lava = find_block_by_name("lava").unwrap();
        assert!(lava.is_lava());
        assert!(lava.is_fluid());

        let torch = find_block_by_name("wall_torch").unwrap();
        assert!(torch.is_passable());
        assert!(!torch.is_solid());
        assert_eq!(torch.hardness, 0.0);
    }

    #[test]
    fn break_tick_math_selects_tools_and_haste() {
        let stone = find_block_by_name("stone").unwrap().start_id;
        let dirt = find_block_by_name("dirt").unwrap().start_id;
        let bedrock = find_block_by_name("bedrock").unwrap().start_id;
        let dpick = find_item_by_name("diamond_pickaxe").unwrap().id;
        let dshovel = find_item_by_name("diamond_shovel").unwrap().id;

        // Diamond pickaxe on stone: speed 8 / 1.5 / 30 = 0.1777 -> 6 ticks
        assert_eq!(
            break_ticks(stone, Some(dpick), 0, None, None, true, false),
            6
        );
        // Stone by hand: 1 / 1.5 / 100 = 150 ticks (cannot harvest!)
        assert_eq!(break_ticks(stone, None, 0, None, None, true, false), 150);
        // Diamond pickaxe + Haste III + Efficiency 5 -> instant (1 tick)!
        assert_eq!(
            break_ticks(stone, Some(dpick), 5, Some(2), None, true, false),
            1
        );
        // Diamond shovel on dirt: 8 / 0.5 / 30 = 0.5333 -> 2 ticks; wrong tool = 15 ticks
        assert_eq!(
            break_ticks(dirt, Some(dshovel), 0, None, None, true, false),
            2
        );
        assert_eq!(
            break_ticks(dirt, Some(dpick), 0, None, None, true, false),
            15
        );
        assert_eq!(
            break_ticks(bedrock, Some(dpick), 5, Some(2), None, true, false),
            u64::MAX
        );
    }
}
