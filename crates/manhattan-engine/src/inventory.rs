//! Live player inventory, enchantment/mob-effect tracking, tool selection, and block supply lookup.

use crate::protocol::{MOB_EFFECT_HASTE, MOB_EFFECT_MINING_FATIGUE};
use crate::registry::{ToolKind, break_ticks, item_info};
use crate::wire::{num, read_i16, read_u8};
use anyhow::{Result, ensure};

const COMP_MAX_STACK_SIZE: usize = 1;
const COMP_MAX_DAMAGE: usize = 2;
const COMP_DAMAGE: usize = 3;
const COMP_UNBREAKABLE: usize = 4;
const COMP_ENCHANTMENTS: usize = 13;
const COMP_REPAIR_COST: usize = 19;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotItem {
    pub item_id: u32,
    pub count: u32,
    pub efficiency: u8,
}

/// A click on the way to the server that changes slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotOp {
    /// `had`: what was in the inventory slot. It is something else there as soon as the server has done the swap.
    Swap {
        inv: u8,
        hotbar: u8,
        had: Option<SlotItem>,
    },
    Use {
        hotbar: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotChoice {
    Hotbar(u8),
    SwapFromInv { inv_slot: u8, hotbar_slot: u8 },
}

#[derive(Debug, Clone)]
pub struct OpenContainer {
    pub id: usize,
    pub state_id: i32,
    pub slot_count: usize,
    pub slots: Vec<Option<SlotItem>>,
    /// its contents arrived (they come in a packet after the screen opens; read before, the chest
    /// looked empty and the bot left it)
    pub loaded: bool,
}

#[derive(Debug, Clone)]
pub struct Inventory {
    /// Player container slots `0..=45` (`36..=44` are hotbar `0..=8`, `9..=35` main, `45` offhand).
    pub slots: [Option<SlotItem>; 46],
    /// How often the server wrote each slot: a count it sent replaces what was counted off locally.
    pub server_writes: [u32; 46],
    /// What the server last said is in each slot.
    pub truth: [Option<SlotItem>; 46],
    pub state_id: i32,
    pub held_hotbar: u8,
    pub haste_amp: Option<u8>,
    pub fatigue_amp: Option<u8>,
    pub efficiency_ench_id: Option<usize>,
    pub open_container: Option<OpenContainer>,
    /// The window this bot closed last and how many slots of its own it had. What the server wrote to it before it heard
    /// of that is still on its way, and it does not write it again.
    pub closed: Option<(usize, usize)>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            slots: [None; 46],
            server_writes: [0; 46],
            truth: [None; 46],
            state_id: 0,
            held_hotbar: 0,
            haste_amp: None,
            fatigue_amp: None,
            efficiency_ench_id: None,
            open_container: None,
            closed: None,
        }
    }
}

/// Blocks that move, throw, power or are pushed: none of them goes into a pillar or a bridge. (Out of dirt, a bot bridged with
/// the pistons it was to build with.)
pub fn does_something(name: &str) -> bool {
    [
        "piston",
        "observer",
        "dispenser",
        "dropper",
        "hopper",
        "tnt",
        "redstone",
        "note_block",
        "target",
        "slime",
        "honey",
        "sculk",
        "crafter",
        "shulker",
        "command",
        "respawn_anchor",
    ]
    .iter()
    .any(|k| name.contains(k))
}

impl Inventory {
    fn server_wrote(&mut self, slot: usize, stack: Option<SlotItem>) {
        self.slots[slot] = stack;
        self.truth[slot] = stack;
        self.server_writes[slot] = self.server_writes[slot].wrapping_add(1);
    }

    pub fn hotbar_item(&self, hotbar: u8) -> Option<&SlotItem> {
        let idx = 36 + usize::from(hotbar.min(8));
        self.slots.get(idx).and_then(|s| s.as_ref())
    }

    #[allow(dead_code)]
    pub fn held_item(&self) -> Option<&SlotItem> {
        self.hotbar_item(self.held_hotbar)
    }

    pub fn apply_set_held_slot(&mut self, mut data: &[u8]) -> Result<()> {
        let slot = num(&mut data)?;
        self.held_hotbar = (slot.min(8)) as u8;
        Ok(())
    }

    pub fn apply_open_screen(&mut self, mut data: &[u8]) -> Result<()> {
        let cid = num(&mut data)?;
        let menu_id = num(&mut data)?;
        let slot_count = match menu_id {
            0..=5 => (menu_id + 1) * 9,
            6 | 7 => 9,
            16 => 5,
            20 => 27,
            _ => 27,
        };
        self.open_container = Some(OpenContainer {
            id: cid,
            state_id: 0,
            slot_count,
            slots: vec![None; slot_count + 36],
            loaded: false,
        });
        Ok(())
    }

    pub fn apply_container_close(&mut self, mut data: &[u8]) -> Result<()> {
        let cid = num(&mut data)?;
        if self
            .open_container
            .as_ref()
            .is_some_and(|c| c.id == cid || cid == 0)
        {
            self.open_container = None;
        }
        Ok(())
    }

    /// Closes the open container on this side; its id, for the server.
    pub fn close_container(&mut self) -> Option<usize> {
        let c = self.open_container.take()?;
        self.closed = Some((c.id, c.slot_count));
        Some(c.id)
    }

    /// The player's slot behind slot `u` of the window closed last.
    fn late_slot(&self, cid: usize, u: usize) -> Option<usize> {
        let (id, own) = self.closed?;
        (id == cid && (own..own + 36).contains(&u)).then(|| 9 + u - own)
    }

    /// An open container whose contents have arrived.
    pub fn open_container_loaded(&self) -> bool {
        self.open_container.as_ref().is_some_and(|c| c.loaded)
    }

    pub fn open_container_id(&self) -> Option<usize> {
        self.open_container.as_ref().map(|c| c.id)
    }

    pub fn apply_set_content(&mut self, mut data: &[u8]) -> Result<()> {
        let cid = num(&mut data)?;
        let sid = num(&mut data)? as i32;
        let len = num(&mut data)?;
        let stacks = decode_stacks(data, len, self.efficiency_ench_id)?;
        if cid != 0 {
            if let Some(oc) = self.open_container.as_mut().filter(|c| c.id == cid) {
                oc.state_id = sid;
                oc.loaded = true;
                if len > oc.slots.len() {
                    oc.slots.resize(len, None);
                }
                for (i, stack) in stacks.into_iter().enumerate() {
                    oc.slots[i] = stack;
                    if i >= oc.slot_count {
                        let pk = i - oc.slot_count;
                        if pk < 36 {
                            self.slots[9 + pk] = stack;
                            self.truth[9 + pk] = stack;
                            self.server_writes[9 + pk] = self.server_writes[9 + pk].wrapping_add(1);
                        }
                    }
                }
            } else if self.closed.is_some_and(|c| c.0 == cid) {
                for (i, stack) in stacks.into_iter().enumerate() {
                    if let Some(s) = self.late_slot(cid, i) {
                        self.server_wrote(s, stack);
                    }
                }
            }
            return Ok(());
        }
        self.state_id = sid;
        for (i, stack) in stacks.into_iter().enumerate().take(self.slots.len()) {
            self.server_wrote(i, stack);
        }
        Ok(())
    }

    pub fn apply_set_slot(&mut self, mut data: &[u8]) -> Result<()> {
        let cid = num(&mut data)?;
        let sid = num(&mut data)? as i32;
        let slot = read_i16(&mut data)?;
        if cid != 0 {
            if let Some(oc) = self.open_container.as_mut().filter(|c| c.id == cid) {
                oc.state_id = sid;
                if slot >= 0 {
                    let u = slot as usize;
                    if u < oc.slots.len() {
                        let (stack, _patch_ok) =
                            decode_item_stack(&mut data, self.efficiency_ench_id)?;
                        oc.slots[u] = stack;
                        if u >= oc.slot_count {
                            let pk = u - oc.slot_count;
                            if pk < 36 {
                                self.slots[9 + pk] = stack;
                                self.truth[9 + pk] = stack;
                                self.server_writes[9 + pk] =
                                    self.server_writes[9 + pk].wrapping_add(1);
                            }
                        }
                    }
                }
            } else if let Some(s) = usize::try_from(slot)
                .ok()
                .and_then(|u| self.late_slot(cid, u))
            {
                let (stack, _patch_ok) = decode_item_stack(&mut data, self.efficiency_ench_id)?;
                self.server_wrote(s, stack);
            }
            return Ok(());
        }
        self.state_id = sid;
        if slot >= 0 && (slot as usize) < self.slots.len() {
            let (stack, _patch_ok) = decode_item_stack(&mut data, self.efficiency_ench_id)?;
            self.server_wrote(slot as usize, stack);
        }
        Ok(())
    }

    pub fn apply_set_player_inventory(&mut self, mut data: &[u8]) -> Result<()> {
        let player_slot = num(&mut data)?;
        let (stack, _patch_ok) = decode_item_stack(&mut data, self.efficiency_ench_id)?;
        let container_slot = match player_slot {
            0..=8 => Some(36 + player_slot),
            9..=35 => Some(player_slot),
            40 => Some(45),
            _ => None,
        };
        if let Some(idx) = container_slot {
            self.server_wrote(idx, stack);
        }
        Ok(())
    }

    pub fn apply_update_mob_effect(&mut self, entity_id: i32, mut data: &[u8]) -> Result<()> {
        let eid = num(&mut data)? as i32;
        if eid != entity_id {
            return Ok(());
        }
        let effect_id = num(&mut data)?;
        let amp = num(&mut data)?.min(255) as u8;
        if effect_id == MOB_EFFECT_HASTE {
            self.haste_amp = Some(amp);
        } else if effect_id == MOB_EFFECT_MINING_FATIGUE {
            self.fatigue_amp = Some(amp);
        }
        Ok(())
    }

    pub fn apply_remove_mob_effect(&mut self, entity_id: i32, mut data: &[u8]) -> Result<()> {
        let eid = num(&mut data)? as i32;
        if eid != entity_id {
            return Ok(());
        }
        let effect_id = num(&mut data)?;
        if effect_id == MOB_EFFECT_HASTE {
            self.haste_amp = None;
        } else if effect_id == MOB_EFFECT_MINING_FATIGUE {
            self.fatigue_amp = None;
        }
        Ok(())
    }

    /// best_tool_for's choice and the share of the block one tick with it takes.
    pub fn best_progress_for(
        &self,
        block_state: u32,
        on_ground: bool,
        in_water: bool,
    ) -> (Option<SlotChoice>, f32) {
        let choice = self.best_tool_for(block_state, on_ground, in_water).0;
        let slot = match &choice {
            Some(SlotChoice::Hotbar(h)) => Some(36 + usize::from(*h)),
            Some(SlotChoice::SwapFromInv { inv_slot, .. }) => Some(usize::from(*inv_slot)),
            None => None,
        };
        let item = slot.and_then(|s| self.slots[s].as_ref());
        let p = crate::registry::break_progress(
            block_state,
            item.map(|i| i.item_id),
            item.map_or(0, |i| i.efficiency),
            self.haste_amp,
            self.fatigue_amp,
            on_ground,
            in_water,
        );
        (choice, p)
    }

    /// No other tool here digs the block faster than what is in the hand.
    pub fn held_is_best(&self, block_state: u32) -> bool {
        match self.best_tool_for(block_state, true, false).0 {
            Some(SlotChoice::Hotbar(hb)) => hb == self.held_hotbar.min(8),
            Some(SlotChoice::SwapFromInv { .. }) => false,
            None => true,
        }
    }

    pub fn best_tool_for(
        &self,
        block_state: u32,
        on_ground: bool,
        in_water: bool,
    ) -> (Option<SlotChoice>, u64) {
        let hand_ticks = break_ticks(
            block_state,
            None,
            0,
            self.haste_amp,
            self.fatigue_amp,
            on_ground,
            in_water,
        );
        let mut best_ticks = hand_ticks;
        let mut best_choice = None;

        // First check held hotbar slot so ties keep the current selection.
        let held = self.held_hotbar.min(8);
        if let Some(item) = self.hotbar_item(held) {
            let t = break_ticks(
                block_state,
                Some(item.item_id),
                item.efficiency,
                self.haste_amp,
                self.fatigue_amp,
                on_ground,
                in_water,
            );
            if t < best_ticks {
                best_ticks = t;
                best_choice = Some(SlotChoice::Hotbar(held));
            }
        }

        // Check remaining hotbar slots 0..=8.
        for hb in 0u8..9 {
            if hb == held {
                continue;
            }
            if let Some(item) = self.hotbar_item(hb) {
                let t = break_ticks(
                    block_state,
                    Some(item.item_id),
                    item.efficiency,
                    self.haste_amp,
                    self.fatigue_amp,
                    on_ground,
                    in_water,
                );
                if t < best_ticks {
                    best_ticks = t;
                    best_choice = Some(SlotChoice::Hotbar(hb));
                }
            }
        }

        // Check main inventory 9..=35 if no hotbar slot beats it.
        let swap_target = self.pick_swap_hotbar_slot();
        for inv_idx in 9usize..=35 {
            if let Some(item) = &self.slots[inv_idx] {
                let t = break_ticks(
                    block_state,
                    Some(item.item_id),
                    item.efficiency,
                    self.haste_amp,
                    self.fatigue_amp,
                    on_ground,
                    in_water,
                );
                if t < best_ticks {
                    best_ticks = t;
                    best_choice = Some(SlotChoice::SwapFromInv {
                        inv_slot: inv_idx as u8,
                        hotbar_slot: swap_target,
                    });
                }
            }
        }

        (best_choice, best_ticks)
    }

    pub fn find_placeable_block(&self, preferred: Option<&str>) -> Option<SlotChoice> {
        let pref = preferred.map(|s| s.strip_prefix("minecraft:").unwrap_or(s));
        if let Some(p) = pref {
            if let Some(choice) = self.find_matching_slot(|name| name == p) {
                return Some(choice);
            }
        }
        // Fallback preference order avoids spending rare/structural blocks when dirt/cobble exist.
        for fallback in ["dirt", "cobblestone", "stone", "netherrack", "deepslate"] {
            if let Some(choice) = self.find_matching_slot(|name| name == fallback) {
                return Some(choice);
            }
        }
        self.find_matching_slot(|name| !does_something(name))
    }

    /// An empty bucket to change for a full one with a swap click: in the hotbar (its number), or the window slot of one that
    /// has to go there first. (28 kinds of blocks and six empty buckets in six slots: no full one went in any more.)
    pub fn empty_bucket_to_swap(&self) -> Option<Result<i8, i16>> {
        self.to_swap(|st| item_info(st.item_id).is_some_and(|i| i.name == "bucket"))
    }

    /// The same for a stack of blocks that `kept` does not name.
    pub fn spare_to_swap(&self, kept: impl Fn(&str) -> bool) -> Option<Result<i8, i16>> {
        self.to_swap(|st| {
            is_dumpable_item(st)
                && item_info(st.item_id)
                    .is_some_and(|i| !i.name.ends_with("bucket") && !kept(i.name))
        })
    }

    fn to_swap(&self, which: impl Fn(&SlotItem) -> bool) -> Option<Result<i8, i16>> {
        let ok = |i: usize| self.slots[i].as_ref().is_some_and(&which);
        if let Some(hb) = (0..9).find(|hb| ok(36 + hb)) {
            return Some(Ok(hb as i8));
        }
        let size = self.open_container.as_ref()?.slot_count;
        (9..36).find(|i| ok(*i)).map(|i| Err((size + i - 9) as i16))
    }

    pub fn find_item_named(&self, name: &str) -> Option<SlotChoice> {
        let target = name.strip_prefix("minecraft:").unwrap_or(name);
        let is_ok = |st: &SlotItem| item_info(st.item_id).is_some_and(|info| info.name == target);
        let held = self.held_hotbar.min(8);
        if self.hotbar_item(held).is_some_and(is_ok) {
            return Some(SlotChoice::Hotbar(held));
        }
        for hb in 0u8..9 {
            if self.hotbar_item(hb).is_some_and(is_ok) {
                return Some(SlotChoice::Hotbar(hb));
            }
        }
        let swap_target = self.pick_swap_hotbar_slot();
        for inv_idx in 9usize..=35 {
            if self.slots[inv_idx].as_ref().is_some_and(is_ok) {
                return Some(SlotChoice::SwapFromInv {
                    inv_slot: inv_idx as u8,
                    hotbar_slot: swap_target,
                });
            }
        }
        None
    }

    pub fn find_exact_placeable_block(&self, exact_name: &str) -> Option<SlotChoice> {
        let target = exact_name.strip_prefix("minecraft:").unwrap_or(exact_name);
        self.find_matching_slot(|name| name == target)
            .or_else(|| self.find_item_named(target))
    }

    pub fn best_weapon(&self) -> Option<SlotChoice> {
        let score_of = |st: &SlotItem| -> u32 {
            let Some(info) = item_info(st.item_id) else {
                return 0;
            };
            match info.name {
                "netherite_sword" => 120,
                "diamond_sword" => 110,
                "iron_sword" => 100,
                "stone_sword" => 90,
                "golden_sword" => 85,
                "wooden_sword" => 80,
                "netherite_axe" => 75,
                "diamond_axe" => 70,
                "iron_axe" => 65,
                "stone_axe" => 60,
                "golden_axe" => 55,
                "wooden_axe" => 50,
                _ => 0,
            }
        };
        let mut best_score = 0u32;
        let mut best: Option<SlotChoice> = None;
        for hb in 0u8..9 {
            if let Some(st) = self.hotbar_item(hb) {
                let s = score_of(st);
                if s > best_score {
                    best_score = s;
                    best = Some(SlotChoice::Hotbar(hb));
                }
            }
        }
        let swap_target = self.pick_swap_hotbar_slot();
        for inv_idx in 9usize..=35 {
            if let Some(st) = &self.slots[inv_idx] {
                let s = score_of(st);
                if s > best_score {
                    best_score = s;
                    best = Some(SlotChoice::SwapFromInv {
                        inv_slot: inv_idx as u8,
                        hotbar_slot: swap_target,
                    });
                }
            }
        }
        best
    }

    pub fn find_food(&self, health: f32) -> Option<(SlotChoice, bool)> {
        let rank_food = |st: &SlotItem| -> u8 {
            let Some(info) = item_info(st.item_id) else {
                return 0;
            };
            if !info.is_food {
                return 0;
            }
            if matches!(
                info.name,
                "rotten_flesh" | "spider_eye" | "poisonous_potato" | "pufferfish" | "chorus_fruit"
            ) {
                return 0;
            }
            if info.name == "golden_apple" || info.name == "enchanted_golden_apple" {
                return if health <= 10.0 { 3 } else { 1 };
            }
            2
        };
        if let Some(off) = &self.slots[45] {
            if rank_food(off) >= 2 {
                return Some((SlotChoice::Hotbar(self.held_hotbar.min(8)), true));
            }
        }
        let mut best_rank = 0u8;
        let mut best: Option<SlotChoice> = None;
        for hb in 0u8..9 {
            if let Some(st) = self.hotbar_item(hb) {
                let r = rank_food(st);
                if r > best_rank {
                    best_rank = r;
                    best = Some(SlotChoice::Hotbar(hb));
                }
            }
        }
        let swap_target = self.pick_swap_hotbar_slot();
        for inv_idx in 9usize..=35 {
            if let Some(st) = &self.slots[inv_idx] {
                let r = rank_food(st);
                if r > best_rank {
                    best_rank = r;
                    best = Some(SlotChoice::SwapFromInv {
                        inv_slot: inv_idx as u8,
                        hotbar_slot: swap_target,
                    });
                }
            }
        }
        best.map(|c| (c, false))
    }

    /// How many of a wanted kind the bot carries: a tool name counts its kind at any tier (an iron sword
    /// for "diamond_sword"), "food" counts any good food, anything else its own name.
    pub fn count_kind(&self, kind: &str) -> u32 {
        let kind = kind.strip_prefix("minecraft:").unwrap_or(kind);
        let cat = tool_category(kind);
        (9..=45)
            .filter_map(|i| self.slots.get(i).and_then(|s| s.as_ref()))
            .filter_map(|st| item_info(st.item_id).map(|i| (st, i)))
            .filter(|(_, i)| match cat {
                Some(c) => tool_category(i.name) == Some(c),
                None if kind == "food" => good_food(i.name, i.is_food),
                None => i.name == kind,
            })
            .map(|(st, _)| st.count)
            .sum()
    }

    /// Items in the main inventory, hotbar and offhand.
    pub fn count_player_items(&self) -> u32 {
        (9..=45)
            .filter_map(|i| self.slots.get(i).and_then(|s| s.as_ref()))
            .map(|s| s.count)
            .sum()
    }

    /// Empty slots of the main inventory and hotbar.
    pub fn free_player_slots(&self) -> u32 {
        (9..=44)
            .filter(|&i| self.slots.get(i).is_none_or(|s| s.is_none()))
            .count() as u32
    }

    /// A stack asked of the open container: gone from there until the server says otherwise.
    pub fn asked_for(&mut self, slot: i16) {
        if let Some(s) = self
            .open_container
            .as_mut()
            .and_then(|c| c.slots.get_mut(slot as usize))
        {
            *s = None;
        }
    }

    /// The best item in the open container for one of `kinds` (see count_kind): the highest tier of a tool
    /// (netherite, diamond, iron, copper, stone, gold, wood), else the biggest stack.
    pub fn best_container_take(&self, kinds: &[String]) -> Option<(usize, i32, i16, &'static str)> {
        let oc = self.open_container.as_ref()?;
        let mut best: Option<(u32, i16, &'static str)> = None;
        for (idx, slot) in oc.slots.iter().take(oc.slot_count).enumerate() {
            let Some(st) = slot else { continue };
            let Some(info) = item_info(st.item_id) else {
                continue;
            };
            let cat = tool_category(info.name);
            let score = kinds.iter().find_map(|k| {
                let k = k.strip_prefix("minecraft:").unwrap_or(k);
                match tool_category(k) {
                    Some(c) if cat == Some(c) => Some(1000 + tool_tier(info.name)),
                    Some(_) => None,
                    None if k == "food" && good_food(info.name, info.is_food) => Some(st.count),
                    None if k == info.name => Some(st.count),
                    None => None,
                }
            });
            let Some(score) = score else { continue };
            if best.is_none_or(|b| score > b.0) {
                best = Some((score, idx as i16, info.name));
            }
        }
        best.map(|(_, slot, name)| (oc.id, oc.state_id, slot, name))
    }

    /// Whether a base trip puts this player item away: no tool, food, bucket or bow, and what stays of its kind is
    /// still the count in `keep`. Spare armour goes too (the bots never put any on), and arrows without a bow: 25
    /// stacks of dirt and 9 pieces of armour left a bot no slot for a pickaxe.
    fn is_trip_surplus(&self, st: &SlotItem, keep: &[(String, u32)]) -> bool {
        let Some(info) = item_info(st.item_id) else {
            return false;
        };
        let has = |names: &[&str]| {
            (0..36)
                .filter_map(|pk| self.player_item(pk))
                .any(|i| item_info(i.item_id).is_some_and(|i| names.contains(&i.name)))
        };
        let arrow = matches!(info.name, "arrow" | "spectral_arrow");
        let junk = is_armour(info.name) || info.is_food && !good_food(info.name, true);
        if matches!(info.name, "bow" | "crossbow") || !(junk || is_dumpable_item(st)) {
            return false;
        }
        let need = keep
            .iter()
            .filter(|(k, _)| k.strip_prefix("minecraft:").unwrap_or(k) == info.name)
            .map(|(_, n)| *n)
            .chain((arrow && has(&["bow", "crossbow"])).then_some(64))
            .max()
            .unwrap_or(0);
        let have: u32 = (0..36)
            .filter_map(|pk| self.player_item(pk))
            .filter(|i| i.item_id == st.item_id)
            .map(|i| i.count)
            .sum();
        have.saturating_sub(st.count) >= need
    }

    /// A player slot (in the open container's numbering) to put away on a dump trip (see is_trip_surplus); the
    /// container must have room for it.
    pub fn trip_dump_slot(
        &self,
        keep: &[(String, u32)],
    ) -> Option<(usize, i32, i16, &'static str)> {
        let oc = self.open_container.as_ref()?;
        (0..36).find_map(|pk| {
            let st = self.player_item(pk)?;
            (self.is_trip_surplus(st, keep) && self.container_has_space_for(st.item_id))
                .then(|| item_info(st.item_id))
                .flatten()
                .map(|i| (oc.id, oc.state_id, (oc.slot_count + pk) as i16, i.name))
        })
    }

    /// An empty bucket to hand in at the chest the full ones come from. Each one emptied stays in its own slot: after 30
    /// of them the pack was full, and the bot came back from every trip without water.
    pub fn empty_bucket_back(&self, keep: &[(String, u32)]) -> Option<(usize, i32, i16)> {
        let oc = self.open_container.as_ref()?;
        let need = keep
            .iter()
            .filter(|(k, _)| k.strip_prefix("minecraft:").unwrap_or(k) == "bucket")
            .map(|k| k.1)
            .max()
            .unwrap_or(0);
        let have = self.count_kind("bucket");
        (0..36).find_map(|pk| {
            let st = self.player_item(pk)?;
            (item_info(st.item_id)?.name == "bucket"
                && have.saturating_sub(st.count) >= need
                && self.container_has_space_for(st.item_id))
            .then(|| (oc.id, oc.state_id, (oc.slot_count + pk) as i16))
        })
    }

    /// Something a dump trip would put away (see trip_dump_slot).
    pub fn has_trip_dumpable(&self, keep: &[(String, u32)]) -> bool {
        (0..36)
            .filter_map(|pk| self.player_item(pk))
            .any(|st| self.is_trip_surplus(st, keep))
    }

    /// With no free slot left: the hotbar slot (0..9) whose surplus may go into the chest in exchange for a tool.
    pub fn trip_swap_slot(&self, keep: &[(String, u32)]) -> Option<i8> {
        if (0..36).any(|pk| self.player_item(pk).is_none()) {
            return None;
        }
        (0..9).find(|&hb| {
            self.player_item(27 + hb as usize)
                .is_some_and(|st| self.is_trip_surplus(st, keep))
        })
    }

    pub fn find_container_item(&self, item_name: &str) -> Option<(usize, i32, i16, u32)> {
        let oc = self.open_container.as_ref()?;
        let target = item_name.strip_prefix("minecraft:").unwrap_or(item_name);
        for (idx, slot) in oc.slots.iter().take(oc.slot_count).enumerate() {
            if let Some(st) = slot {
                if item_info(st.item_id).is_some_and(|i| i.name == target) {
                    return Some((oc.id, oc.state_id, idx as i16, st.count));
                }
            }
        }
        None
    }

    pub fn container_has_space_for(&self, item_id: u32) -> bool {
        let Some(oc) = self.open_container.as_ref() else {
            return false;
        };
        oc.slots.iter().take(oc.slot_count).any(|slot| match slot {
            None => true,
            Some(st) => st.item_id == item_id && st.count < 64,
        })
    }

    /// The player's item in main-inventory order (0..27 main, 27..36 hotbar): the open container's view of it,
    /// else the inventory's.
    fn player_item(&self, pk: usize) -> Option<&SlotItem> {
        self.open_container
            .as_ref()
            .and_then(|oc| oc.slots.get(oc.slot_count + pk))
            .and_then(|s| s.as_ref())
            .or_else(|| self.slots.get(9 + pk).and_then(|s| s.as_ref()))
    }

    /// What dump() puts away, by player_item index. Like the client (ChestProcess.keepPlan) the first stack of
    /// sealing blocks stays, hotbar first: without one a later clear_area cannot plug the fluid beside its blocks.
    fn dumpable_player_items(&self) -> impl Iterator<Item = (usize, &SlotItem)> {
        let mut reserve = SEAL_RESERVE;
        let mut keep = [false; 36];
        for pk in (27..36).chain(0..27) {
            if reserve == 0 {
                break;
            }
            if let Some(st) = self.player_item(pk).filter(|st| is_seal_item(st)) {
                keep[pk] = true;
                reserve = reserve.saturating_sub(st.count);
            }
        }
        (0..36usize)
            .filter(move |pk| !keep[*pk])
            .filter_map(|pk| self.player_item(pk).map(|st| (pk, st)))
            .filter(|(_, st)| is_dumpable_item(st))
    }

    pub fn has_dumpable_player_items(&self) -> bool {
        self.dumpable_player_items().next().is_some()
    }

    pub fn find_dumpable_player_slot_in_container(&self) -> Option<(usize, i32, i16)> {
        let oc = self.open_container.as_ref()?;
        self.dumpable_player_items()
            .find(|(_, st)| self.container_has_space_for(st.item_id))
            .map(|(pk, _)| (oc.id, oc.state_id, (oc.slot_count + pk) as i16))
    }

    /// Items dump() would put away (everything but tools, armour, food, buckets and the sealing reserve).
    pub fn count_dumpable(&self) -> u32 {
        self.dumpable_player_items().map(|(_, st)| st.count).sum()
    }

    pub fn has_placeable_block(&self, preferred: Option<&str>) -> bool {
        self.find_placeable_block(preferred).is_some()
    }

    /// Blocks to pillar and bridge with, all kinds together.
    pub fn count_placeable(&self) -> u32 {
        (9..=44)
            .filter_map(|i| self.slots.get(i).and_then(|s| s.as_ref()))
            .filter(|st| {
                item_info(st.item_id)
                    .is_some_and(|i| i.is_solid_placeable && !does_something(i.name))
            })
            .map(|st| st.count)
            .sum()
    }

    pub fn count_item_named(&self, name: &str) -> u32 {
        let target = name.strip_prefix("minecraft:").unwrap_or(name);
        (9..=45)
            .filter_map(|idx| self.slots.get(idx).and_then(|s| s.as_ref()))
            .filter(|st| item_info(st.item_id).is_some_and(|i| i.name == target))
            .map(|st| st.count)
            .sum()
    }

    /// Counts one item off a hotbar slot; what was taken (count 1) and the slot's server writes so far, for
    /// give_back_hotbar.
    pub fn consume_one_hotbar(&mut self, hotbar_slot: u8) -> Option<(SlotItem, u32)> {
        let idx = 36 + usize::from(hotbar_slot.min(8));
        let st = self.slots[idx].as_mut()?;
        let taken = SlotItem { count: 1, ..*st };
        if st.count <= 1 {
            self.slots[idx] = None;
        } else {
            st.count -= 1;
        }
        Some((taken, self.server_writes[idx]))
    }

    /// Undoes consume_one_hotbar for a click the server refused, unless the server wrote the slot since: its
    /// count never had this item taken off, and one more on top was a block that does not exist. Every click
    /// with it was refused and given back again, and a build stood still with the next stack untouched.
    pub fn give_back_hotbar(&mut self, hotbar_slot: u8, (taken, writes): (SlotItem, u32)) {
        let idx = 36 + usize::from(hotbar_slot.min(8));
        if self.server_writes[idx] != writes {
            return;
        }
        match &mut self.slots[idx] {
            slot @ None => *slot = Some(taken),
            Some(st) if st.item_id == taken.item_id && st.count < 64 => st.count += 1,
            Some(_) => {}
        }
    }

    /// How often the server wrote any slot.
    pub fn writes(&self) -> u32 {
        self.server_writes.iter().fold(0, |a, w| a.wrapping_add(*w))
    }

    /// The server wrote slots before it came to the clicks still under way (`ops`, in order): what those slots will be
    /// once it has. (Without that a stack of 16 counted as 58 after a burst, or one swapped away was still there, and the
    /// clicks with it were all refused.)
    pub fn replay(&mut self, ops: &[SlotOp]) {
        for op in ops {
            let (hb, inv) = match op {
                SlotOp::Swap { inv, hotbar, .. } => (*hotbar, Some(usize::from(*inv))),
                SlotOp::Use { hotbar } => (*hotbar, None),
            };
            for i in [Some(36 + usize::from(hb.min(8))), inv]
                .into_iter()
                .flatten()
            {
                self.slots[i] = self.truth[i];
            }
        }
        for op in ops {
            match op {
                SlotOp::Swap { inv, hotbar, .. } => self
                    .slots
                    .swap(usize::from(*inv), 36 + usize::from((*hotbar).min(8))),
                SlotOp::Use { hotbar } => {
                    let slot = &mut self.slots[36 + usize::from((*hotbar).min(8))];
                    match slot {
                        Some(st) if st.count > 1 => st.count -= 1,
                        _ => *slot = None,
                    }
                }
            }
        }
    }

    /// A shield is in the other hand.
    pub fn shield_ready(&self) -> bool {
        self.slots[45]
            .as_ref()
            .and_then(|s| item_info(s.item_id))
            .is_some_and(|i| i.name == "shield")
    }

    /// The slot of a shield to take into the other hand, when that hand is empty.
    pub fn shield_to_equip(&self) -> Option<usize> {
        if self.slots[45].is_some() || self.open_container.is_some() {
            return None;
        }
        (9..45).find(|&i| {
            self.slots[i]
                .as_ref()
                .and_then(|s| item_info(s.item_id))
                .is_some_and(|i| i.name == "shield")
        })
    }

    pub fn apply_local_swap(&mut self, inv_slot: u8, hotbar_slot: u8) {
        let a = usize::from(inv_slot);
        let b = 36 + usize::from(hotbar_slot.min(8));
        if a < self.slots.len() && b < self.slots.len() {
            self.slots.swap(a, b);
        }
    }

    fn find_matching_slot(&self, pred: impl Fn(&str) -> bool) -> Option<SlotChoice> {
        let is_ok = |st: &SlotItem| {
            item_info(st.item_id).is_some_and(|info| info.is_solid_placeable && pred(info.name))
        };
        let held = self.held_hotbar.min(8);
        if self.hotbar_item(held).is_some_and(is_ok) {
            return Some(SlotChoice::Hotbar(held));
        }
        for hb in 0u8..9 {
            if self.hotbar_item(hb).is_some_and(is_ok) {
                return Some(SlotChoice::Hotbar(hb));
            }
        }
        let swap_target = self.pick_swap_hotbar_slot();
        for inv_idx in 9usize..=35 {
            if self.slots[inv_idx].as_ref().is_some_and(is_ok) {
                return Some(SlotChoice::SwapFromInv {
                    inv_slot: inv_idx as u8,
                    hotbar_slot: swap_target,
                });
            }
        }
        None
    }

    fn pick_swap_hotbar_slot(&self) -> u8 {
        for hb in (0u8..9).rev() {
            if self.hotbar_item(hb).is_none() {
                return hb;
            }
        }
        for hb in (0u8..9).rev() {
            let is_tool = self
                .hotbar_item(hb)
                .and_then(|s| item_info(s.item_id))
                .is_some_and(|i| i.tool != crate::registry::ToolKind::None || i.is_food);
            if !is_tool {
                return hb;
            }
        }
        8
    }
}

/// Sealing blocks a dump leaves in the inventory (the client's JUNK_KEEP).
const SEAL_RESERVE: u32 = 64;

/// The client's list (dev.buildtools.Api.SealBlocks).
const SEAL_ITEMS: [&str; 10] = [
    "cobblestone",
    "dirt",
    "cobbled_deepslate",
    "netherrack",
    "andesite",
    "diorite",
    "granite",
    "tuff",
    "stone",
    "deepslate",
];

fn is_seal_item(st: &SlotItem) -> bool {
    item_info(st.item_id).is_some_and(|i| SEAL_ITEMS.contains(&i.name))
}

fn is_armour(name: &str) -> bool {
    ["_helmet", "_chestplate", "_leggings", "_boots"]
        .iter()
        .any(|e| name.ends_with(e))
}

fn is_dumpable_item(st: &SlotItem) -> bool {
    let Some(info) = item_info(st.item_id) else {
        return false;
    };
    if info.tool != ToolKind::None || info.is_food {
        return false;
    }
    if info.name.ends_with("_sword")
        || info.name.ends_with("_helmet")
        || info.name.ends_with("_chestplate")
        || info.name.ends_with("_leggings")
        || info.name.ends_with("_boots")
    {
        return false;
    }
    !matches!(
        info.name,
        "water_bucket" | "bucket" | "shield" | "totem_of_undying" | "torch"
    )
}

/// The `n` stacks of a window's contents. Behind a stack with data of an unknown kind it goes on where all the rest reads
/// without a fault to the packet's end; if there is no such place, the stacks up to that one are all there is.
fn decode_stacks(
    mut b: &[u8],
    n: usize,
    efficiency_ench_id: Option<usize>,
) -> Result<Vec<Option<SlotItem>>> {
    let mut out = Vec::new();
    while out.len() < n {
        let (stack, whole) = decode_item_stack(&mut b, efficiency_ench_id)?;
        out.push(stack);
        if !whole {
            let mut tries = 500_000;
            let at = next_stack(b, n - out.len(), 2, usize::MAX, &mut tries).map(|a| a.0);
            let item = stack.and_then(|s| item_info(s.item_id)).map(|i| i.name);
            crate::ledger::emit(
                serde_json::json!({"event":"unknown_item_data","item":item,"slot":out.len() - 1,"of":n,"passed":at}),
            );
            let Some(at) = at else { break };
            b = &b[at..];
        }
    }
    Ok(out)
}

/// How far on in `b` the last `n` stacks of a window start (after them comes the one on the cursor, and nothing else), and
/// how many bytes are passed over in all. `more`: so many of them may have data of an unknown kind themselves.
/// Bytes out of the middle of such data can read like items too: the way that passes over the fewest is the right one.
fn next_stack(
    b: &[u8],
    n: usize,
    more: u32,
    under: usize,
    tries: &mut u32,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for at in 0..b.len() {
        let limit = best.map_or(under, |b| b.1);
        if at >= limit {
            break;
        }
        let mut rest = &b[at..];
        let mut left = n + 1;
        let passed = loop {
            if left == 0 {
                break rest.is_empty().then_some(at);
            }
            if *tries == 0 {
                return best;
            }
            *tries -= 1;
            left -= 1;
            match decode_stack(&mut rest, None, true) {
                Ok((Some(s), _))
                    if s.count > 99 || s.item_id == 0 || item_info(s.item_id).is_none() =>
                {
                    break None;
                }
                Ok((_, true)) => {}
                Ok((_, false)) if more > 0 && left > 0 => {
                    break next_stack(rest, left - 1, more - 1, limit - at, tries)
                        .map(|a| at + a.1);
                }
                _ => break None,
            }
        };
        if let Some(all) = passed.filter(|p| *p < limit) {
            best = Some((at, all));
        }
    }
    best
}

fn decode_item_stack(
    b: &mut &[u8],
    efficiency_ench_id: Option<usize>,
) -> Result<(Option<SlotItem>, bool)> {
    decode_stack(b, efficiency_ench_id, false)
}

/// `strict`: an error for what the server would not send (a kind of data twice, or one that does not exist).
fn decode_stack(
    b: &mut &[u8],
    efficiency_ench_id: Option<usize>,
    strict: bool,
) -> Result<(Option<SlotItem>, bool)> {
    let count = num(b)? as u32;
    if count == 0 {
        return Ok((None, true));
    }
    let item_id = num(b)? as u32;
    let added = num(b)?;
    let removed = num(b)?;
    let mut efficiency = 0u8;
    let mut patch_ok = true;
    let mut seen = 0u128;

    for _ in 0..added {
        let comp_id = num(b)?;
        if strict {
            ensure!(
                comp_id < crate::components::KINDS && seen & 1 << comp_id == 0,
                "no item data"
            );
            seen |= 1 << comp_id;
        }
        match comp_id {
            COMP_MAX_STACK_SIZE | COMP_MAX_DAMAGE | COMP_DAMAGE | COMP_REPAIR_COST => {
                let _ = num(b)?;
            }
            COMP_UNBREAKABLE => {}
            COMP_ENCHANTMENTS => {
                let n = num(b)?;
                for _ in 0..n {
                    let ench_id = num(b)?;
                    let lvl = num(b)?;
                    if efficiency_ench_id.is_some_and(|id| id == ench_id) {
                        efficiency = lvl.min(255) as u8;
                    }
                }
            }
            _ => match crate::components::skip(b, comp_id) {
                Ok(true) => {}
                Err(e) if strict => return Err(e),
                _ => {
                    patch_ok = false;
                    break;
                }
            },
        }
    }
    if patch_ok {
        for _ in 0..removed {
            let _ = num(b)?;
        }
    }

    Ok((
        Some(SlotItem {
            item_id,
            count,
            efficiency,
        }),
        patch_ok,
    ))
}

pub fn decode_login_entity_id(mut data: &[u8]) -> Result<i32> {
    ensure!(data.len() >= 4, "truncated login packet");
    let raw = [data[0], data[1], data[2], data[3]];
    let _ = read_u8(&mut data)?;
    Ok(i32::from_be_bytes(raw))
}

pub fn tool_category(name: &str) -> Option<&'static str> {
    if name.ends_with("_pickaxe") {
        Some("pickaxe")
    } else if name.ends_with("_shovel") {
        Some("shovel")
    } else if name.ends_with("_axe") {
        Some("axe")
    } else if name.ends_with("_sword") {
        Some("sword")
    } else {
        None
    }
}

pub fn tool_tier(name: &str) -> u32 {
    match name.split('_').next().unwrap_or("") {
        "netherite" => 60,
        "diamond" => 50,
        "iron" => 40,
        "copper" => 35,
        "stone" => 30,
        "golden" => 20,
        "wooden" => 10,
        _ => 5,
    }
}

fn good_food(name: &str, is_food: bool) -> bool {
    is_food
        && !matches!(
            name,
            "rotten_flesh" | "spider_eye" | "poisonous_potato" | "pufferfish" | "chorus_fruit"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::find_block_by_name;
    use crate::registry::find_item_by_name;
    use crate::wire::var;

    #[test]
    fn a_late_slot_update_does_not_bring_blocks_back() {
        let mut inv = Inventory::default();
        let dirt = |count| {
            Some(SlotItem {
                item_id: 28,
                count,
                efficiency: 0,
            })
        };
        inv.server_wrote(40, dirt(64));
        for _ in 0..48 {
            inv.consume_one_hotbar(4);
        }
        // the server had done 6 of the 48 clicks when it wrote the slot
        inv.server_wrote(40, dirt(58));
        inv.replay(&[SlotOp::Use { hotbar: 4 }; 42]);
        assert_eq!(inv.hotbar_item(4).unwrap().count, 16);
        // and had not come to the swap of the next stack
        inv.server_wrote(40, dirt(2));
        inv.server_wrote(9, dirt(64));
        let (used, swap) = (
            SlotOp::Use { hotbar: 4 },
            SlotOp::Swap {
                inv: 9,
                hotbar: 4,
                had: dirt(64),
            },
        );
        inv.replay(&[used, used, swap, used]);
        assert_eq!(inv.hotbar_item(4).unwrap().count, 63);
        assert!(inv.slots[9].is_none());
    }

    #[test]
    fn picks_best_tool_and_swaps_from_main_inventory() {
        let mut inv = Inventory::default();
        let dirt = find_block_by_name("dirt").unwrap().start_id;
        let stone = find_block_by_name("stone").unwrap().start_id;
        let dpick = find_item_by_name("diamond_pickaxe").unwrap().id;
        let dshovel = find_item_by_name("diamond_shovel").unwrap().id;
        let bread = find_item_by_name("bread").unwrap().id;

        inv.slots[36] = Some(SlotItem {
            item_id: dpick,
            count: 1,
            efficiency: 5,
        });
        inv.slots[37] = Some(SlotItem {
            item_id: bread,
            count: 8,
            efficiency: 0,
        });
        inv.slots[12] = Some(SlotItem {
            item_id: dshovel,
            count: 1,
            efficiency: 5,
        });

        let (choice_stone, t_stone) = inv.best_tool_for(stone, true, false);
        assert_eq!(choice_stone, Some(SlotChoice::Hotbar(0)));
        assert_eq!(t_stone, 2);

        let (choice_dirt, t_dirt) = inv.best_tool_for(dirt, true, false);
        assert!(matches!(
            choice_dirt,
            Some(SlotChoice::SwapFromInv { inv_slot: 12, .. })
        ));
        assert_eq!(t_dirt, 1);
    }

    #[test]
    fn reads_on_behind_items_with_data_of_their_own() {
        let id = |n: &str| find_item_by_name(n).unwrap().id as usize;
        let plain = |n: &str| [var(1), var(id(n)), var(0), var(0)].concat();
        let bottle = [
            var(1),
            var(id("ominous_bottle")),
            var(1),
            var(0),
            var(65),
            var(1),
        ]
        .concat();
        // can_break (here: a list of one, for one block) is not in the table: the packet's end shows what is behind it
        let odd = [
            var(1),
            var(id("diamond_shovel")),
            var(1),
            var(0),
            var(15),
            vec![1, 1, 2, 1, 0, 0, 0, 0],
        ]
        .concat();
        for first in [vec![&bottle], vec![&odd], vec![&odd, &bottle, &odd]] {
            let mut pkt = [var(3), var(1), var(27 + 36)].concat();
            first.iter().for_each(|i| pkt.extend(*i));
            pkt.extend(plain("diamond_pickaxe"));
            pkt.extend(vec![0; 26 - first.len()]);
            pkt.extend(plain("bread"));
            pkt.extend([0; 35]);
            pkt.push(0);
            let mut inv = Inventory::default();
            inv.apply_open_screen(&[var(3), var(2)].concat()).unwrap();
            inv.apply_set_content(&pkt).unwrap();
            let want = ["diamond_pickaxe".to_owned()];
            assert_eq!(
                inv.best_container_take(&want).map(|t| (t.2, t.3)),
                Some((first.len() as i16, "diamond_pickaxe"))
            );
            assert_eq!(inv.slots[9].map(|s| s.item_id as usize), Some(id("bread")));
        }
    }

    #[test]
    fn decodes_set_slot_with_unbreakable_and_enchantments() {
        let mut inv = Inventory {
            efficiency_ench_id: Some(7),
            ..Default::default()
        };
        let dpick = find_item_by_name("diamond_pickaxe").unwrap().id as usize;
        // container_id=0, state_id=4, slot=36, count=1, item=dpick, added=2 (UNBREAKABLE=4, ENCHANTMENTS=13), removed=0
        let mut pkt = Vec::new();
        pkt.extend(var(0));
        pkt.extend(var(4));
        pkt.extend(36i16.to_be_bytes());
        pkt.extend(var(1));
        pkt.extend(var(dpick));
        pkt.extend(var(2));
        pkt.extend(var(0));
        pkt.extend(var(COMP_UNBREAKABLE));
        pkt.extend(var(COMP_ENCHANTMENTS));
        pkt.extend(var(1));
        pkt.extend(var(7));
        pkt.extend(var(5));

        inv.apply_set_slot(&pkt).unwrap();
        let st = inv.hotbar_item(0).unwrap();
        assert_eq!(st.item_id, dpick as u32);
        assert_eq!(st.efficiency, 5);
    }

    #[test]
    fn counts_kinds_at_any_tier_and_takes_the_best_tier_there_is() {
        let mut inv = Inventory::default();
        let id = |n: &str| find_item_by_name(n).unwrap().id;
        inv.slots[36] = Some(SlotItem {
            item_id: id("stone_pickaxe"),
            count: 1,
            efficiency: 0,
        });
        inv.slots[10] = Some(SlotItem {
            item_id: id("bread"),
            count: 5,
            efficiency: 0,
        });
        assert_eq!(inv.count_kind("diamond_pickaxe"), 1);
        assert_eq!(inv.count_kind("diamond_sword"), 0);
        assert_eq!(inv.count_kind("food"), 5);
        assert_eq!(inv.count_kind("minecraft:bread"), 5);
        assert_eq!(inv.free_player_slots(), 34);
        assert_eq!(tool_tier("iron_sword"), 40);
        assert!(tool_tier("diamond_sword") > tool_tier("copper_sword"));
        assert_eq!(tool_category("diamond_pickaxe"), Some("pickaxe"));
        assert_eq!(tool_category("golden_axe"), Some("axe"));
    }

    #[test]
    fn a_full_bot_puts_its_surplus_away_and_swaps_for_a_tool() {
        let mut inv = Inventory::default();
        let item = |n: &str, count| {
            Some(SlotItem {
                item_id: find_item_by_name(n).unwrap().id,
                count,
                efficiency: 0,
            })
        };
        let keep = vec![("dirt".to_owned(), 128)];
        inv.slots[36] = item("dirt", 64);
        inv.slots[37] = item("dirt", 64);
        assert!(!inv.has_trip_dumpable(&keep));
        inv.slots[38] = item("dirt", 1);
        assert!(inv.has_trip_dumpable(&keep));
        inv.slots[38] = item("golden_helmet", 1);
        assert!(inv.has_trip_dumpable(&keep));
        inv.slots[38] = item("arrow", 64);
        assert!(inv.has_trip_dumpable(&keep));
        inv.slots[39] = item("bow", 1);
        assert!(!inv.has_trip_dumpable(&keep));
        inv.slots[40] = item("rotten_flesh", 3);
        assert!(inv.has_trip_dumpable(&keep));
        inv.slots[40] = item("diamond_pickaxe", 1);
        assert!(!inv.has_trip_dumpable(&keep));
        // a swap only when there is no free slot, and never of a tool or what is kept
        for i in 9..36 {
            inv.slots[i] = item("bread", 64);
        }
        for i in 41..=44 {
            inv.slots[i] = item("diamond_shovel", 1);
        }
        assert_eq!(inv.trip_swap_slot(&keep), None);
        inv.slots[44] = item("iron_boots", 1);
        assert_eq!(inv.trip_swap_slot(&keep), Some(8));
        inv.slots[20] = None;
        assert_eq!(inv.trip_swap_slot(&keep), None);
    }

    #[test]
    fn a_refused_placement_gives_its_block_back() {
        let mut inv = Inventory::default();
        let dirt = find_item_by_name("dirt").unwrap().id;
        inv.slots[37] = Some(SlotItem {
            item_id: dirt,
            count: 1,
            efficiency: 0,
        });
        let taken = inv.consume_one_hotbar(1).unwrap();
        assert!(!inv.has_placeable_block(None));
        inv.give_back_hotbar(1, taken);
        assert_eq!(inv.count_item_named("dirt"), 1);
        assert!(inv.consume_one_hotbar(5).is_none());
        // two clicks, the first accepted: the server's count (0 left) arrives before the second is refused
        let taken = inv.consume_one_hotbar(1).unwrap();
        inv.server_wrote(37, None);
        inv.give_back_hotbar(1, taken);
        assert_eq!(inv.count_item_named("dirt"), 0);
    }

    #[test]
    fn best_weapon_food_and_open_container_dump_and_take() {
        let mut inv = Inventory::default();
        let dpick = find_item_by_name("diamond_pickaxe").unwrap().id;
        let isword = find_item_by_name("iron_sword").unwrap().id;
        let bread = find_item_by_name("bread").unwrap().id;
        let gapple = find_item_by_name("golden_apple").unwrap().id;
        let tuff = find_item_by_name("tuff").unwrap().id;
        let sapling = find_item_by_name("oak_sapling").unwrap().id;

        inv.slots[36] = Some(SlotItem {
            item_id: dpick,
            count: 1,
            efficiency: 0,
        });
        inv.slots[10] = Some(SlotItem {
            item_id: isword,
            count: 1,
            efficiency: 0,
        });
        inv.slots[11] = Some(SlotItem {
            item_id: gapple,
            count: 2,
            efficiency: 0,
        });
        inv.slots[37] = Some(SlotItem {
            item_id: bread,
            count: 12,
            efficiency: 0,
        });
        inv.slots[12] = Some(SlotItem {
            item_id: tuff,
            count: 64,
            efficiency: 0,
        });
        // the first stack of sealing blocks (hotbar first) is not dumped
        assert!(!inv.has_dumpable_player_items());
        inv.slots[38] = Some(SlotItem {
            item_id: tuff,
            count: 64,
            efficiency: 0,
        });

        assert!(matches!(
            inv.best_weapon(),
            Some(SlotChoice::SwapFromInv { inv_slot: 10, .. })
        ));
        assert_eq!(inv.find_food(20.0), Some((SlotChoice::Hotbar(1), false)));

        // Open generic_9x3 chest (cid=3, menu=2 => 27 slots + 36 player slots)
        let mut open_pkt = Vec::new();
        open_pkt.extend(var(3));
        open_pkt.extend(var(2));
        inv.apply_open_screen(&open_pkt).unwrap();
        assert_eq!(inv.open_container_id(), Some(3));

        // Populate chest with 1 sapling in slot 0 and 1 tuff in slot 26; slot 1..=25 empty.
        let oc = inv.open_container.as_mut().unwrap();
        oc.slots[0] = Some(SlotItem {
            item_id: sapling,
            count: 64,
            efficiency: 0,
        });
        oc.slots[27 + (12 - 9)] = inv.slots[12];
        assert!(inv.has_dumpable_player_items());
        let dump_choice = inv.find_dumpable_player_slot_in_container().unwrap();
        assert_eq!(dump_choice, (3, 0, (27 + 3) as i16));
        assert_eq!(inv.find_container_item("oak_sapling"), Some((3, 0, 0, 64)));
    }
    #[test]
    fn what_the_server_wrote_to_a_window_just_closed_still_counts() {
        let torch = find_item_by_name("torch").unwrap().id;
        let slot = |cid: usize, slot: i16| {
            let mut p = var(cid);
            p.extend(var(1));
            p.extend(slot.to_be_bytes());
            p.extend(var(64));
            p.extend(var(torch as usize));
            p.extend([var(0), var(0)].concat());
            p
        };
        let mut inv = Inventory::default();
        // a chest: 27 slots of its own, then the player's
        inv.apply_open_screen(&[var(3), var(2)].concat()).unwrap();
        assert_eq!(inv.close_container(), Some(3));
        inv.apply_set_slot(&slot(3, 2)).unwrap();
        inv.apply_set_slot(&slot(4, 30)).unwrap();
        assert_eq!(
            inv.count_item_named("torch"),
            0,
            "in the chest, or another window"
        );
        inv.apply_set_slot(&slot(3, 27)).unwrap();
        inv.apply_set_slot(&slot(3, 62)).unwrap();
        assert!(inv.slots[9].is_some() && inv.slots[44].is_some());
        assert_eq!(inv.count_item_named("torch"), 128);
    }
}

#[cfg(test)]
mod filler_tests {
    use super::*;

    #[test]
    fn no_piston_goes_into_a_bridge() {
        for name in [
            "piston",
            "sticky_piston",
            "observer",
            "hopper",
            "tnt",
            "redstone_block",
            "slime_block",
        ] {
            assert!(does_something(name), "{name}");
        }
        for name in [
            "dirt",
            "cobblestone",
            "smooth_stone",
            "white_wool",
            "oak_planks",
            "glass",
        ] {
            assert!(!does_something(name), "{name}");
        }
    }
}
