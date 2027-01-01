//! Ways to a target: walking, climbing out, detours, and getting unstuck.

use super::*;

/// On a wall outside its section with the target down in it: the cell beside it in the section to drop to, at most 6 down
/// (1.5 hearts). (The way down it finds is at most 4 deep: from a wall 5 high it dug itself down through that.)
pub(super) fn step_off_wall(
    world: &World,
    boxes: &[Box3],
    here: (i32, i32, i32),
    target: [i32; 3],
) -> Option<(i32, i32, i32)> {
    if target[1] >= here.1 - 1 || in_any_box(boxes, here.0, here.1 - 1, here.2) {
        return None;
    }
    let mut sides = [(1, 0), (0, 1), (-1, 0), (0, -1)].map(|(dx, dz)| (here.0 + dx, here.2 + dz));
    sides.sort_by_key(|(x, z)| (target[0] - x).abs() + (target[2] - z).abs());
    sides.into_iter().find_map(|(x, z)| {
        let y = (here.1 - 6..here.1)
            .rev()
            .find(|y| world.is_solid(x, y - 1, z))?;
        let open = (y..=here.1 + 1).all(|y| !world.is_solid(x, y, z));
        (open && in_any_box(boxes, x, y, z) && !world.touches_fluid(x, y, z)).then_some((x, y, z))
    })
}

/// The height to stand on top of the wall between the bot and a higher target, when that wall is no part of its section
/// and there is room to go straight up before it. (It cut steps into rock beside the job, with 64 blocks in its pockets:
/// from 5.5 blocks off it took no pillar.)
pub(super) fn over_the_wall(
    world: &World,
    boxes: &[Box3],
    here: (i32, i32, i32),
    target: (i32, i32, i32),
    begun: bool,
) -> Option<i32> {
    let (dx, dz) = (target.0 - here.0, target.2 - here.2);
    let (x, z) = if dx.abs() >= dz.abs() {
        (here.0 + dx.signum(), here.2)
    } else {
        (here.0, here.2 + dz.signum())
    };
    // (one it is on its way up is climbed to the top: it cut the last block, level with the target by then)
    if target.1 < here.1 + 2 && !begun
        || !world.is_solid(x, here.1 + 1, z)
        || in_any_box(boxes, x, here.1 + 1, z)
    {
        return None;
    }
    let top = (here.1 + 2..=here.1 + 8)
        .find(|y| !world.is_solid(x, *y, z) && !world.is_solid(x, y + 1, z))?;
    // (its own cell may hold the pillar's block it has just set: for as long as it was in the air it cut steps after all)
    (here.1 + 1..=top + 1)
        .all(|y| !world.is_solid(here.0, y, here.2))
        .then_some(top)
}

/// Half a minute out of blocks and after drops, without a break: `chase` is since when, and when last. (With several out of
/// reach the nearest changed all the time, and the limit for each began anew: 4 minutes in a flooded hole without a block,
/// and no trip for more. Water check sea-06)
pub(super) fn chased_long(chase: &mut (u64, u64), now: u64) -> bool {
    if now > chase.1 + 40 {
        chase.0 = now;
    }
    chase.1 = now;
    now > chase.0 + 600
}

impl WorkerState {
    /// Afloat outside the section with nothing to plug: to the nearest dry cell by the job. True while on the way there;
    /// a new try every 5 s at most.
    pub(super) fn go_ashore(&mut self, feet: (i32, i32, i32)) -> bool {
        if self.tick_num < self.ashore_until && self.ashore_walk {
            self.ashore_walk = self.stepper.has_path();
            return self.ashore_walk;
        }
        let Some(lease) = self.active_lease.as_ref() else {
            return false;
        };
        if self.tick_num < self.ashore_until
            || lease.plug_chase.is_some()
            || in_any_box(&lease.boxes, feet.0, feet.1, feet.2)
            || !near_boxes(&lease.boxes, feet, UPSTREAM)
        {
            return false;
        }
        self.ashore_until = self.tick_num + 100;
        let way = shore_path(
            &self.world,
            &lease.boxes,
            nearest_standable(&self.world, feet),
        );
        self.ashore_walk = way.is_some();
        if let Some(way) = way {
            crate::ledger::emit(
                json!({"event":"ashore","worker":self.name,"pos":self.pose.xyz,"to":way.last().map(|c| [c.0,c.1,c.2])}),
            );
            self.stepper.set_path(way);
            self.path_target = None;
        }
        self.ashore_walk
    }

    /// The way to the nearest cell a pillar leads out of, and up there. False when there is none.
    pub(super) fn start_climb_out(&mut self) -> bool {
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let exit = |x: i32, y: i32, z: i32| shaft_exit(&self.world, (x, y, z)).is_some();
        let Some(way) = movement::find_path(&self.world, start, exit, |_, _, _| 0, 1500) else {
            return false;
        };
        let foot = way.last().copied().unwrap_or(start);
        let Some(off) = shaft_exit(&self.world, foot)
            .filter(|o| (o.1 - foot.1) as u32 <= self.inv.count_placeable())
        else {
            return false;
        };
        crate::ledger::emit(
            json!({"event":"climb_out","worker":self.name,"pos":self.pose.xyz,"foot":[foot.0,foot.1,foot.2],
            "to":[off.0,off.1,off.2]}),
        );
        self.climb_out = Some(((foot.0, foot.2), off, self.tick_num + 400));
        self.stepper.set_path(way);
        self.path_target = None;
        true
    }

    /// In a hole with no way out on foot.
    pub(super) fn in_pocket(&self) -> bool {
        let f = nearest_standable(&self.world, self.pose.block_pos());
        let out =
            |x: i32, y: i32, z: i32| (x - f.0).abs() + (z - f.2).abs() > 4 || (y - f.1).abs() > 2;
        movement::find_path(&self.world, f, out, |_, _, _| 0, 400).is_none()
    }

    /// Under a roof it may not break (the base's floor over a creeper's hole): to the nearest place that is open above, and up
    /// a pillar there. It stood under the roof and tried the same block for good. True when it used the tick.
    pub(super) async fn step_climb_out(
        &mut self,
        tx_wire: &mut WireWriter,
        here: (i32, i32, i32),
        target: [i32; 3],
    ) -> Result<bool> {
        if self.climb_out.is_none_or(|c| self.tick_num > c.2) {
            self.climb_out = None;
            let over = (here.0, here.1 + 2, here.2);
            let shut = self.world.is_solid(over.0, over.1, over.2)
                && (self.world.is_unbreakable(over.0, over.1, over.2)
                    || self.world.touches_fluid(over.0, over.1, over.2));
            // (or walls that take 3 s a block, without a pickaxe: a minute for steps out of a shaft, 5 s on a pillar)
            let slow = |c: (i32, i32, i32)| {
                self.world.is_solid(c.0, c.1, c.2)
                    && self
                        .world
                        .get_block(c.0, c.1, c.2)
                        .is_some_and(|st| self.inv.best_tool_for(st, true, false).1 > 60)
            };
            let ahead = (
                here.0 + (target[0] - here.0).signum(),
                here.2 + (target[2] - here.2).signum(),
            );
            let shut =
                shut || slow((ahead.0, here.1, ahead.1)) && slow((ahead.0, here.1 + 1, ahead.1));
            if target[1] <= here.1
                || !shut
                || self.tick_num % 20 != 0
                || !self.inv.has_placeable_block(None)
            {
                return Ok(false);
            }
            return Ok(self.start_climb_out());
        }
        let Some((column, off, _)) = self.climb_out else {
            return Ok(false);
        };
        if here == off || (here.0, here.2) != column && !self.stepper.has_path() {
            // out, or pushed off its way
            self.climb_out = None;
            return Ok(false);
        }
        if (here.0, here.2) == column {
            if here.1 >= off.1 {
                if !self.stepper.has_path() {
                    self.stepper.set_path(vec![off]);
                    self.path_target = None;
                }
            } else {
                self.stepper.clear_path();
                let cell = self.pillar_target_cell(here.0, here.2);
                if matches!(
                    self.try_place_block(tx_wire, cell, None).await?,
                    PlaceOutcome::Placed
                ) {
                    self.pillar_cells.insert(cell);
                }
            }
        }
        Ok(true)
    }

    /// The block under the feet can be dug, and the fall after it leaves 6 health or more.
    pub(super) fn survives_dig_down(&self, here: (i32, i32, i32)) -> bool {
        let (x, y, z) = (here.0, here.1 - 1, here.2);
        let w = &self.world;
        if !w.is_solid(x, y, z) || w.is_unbreakable(x, y, z) || w.touches_fluid(x, y, z) {
            return false;
        }
        for drop in 1..=24 {
            if w.info(x, y - drop, z).is_none() || w.is_lava(x, y - drop, z) {
                return false;
            }
            if w.is_solid(x, y - drop, z) {
                return f64::from(drop - 3) <= f64::from(self.health) - 6.0;
            }
        }
        false
    }

    /// Walks within 3.7 blocks of `target`. Returns `true` if A* found a full path to reach range.
    pub(super) fn walk_toward(&mut self, target: (i32, i32, i32)) -> bool {
        let _t = crate::prof::WALK.time();
        if self.stepper.has_path() && self.path_target == Some(target) {
            return true;
        }
        if self.under_hole(target) {
            return false;
        }
        if self.path_target == Some(target) && self.tick_num < self.repath_cooldown_until {
            return false;
        }
        self.path_target = Some(target);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        // a repeat search for a target the last one fell short of gets a big budget: in the trench the way
        // to a rim block leads out of the cut and round, past the small budget, and the bot stood at the
        // end of a partial path until the skip (64-bot runs stalled with thousands of blocks left)
        // only for a near target (a dig target): on a long trip a partial path is the normal step, and the
        // wide search with its 40-tick wait slowed travel (terrain_nav 119 -> 112 of 125)
        let near =
            (start.0 - target.0).abs() + (start.1 - target.1).abs() + (start.2 - target.2).abs()
                <= 32;
        // lease clear: the reach walk finds the cells in reach; a wide search toward one block in the pit
        // mostly fails, and walk_toward was 12 s of a 4-bot Engine's minute (two 60k-node searches a miss)
        let lease_clear = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "CLEAR_AREA");
        let wide = near && self.walk_short == Some(target) && !lease_clear;
        let budget = if wide {
            WIDE_NODES
        } else {
            path_budget(start, target, TRAVEL_NODES)
        };
        let tx = f64::from(target.0) + 0.5;
        let ty = f64::from(target.1) + 0.5;
        let tz = f64::from(target.2) + 0.5;
        let path = movement::find_path(
            &self.world,
            start,
            |x, y, z| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7 && (x, z) != (target.0, target.2)
            },
            |x, y, z| ((x - target.0).abs() + (y - target.1).abs() + (z - target.2).abs()) * 10,
            budget,
        );
        if let Some(p) = path {
            let full = p.last().is_some_and(|&(x, y, z)| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7
            });
            if !p.is_empty() {
                self.stepper.set_path(p);
                self.walk_short = (!full).then_some(target);
                return full;
            }
        }
        if let Some(p) = movement::find_path(
            &self.world,
            start,
            |x, y, z| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7
            },
            |x, y, z| ((x - target.0).abs() + (y - target.1).abs() + (z - target.2).abs()) * 10,
            budget,
        ) {
            let full = p.last().is_some_and(|&(x, y, z)| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7
            });
            if !p.is_empty() {
                self.stepper.set_path(p);
            }
            if !full {
                self.repath_cooldown_until =
                    self.tick_num + if wide || lease_clear { 40 } else { 6 };
            }
            self.walk_short = (!full).then_some(target);
            return full;
        }
        self.repath_cooldown_until = self.tick_num + if wide || lease_clear { 40 } else { 6 };
        self.walk_short = Some(target);
        false
    }

    pub(super) fn pillar_target_cell(&self, x: i32, z: i32) -> (i32, i32, i32) {
        pillar_target_cell(&self.world, self.pose.block_pos().1, x, z)
    }

    /// No path leads to `target`: get closer another way. Pours water to drop down a cliff (once per suite
    /// run), mines the block underfoot to go down, pillars up, bridges over a gap, or mines through the block
    /// ahead.
    /// The neighbour cell whose floor block holds the bot up when its own cell has air under it: the
    /// bounding box (0.3 each way) overlaps that block.
    pub(super) fn supporting_cell(&self, here: (i32, i32, i32)) -> Option<(i32, i32, i32)> {
        let [px, _, pz] = self.pose.xyz;
        let mut best: Option<(f64, (i32, i32, i32))> = None;
        for dx in -1..=1 {
            for dz in -1..=1 {
                let (x, z) = (here.0 + dx, here.2 + dz);
                if (dx, dz) == (0, 0) || !self.world.is_solid(x, here.1 - 1, z) {
                    continue;
                }
                let overlaps = px + 0.3 > f64::from(x)
                    && px - 0.3 < f64::from(x + 1)
                    && pz + 0.3 > f64::from(z)
                    && pz - 0.3 < f64::from(z + 1);
                if !overlaps
                    || self.world.is_solid(x, here.1, z)
                    || self.world.is_solid(x, here.1 + 1, z)
                {
                    continue;
                }
                let d = (f64::from(x) + 0.5 - px).hypot(f64::from(z) + 0.5 - pz);
                if best.is_none_or(|(bd, _)| d < bd) {
                    best = Some((d, (x, here.1, z)));
                }
            }
        }
        best.map(|(_, c)| c)
    }

    /// A standable dry cell within 2 sideways of the target, at most 4 below the feet and no higher than
    /// one above them, closest to the target sideways and then to the bot.
    pub(super) fn foot_of(&self, target: (i32, i32, i32)) -> Option<(i32, i32, i32)> {
        let here = self.pose.block_pos();
        let mut best: Option<((i32, i32), (i32, i32, i32))> = None;
        for dx in -2..=2i32 {
            for dz in -2..=2i32 {
                let (x, z) = (target.0 + dx, target.2 + dz);
                for y in (here.1 - 4..=here.1 + 1).rev() {
                    if y >= target.1 {
                        continue;
                    }
                    if movement::is_standable_dry(&self.world, x, y, z) {
                        let side = dx.abs().max(dz.abs());
                        let far = (x - here.0).abs() + (z - here.2).abs() + (y - here.1).abs();
                        if best.is_none_or(|(k, _)| (side, far) < k) {
                            best = Some(((side, far), (x, y, z)));
                        }
                        break;
                    }
                }
            }
        }
        best.map(|(_, c)| c)
    }

    /// Where the bot lands stepping off toward the target: the first cell ahead (straight or diagonal)
    /// with a floor at most 4 below the feet and room for the body, no fluid.
    pub(super) fn drop_landing(
        &self,
        here: (i32, i32, i32),
        target: [i32; 3],
    ) -> Option<(i32, i32, i32)> {
        let (sx, sz) = ((target[0] - here.0).signum(), (target[2] - here.2).signum());
        for (ax, az) in [
            (here.0 + sx, here.2 + sz),
            (here.0 + sx, here.2),
            (here.0, here.2 + sz),
        ] {
            if (ax, az) == (here.0, here.2) {
                continue;
            }
            if self.world.is_solid(ax, here.1, az) || self.world.is_solid(ax, here.1 + 1, az) {
                continue;
            }
            for y in (here.1 - 4..here.1).rev() {
                if self.world.is_solid(ax, y - 1, az) {
                    if !self.world.touches_fluid(ax, y, az) && !self.world.is_solid(ax, y + 1, az) {
                        return Some((ax, y, az));
                    }
                    break;
                }
            }
        }
        None
    }

    /// Out of blocks to seal with: walk to the nearest dropped item within 20 (the area's mined blocks lie
    /// where they fell). False when there is none, or after 15 s without getting closer to it.
    pub(super) fn fetch_drop_for_blocks(&mut self) -> bool {
        if chased_long(&mut self.drop_chase, self.tick_num) {
            return false;
        }
        let p = self.pose.xyz;
        let ignored = self
            .active_suite
            .as_ref()
            .map(|s| s.ignored_items.clone())
            .unwrap_or_default();
        let Some((d, id, xyz)) = self
            .entities
            .by_id
            .values()
            .filter(|e| e.is_item && !ignored.contains(&e.id))
            .map(|e| {
                (
                    ((e.xyz[0] - p[0]).powi(2)
                        + (e.xyz[1] - p[1]).powi(2)
                        + (e.xyz[2] - p[2]).powi(2))
                    .sqrt(),
                    e.id,
                    e.xyz,
                )
            })
            .filter(|(d, _, _)| *d <= 20.0)
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        else {
            return false;
        };
        if self.stall_ticks((id, 0, i32::MIN), d) > 300 {
            if let Some(s) = &mut self.active_suite {
                s.ignored_items.insert(id);
            }
            self.chase = None;
            return false;
        }
        let goal = nearest_standable(
            &self.world,
            (
                xyz[0].floor() as i32,
                xyz[1].floor() as i32,
                xyz[2].floor() as i32,
            ),
        );
        let _ = self.walk_toward_exact(goal);
        true
    }

    /// Fluid in the area, or blocks of it still beside some, when every plug has been set: what runs off takes its time,
    /// and a plug may have missed. Every plug may be tried again then, 8 times. (A bot that digs a box in seconds was
    /// done before the water had drained and left the blocks it had touched: clear_seal.)
    pub(super) fn seal_again(&mut self, boxes: &[Box3], excluded: &[Box3]) -> bool {
        let world = &self.world;
        let left = boxes.iter().any(|b| {
            (b.y..=b.top).any(|y| {
                (b.z..=b.south).any(|z| {
                    (b.x..=b.east).any(|x| {
                        !in_any_box(excluded, x, y, z)
                            && (world.is_fluid(x, y, z)
                                || world.is_solid(x, y, z)
                                    && world.touches_fluid_side_or_top(x, y, z))
                    })
                })
            })
        });
        let Some(s) = self.active_suite.as_mut() else {
            return false;
        };
        if !left || s.seal_rounds >= 8 {
            return false;
        }
        s.seal_rounds += 1;
        s.plugged_fluids.clear();
        s.clear_empty_since = None;
        true
    }

    /// Nothing but skipped blocks left: forget the skips once and try them again from where the bot is
    /// now (a block skipped from the rim above it is often in reach from the pit). True if it did.
    pub(super) fn retry_skipped_once(&mut self) -> bool {
        let Some(s) = self.active_suite.as_mut() else {
            return false;
        };
        if s.skip_retried || s.skipped.is_empty() {
            return false;
        }
        s.skip_retried = true;
        s.skipped.clear();
        self.chase = None;
        true
    }

    /// A path the fallbacks set (path_target None: a step up, into a carved cell) gets 80 ticks; one the
    /// bot cannot take (a step two blocks up) is dropped so the fallbacks run again.
    pub(super) fn expire_fallback_path(&mut self) {
        if self.stepper.has_path() && self.path_target.is_none() {
            let since = *self.fallback_path_since.get_or_insert(self.tick_num);
            if self.tick_num.saturating_sub(since) > 80 {
                self.stepper.clear_path();
                self.fallback_path_since = None;
            }
        } else {
            self.fallback_path_since = None;
        }
    }

    /// The feet's block, but while in a jump the block it jumped from: a pillar's next block and a step
    /// "one up" are measured from there.
    pub(super) fn grounded_block_pos(&self) -> (i32, i32, i32) {
        let p = self.pose.block_pos();
        if !self.stepper.on_ground
            && !self.stepper.in_water
            && self.ground_y != i32::MIN
            && p.1 > self.ground_y
            && self.pose.xyz[1] - f64::from(self.ground_y) < 1.4
        {
            (p.0, self.ground_y, p.2)
        } else {
            p
        }
    }

    pub(super) async fn unstick_toward(
        &mut self,
        tx_wire: &mut WireWriter,
        target: [i32; 3],
        allow_pillar: bool,
        allow_bridge: bool,
    ) -> Result<()> {
        // it stands only because the server has not answered yet: nothing is in the way
        if self.held_ticks > 0 {
            return Ok(());
        }
        let mut here = self.grounded_block_pos();
        let afloat = !self.stepper.on_ground
            && (self.stepper.in_water
                || self
                    .world
                    .is_water(here.0, (self.pose.xyz[1] - 0.3).floor() as i32, here.2));
        if afloat {
            // (bobbing at the surface it is in one cell and the one over it by turns: it began on another block each time)
            here.1 = (self.pose.xyz[1] + 0.25).floor() as i32;
        }
        if self.step_climb_out(tx_wire, here, target).await? {
            return Ok(());
        }
        let mut branch: String = String::new();
        // afloat with the way out to be dug: under water and off the ground that takes up to 25 times as long. The water that
        // runs in blocked off first, or a block to stand on
        if afloat && self.active_lease.is_some() && self.inv.has_placeable_block(None) {
            let lid = (here.0, here.1 + 2, here.2);
            let sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
            let water = |c: &(i32, i32, i32)| {
                self.world.is_water(c.0, c.1, c.2)
                    && self.world.find_place_support(c.0, c.1, c.2).is_some()
            };
            let cell = if self.world.is_solid(lid.0, lid.1, lid.2) {
                [1, 0]
                    .into_iter()
                    .flat_map(|dy| sides.map(|(dx, dz)| (here.0 + dx, here.1 + dy, here.2 + dz)))
                    .find(water)
                    .filter(|_| self.boxed_in(lid))
            } else {
                let walled = sides
                    .iter()
                    .any(|(dx, dz)| self.world.is_solid(here.0 + dx, here.1 + 1, here.2 + dz));
                let head_out = !self.world.is_water(here.0, here.1 + 1, here.2);
                Some((here.0, here.1 - 1, here.2)).filter(|c| walled && head_out && water(c))
            };
            if let Some(c) = cell {
                let r = self.try_place_block(tx_wire, c, None).await?;
                if matches!(r, PlaceOutcome::Placed) {
                    crate::ledger::emit(
                        json!({"event":"water_block","worker":self.name,"cell":[c.0,c.1,c.2],"pos":self.pose.xyz}),
                    );
                    return Ok(());
                }
            }
        }
        // in rock with nothing to dig it but its hands: straight up on a pillar, one block to dig for each it rises
        // (a step takes three, 25 s of them: 80 s for the first five)
        let allow_pillar = allow_pillar || {
            let slow = |x: i32, y: i32, z: i32| {
                self.world.is_solid(x, y, z)
                    && self
                        .world
                        .get_block(x, y, z)
                        .is_some_and(|st| self.inv.best_tool_for(st, true, false).1 > 60)
            };
            let (dx, dz) = (target[0] - here.0, target[2] - here.2);
            let (sx, sz) = if dx.abs() >= dz.abs() {
                (dx.signum(), 0)
            } else {
                (0, dz.signum())
            };
            let lid = (here.0, here.1 + 2, here.2);
            !self.stepper.in_water
                && slow(here.0 + sx, here.1, here.2 + sz)
                && slow(here.0 + sx, here.1 + 1, here.2 + sz)
                && !(self.world.is_solid(lid.0, lid.1, lid.2)
                    && (self.world.is_unbreakable(lid.0, lid.1, lid.2)
                        || self.world.touches_fluid(lid.0, lid.1, lid.2)))
        };
        // a wall outside its section before it, and no pillar to come: over the wall on one, no steps cut into it
        let near = (target[0] - here.0).abs().max((target[2] - here.2).abs()) <= 8;
        let over = self
            .active_lease
            .as_ref()
            .filter(|l| {
                near && l.kind == "CLEAR_AREA"
                    && l.tunnel.is_none()
                    && !(allow_pillar && target[1] > here.1 + 1)
            })
            .and_then(|l| {
                let begun = self.pillar_cells.contains(&(here.0, here.1 - 1, here.2));
                over_the_wall(
                    &self.world,
                    &l.boxes,
                    here,
                    (target[0], target[1] + 1, target[2]),
                    begun,
                )
            })
            .filter(|top| self.inv.count_placeable() as i32 >= top - here.1);
        let (target, allow_pillar) = over.map_or((target, allow_pillar), |top| {
            ([target[0], top + 1, target[2]], true)
        });
        // a gap to bridge: the floor ahead toward the target is missing
        let gap_ahead = {
            let (sx, sz) = ((target[0] - here.0).signum(), (target[2] - here.2).signum());
            (sx != 0 || sz != 0)
                && [
                    (here.0 + sx, here.2 + sz),
                    (here.0 + sx, here.2),
                    (here.0, here.2 + sz),
                ]
                .iter()
                .filter(|&&(x, z)| (x, z) != (here.0, here.2))
                .all(|&(x, z)| !self.world.is_solid(x, here.1 - 1, z))
        };
        // a wall it may not dig (locked land, a build): over it, on a pillar beside it
        if self.active_lease.is_some() || !self.world.kept_boxes.is_empty() {
            let (dx, dz) = (target[0] - here.0, target[2] - here.2);
            let (sx, sz) = if dx.abs() >= dz.abs() {
                (dx.signum(), 0)
            } else {
                (0, dz.signum())
            };
            let ahead = (here.0 + sx, here.1, here.2 + sz);
            let kept = |dy: i32| {
                self.world.is_solid(ahead.0, ahead.1 + dy, ahead.2)
                    && self.world.is_kept(ahead.0, ahead.1 + dy, ahead.2)
            };
            let open = |dy: i32| !self.world.is_solid(ahead.0, ahead.1 + dy, ahead.2);
            if (sx, sz) != (0, 0)
                && kept(-1)
                && open(0)
                && open(1)
                && self.pillar_cells.contains(&(here.0, here.1 - 1, here.2))
            {
                self.stepper.set_path(vec![ahead]);
                self.path_target = None;
                return Ok(());
            }
            // one high: a jump does it (at the edge of a finished floor each put a block under itself, and five stayed there)
            let low = (sx, sz) != (0, 0)
                && kept(0)
                && open(1)
                && open(2)
                && !self.world.is_solid(here.0, here.1 + 2, here.2);
            if low {
                let now = self.tick_num;
                if now > self.edge_jump.1 + 100 {
                    self.edge_jump.0 = now;
                }
                self.edge_jump.1 = now;
                // (five seconds; in the air too, or the block went down in mid-jump)
                if now < self.edge_jump.0 + 100 {
                    if self.stepper.on_ground {
                        self.stepper.set_path(vec![(ahead.0, here.1 + 1, ahead.2)]);
                        self.path_target = None;
                    }
                    return Ok(());
                }
            }
            if (sx, sz) != (0, 0)
                && (kept(0) || kept(1))
                && !self.world.is_solid(here.0, here.1 + 2, here.2)
                && self.inv.has_placeable_block(None)
            {
                let cell = self.pillar_target_cell(here.0, here.2);
                if matches!(
                    self.try_place_block(tx_wire, cell, None).await?,
                    PlaceOutcome::Placed
                ) {
                    self.pillar_cells.insert(cell);
                }
                return Ok(());
            }
        }
        // water beside the block over its head: that blocked off first, and with no way to it steps up the side, not a pillar
        // (it stood under one for 80 s and did nothing)
        let lid = (here.0, here.1 + 2, here.2);
        // (not under one it may not dig, the base's floor: with steps up the side the bots dug themselves into the wall of the
        // hole and stood there for minutes, step_climb_out leads out through the opening)
        let lid_wet = self.active_lease.is_some()
            && self.world.is_solid(lid.0, lid.1, lid.2)
            && !self.world.is_unbreakable(lid.0, lid.1, lid.2)
            && self.world.touches_fluid(lid.0, lid.1, lid.2);
        if lid_wet && allow_pillar && target[1] > here.1 + 1 {
            if let Some(c) = self.dry_off(tx_wire, lid).await? {
                crate::ledger::emit(
                    json!({"event":"lid_dry","worker":self.name,"cell":[c.0,c.1,c.2],"pos":self.pose.xyz}),
                );
                return Ok(());
            }
        }
        let tried_water = self.active_suite.as_ref().is_some_and(|s| s.tried_water);
        let bucket = self.inv.find_item_named("water_bucket");
        if self.active_suite.is_some()
            && target[1] < here.1 - 3
            && !tried_water
            && bucket.is_some()
            && !dig_down_safe(&self.world, here)
        {
            if let Some(choice) = bucket {
                self.select_slot_choice(tx_wire, choice).await?;
                // Aim down slightly outward toward the edge if possible so the water falls down the side.
                let step_x = (target[0] - here.0).signum();
                let step_z = (target[2] - here.2).signum();
                let (yaw, pitch) = if step_x != 0 || step_z != 0 {
                    look_at(
                        self.pose.xyz[0],
                        self.pose.xyz[1] + 1.62,
                        self.pose.xyz[2],
                        self.pose.xyz[0] + f64::from(step_x) * 0.45,
                        self.pose.xyz[1],
                        self.pose.xyz[2] + f64::from(step_z) * 0.45,
                    )
                } else {
                    (self.pose.angles[0], 89.0)
                };
                // no movement packet here: the server kicks a client that sends two positions in one
                // tick, and the use-item packet carries the aim; the tick's own packet sends the pose
                self.pose.angles = [yaw, pitch];
                self.block_seq += 1;
                tx_wire
                    .send(SB_USE_ITEM, &encode_use_item(0, self.block_seq, yaw, pitch))
                    .await?;
                let flow_ticks = u64::from((here.1 - target[1]).max(1) as u32) * 5 + 8;
                if let Some(s) = &mut self.active_suite {
                    s.tried_water = true;
                    s.water_wait_until = self.tick_num + flow_ticks.min(60);
                }
                self.path_target = None;
            }
            branch = "water".into();
        } else if let Some(sup) = (self.stepper.on_ground
            && !self.world.is_solid(here.0, here.1 - 1, here.2)
            && !self.stepper.has_path())
        .then(|| self.supporting_cell(here))
        .flatten()
        {
            // standing on the rim of the block that holds us (air under our own cell, a 1-wide column
            // left of a tower): every step is off a ledge and digging down mines nothing; get onto it
            self.stepper.set_path(vec![sup]);
            self.path_target = None;
            branch = format!("center {sup:?}");
        } else if let Some(land) = self
            .active_lease
            .as_ref()
            .filter(|l| {
                l.kind == "CLEAR_AREA"
                    && l.tunnel.is_none()
                    && self.stepper.on_ground
                    && self.health > 10.0
                    && !self.stepper.has_path()
                    && !self
                        .world
                        .own_placed
                        .contains(&(here.0, here.1 - 1, here.2))
            })
            .and_then(|l| step_off_wall(&self.world, &l.boxes, here, target))
        {
            self.stepper.set_path(vec![land]);
            self.path_target = None;
            branch = format!("step_off {land:?}");
        } else if target[1] < here.1
            && dig_down_safe(&self.world, here)
            // (a block that holds water back stays: on from its top)
            && !(self.active_lease.is_some() && self.world.touches_fluid_side_or_top(here.0, here.1 - 1, here.2))
        {
            // No walkable way down (a pillar, a pit's rim): mine the block under the feet and
            // ride it down, like the client's descend move.
            self.stepper.clear_path();
            let r = self
                .drive_break(tx_wire, (here.0, here.1 - 1, here.2))
                .await?;
            branch = format!("dig_down {r:?}");
        } else if allow_pillar
            && !lid_wet
            && target[1] > here.1 + 1
            && self.inv.has_placeable_block(None)
            // a pillar starts from the cell at the feet: one far below (swimming over deep water, standing on
            // stairs or trapdoors) is out of reach and the place failed forever ('pillar TooFar')
            && self.pillar_target_cell(here.0, here.2).1 >= here.1 - 1
        {
            let over_head = (here.0, here.1 + 2, here.2);
            if self.world.is_solid(over_head.0, over_head.1, over_head.2) {
                // an overhang over the pillar: mine through it (or carve steps when it cannot be mined)
                if !self
                    .world
                    .is_unbreakable(over_head.0, over_head.1, over_head.2)
                    && !self
                        .world
                        .touches_fluid(over_head.0, over_head.1, over_head.2)
                {
                    let r = self.drive_break(tx_wire, over_head).await?;
                    branch = format!("pillar_overhead {r:?}");
                }
            } else {
                let cell = self.pillar_target_cell(here.0, here.2);
                let plant = self
                    .world
                    .get_block(cell.0, cell.1, cell.2)
                    .is_some_and(|st| {
                        let b = registry::block_info(st);
                        !b.is_air() && !b.is_fluid() && !b.is_solid() && !b.is_unbreakable()
                    });
                let aside = (plant && self.world.is_kept(cell.0, cell.1, cell.2))
                    .then(|| {
                        [(1, 0), (-1, 0), (0, 1), (0, -1)]
                            .map(|(dx, dz)| (here.0 + dx, here.1, here.2 + dz))
                            .into_iter()
                            .find(|&(x, y, z)| {
                                let w = &self.world;
                                w.is_solid(x, y - 1, z)
                                    && w.get_block(x, y, z)
                                        .is_some_and(|st| registry::block_info(st).is_air())
                                    && !w.is_solid(x, y + 1, z)
                            })
                    })
                    .flatten();
                if let Some(c) = aside {
                    // a torch the tunnel keeps: the pillar goes up beside it
                    self.stepper.set_path(vec![c]);
                    self.path_target = None;
                    branch = format!("pillar_beside {c:?}");
                } else if plant {
                    // a flower in the pillar's cell: no block goes over it, and the pillar failed in a
                    // loop under the job's last block (64-bot trench, an oxeye daisy)
                    let r = self.drive_break(tx_wire, cell).await?;
                    branch = format!("pillar_plant {r:?}");
                } else {
                    let r = self.try_place_block(tx_wire, cell, None).await?;
                    if matches!(r, PlaceOutcome::Placed) && self.active_lease.is_some() {
                        if self.pillar_cells.len() > 256 {
                            let world = &self.world;
                            self.pillar_cells.retain(|c| world.is_solid(c.0, c.1, c.2));
                        }
                        self.pillar_cells.insert(cell);
                    }
                    branch = format!("pillar {r:?}");
                }
            }
        } else if let Some(land) = (target[1] < here.1 - 1 && gap_ahead && !self.stepper.has_path())
            .then(|| self.drop_landing(here, target))
            .flatten()
        {
            // a target down in a pit, standing on its rim: step off (at most 4 down) instead of
            // bridging over the pit toward it
            self.stepper.set_path(vec![land]);
            self.path_target = None;
            branch = format!("drop {land:?}");
        } else if allow_bridge
            && gap_ahead
            && target[1] >= here.1 - 1
            && self.inv.has_placeable_block(None)
            // swimming in open water: swim on (out there no block has anything to hold on to)
            && !(self.stepper.in_water
                && self.world.is_fluid(here.0 + (target[0] - here.0).signum(), here.1 - 1, here.2 + (target[2] - here.2).signum()))
        {
            let step_x = (target[0] - here.0).signum();
            let step_z = (target[2] - here.2).signum();
            let candidates = if step_x != 0 && step_z != 0 {
                vec![
                    (here.0 + step_x, here.1 - 1, here.2),
                    (here.0, here.1 - 1, here.2 + step_z),
                ]
            } else {
                vec![(here.0 + step_x, here.1 - 1, here.2 + step_z)]
            };
            let mut placed = false;
            for c in candidates {
                if !self.world.is_solid(c.0, c.1, c.2) {
                    self.set_sneak(tx_wire, true).await?;
                    self.sneak_tick = self.tick_num;
                    let r = self.try_place_block(tx_wire, c, None).await?;
                    branch = format!("bridge {c:?} {r:?}");
                    if matches!(r, PlaceOutcome::Placed) {
                        placed = true;
                        self.bridge_step = Some((c, self.tick_num + 60));
                        break;
                    }
                }
            }
            if !placed {
                let head = (here.0 + step_x, here.1 + 1, here.2 + step_z);
                let feet = (here.0 + step_x, here.1, here.2 + step_z);
                let to_break = if self.world.is_solid(head.0, head.1, head.2)
                    && !self.world.touches_fluid(head.0, head.1, head.2)
                {
                    Some(head)
                } else if self.world.is_solid(feet.0, feet.1, feet.2)
                    && !self.world.touches_fluid(feet.0, feet.1, feet.2)
                {
                    Some(feet)
                } else {
                    None
                };
                if let Some(bpos) = to_break {
                    let r = self.drive_break(tx_wire, bpos).await?;
                    branch = format!("bridge_carve {bpos:?} {r:?}");
                } else if branch.is_empty() {
                    branch = "bridge_nothing".into();
                }
            }
        } else {
            let (mut ahead_x, mut ahead_z) =
                ((target[0] - here.0).signum(), (target[2] - here.2).signum());
            if ahead_x == 0 && ahead_z == 0 && target[1] > here.1 {
                // right under the target: carve the steps up into whichever side is solid
                if let Some((dx, dz)) = [(1, 0), (0, 1), (-1, 0), (0, -1)]
                    .into_iter()
                    .find(|&(dx, dz)| self.world.is_solid(here.0 + dx, here.1, here.2 + dz))
                {
                    (ahead_x, ahead_z) = (dx, dz);
                }
            }
            if ahead_x != 0 && ahead_z != 0 {
                // a diagonal step needs both corners open for the body; with one blocked the bot stood
                // stepping into the free diagonal cell for good (mine_ores pickups): go along one axis,
                // the longer one, and carve that way
                let blocked = |x: i32, z: i32| {
                    self.world.is_solid(x, here.1, z) || self.world.is_solid(x, here.1 + 1, z)
                };
                if blocked(here.0 + ahead_x, here.2) || blocked(here.0, here.2 + ahead_z) {
                    if (target[0] - here.0).abs() >= (target[2] - here.2).abs() {
                        ahead_z = 0;
                    } else {
                        ahead_x = 0;
                    }
                }
            }
            // a step up that needs a block it may not dig (lava or water beside it, bedrock) never comes: it tried the same
            // one every 5 s for good. Another side, the ones toward the target first
            if target[1] > here.1 && (ahead_x, ahead_z) != (0, 0) {
                let closed = |dx: i32, dz: i32| {
                    let (x, y, z) = (here.0 + dx, here.1, here.2 + dz);
                    let stuck = |c: (i32, i32, i32)| {
                        self.world.is_solid(c.0, c.1, c.2)
                            && (self.world.is_unbreakable(c.0, c.1, c.2)
                                || self.world.is_kept(c.0, c.1, c.2)
                                || self.world.touches_fluid(c.0, c.1, c.2))
                    };
                    self.world.is_solid(x, y, z)
                        && [(here.0, y + 2, here.2), (x, y + 1, z), (x, y + 2, z)]
                            .into_iter()
                            .any(stuck)
                };
                if closed(ahead_x, ahead_z) {
                    let mut sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
                    sides.sort_by_key(|&(dx, dz)| {
                        (target[0] - here.0 - dx).abs() + (target[2] - here.2 - dz).abs()
                    });
                    if let Some(&(dx, dz)) = sides.iter().find(|&&(dx, dz)| {
                        self.world.is_solid(here.0 + dx, here.1, here.2 + dz) && !closed(dx, dz)
                    }) {
                        (ahead_x, ahead_z) = (dx, dz);
                    }
                }
            }
            let head = (here.0 + ahead_x, here.1 + 1, here.2 + ahead_z);
            let feet = (here.0 + ahead_x, here.1, here.2 + ahead_z);
            let breakable = |w: &World, c: (i32, i32, i32)| {
                w.is_solid(c.0, c.1, c.2)
                    && !w.is_unbreakable(c.0, c.1, c.2)
                    && !w.touches_fluid(c.0, c.1, c.2)
            };
            let to_break = if target[1] > here.1 && self.world.is_solid(feet.0, feet.1, feet.2) {
                // Up a wall with nothing to pillar with: carve a step. Standing on the block ahead needs it
                // and the one over it clear, and room over our own head for the jump.
                [
                    (here.0, here.1 + 2, here.2),
                    (head.0, head.1 + 1, head.2),
                    head,
                ]
                .into_iter()
                .find(|&c| {
                    // (shut in, a wet block as well: afloat under one, a bot stepped at the ledge beside it for good)
                    breakable(&self.world, c)
                        || self.world.is_solid(c.0, c.1, c.2)
                            && !self.world.is_unbreakable(c.0, c.1, c.2)
                            && self.boxed_in(c)
                })
            } else if self.world.is_solid(feet.0, feet.1, feet.2)
                && self.active_lease.is_some()
                && !breakable(&self.world, feet)
                && [
                    head,
                    (head.0, head.1 + 1, head.2),
                    (here.0, here.1 + 2, here.2),
                ]
                .iter()
                .all(|c| !self.world.is_solid(c.0, c.1, c.2))
            {
                // one block it may not dig (water behind it) and room over it: up onto it
                None
            } else if self.world.is_solid(head.0, head.1, head.2) {
                Some(head)
            } else if self.world.is_solid(feet.0, feet.1, feet.2) {
                Some(feet)
            } else {
                None
            };
            let step_shut = (to_break.is_none() && target[1] > here.1)
                .then(|| step_up_shut(&self.world, here, feet))
                .flatten();
            let under = (here.0, here.1 - 1, here.2);
            let wet_under = (ahead_x, ahead_z) == (0, 0)
                && target[1] < here.1
                && self.active_lease.is_some()
                && self.world.is_solid(under.0, under.1, under.2)
                && self
                    .world
                    .touches_fluid_side_or_top(under.0, under.1, under.2);
            if let Some(block_pos) = to_break {
                // wet only from the water it stands in, which it cannot block off: it stood there for 45 s
                self.wade = Some(block_pos)
                    .filter(|&b| only_own_water(&self.world, self.pose.block_pos(), b));
                let r = self.drive_break(tx_wire, block_pos).await;
                self.wade = None;
                let r = r?;
                branch = format!("carve {block_pos:?} {r:?}");
                if matches!(r, DigResult::Wet) {
                    // not with the water behind it: that blocked off first (it stood before the block until it gave up)
                    let dry = self.dry_off(tx_wire, block_pos).await?;
                    branch = format!("dry_off {block_pos:?} {dry:?}");
                }
            } else if let Some(shut) = step_shut {
                // the step up needs a block away that it may not dig (lava behind it): it stepped at it for 95 s. Up on a
                // block of its own, or what runs in behind it blocked off
                let cell = self.pillar_target_cell(here.0, here.2);
                let open = !self.world.is_solid(here.0, here.1 + 2, here.2) && cell.1 >= here.1 - 1;
                let r = if open && self.inv.has_placeable_block(None) {
                    self.try_place_block(tx_wire, cell, None).await?
                } else {
                    PlaceOutcome::NoBlocks
                };
                branch = format!("over {shut:?} {r:?}");
                if matches!(r, PlaceOutcome::Placed) {
                    self.pillar_cells.insert(cell);
                } else if !matches!(r, PlaceOutcome::NeedJumpWait | PlaceOutcome::Cooldown) {
                    branch = format!("dry_off {shut:?} {:?}", self.dry_off(tx_wire, shut).await?);
                }
            } else if wet_under {
                branch = format!(
                    "dry_off {under:?} {:?}",
                    self.dry_off(tx_wire, under).await?
                );
            } else if !self.stepper.on_ground && !self.stepper.in_water {
                // mid-jump the feet read a block high, and a step "one up" from there is two: wait to land
                branch = "step_in airborne".to_string();
            } else if (ahead_x, ahead_z) == (0, 0)
                && target[1] < here.1
                && self.survives_dig_down(here)
            {
                // on its own pillar over the dug-out area, the target right below: ride it down even when that
                // leaves a drop of 4 or more (terrain_clear stood there until the time ran out)
                self.stepper.clear_path();
                let r = self
                    .drive_break(tx_wire, (here.0, here.1 - 1, here.2))
                    .await?;
                branch = format!("drop_down {r:?}");
            } else if !self.stepper.has_path() && (ahead_x != 0 || ahead_z != 0) {
                // carved through: step into it (a tunnel toward a buried target goes on from there), or up
                // onto the block ahead when only that is left
                let step = if self.world.is_solid(feet.0, feet.1, feet.2) {
                    (feet.0, feet.1 + 1, feet.2)
                } else {
                    feet
                };
                // never off a ledge: ground at most 3 below the step (at a tower's edge the step past it
                // was 30 blocks of air)
                let floor_near = (1..=4).any(|d| self.world.is_solid(step.0, step.1 - d, step.2));
                // a longer drop when the fall leaves 6 health or more (fall damage is the height less 3): on a
                // leftover block of a tall tower every way was a ledge and the bot stood until the timeout
                let floor = (1..=24).find(|&d| {
                    self.world.is_solid(step.0, step.1 - d, step.2)
                        || self.world.is_fluid(step.0, step.1 - d, step.2)
                });
                let survivable = floor.is_some_and(|d| {
                    let landing = (step.0, step.1 - d, step.2);
                    !self.world.is_lava(landing.0, landing.1, landing.2)
                        && !self.world.is_lava(landing.0, landing.1 + 1, landing.2)
                        && (self.world.is_water(landing.0, landing.1, landing.2)
                            || f64::from(d - 1 - 3) <= f64::from(self.health) - 6.0)
                });
                // never into lava, nor onto it: a bot climbed out of a shaft through the lava it had just left, for good
                // (its own cell, the head's, or the first cell under it that is not air)
                let under = (1..=4).map(|d| (step.0, step.1 - d, step.2)).find(|c| {
                    self.world.is_solid(c.0, c.1, c.2) || self.world.is_fluid(c.0, c.1, c.2)
                });
                let lava = [Some(step), Some((step.0, step.1 + 1, step.2)), under]
                    .into_iter()
                    .flatten()
                    .find(|c| self.world.is_lava(c.0, c.1, c.2));
                if let Some(c) = lava {
                    let r = self.try_place_block(tx_wire, c, None).await?;
                    self.world.own_placed.remove(&c);
                    branch = format!("plug_lava {c:?} {r:?}");
                    // deep in a shaft with nothing beside it to hold a block: a floor over it, on from the one it stands on
                    // (four bots stood in their tunnel before one until the time ran out)
                    let floor = (step.0, step.1 - 1, step.2);
                    if !matches!(r, PlaceOutcome::Placed | PlaceOutcome::Cooldown) && floor != c {
                        let r = self.try_place_block(tx_wire, floor, None).await?;
                        branch = format!("cover_lava {floor:?} {r:?}");
                    }
                } else if floor_near || survivable {
                    branch = format!("step_in {step:?}");
                    self.stepper.set_path(vec![step]);
                    self.path_target = None;
                } else if dig_down_safe(&self.world, here) {
                    // on top of its own pillar with nothing left to bridge with: ride it down (that gives the
                    // blocks back), the way goes on from the ground
                    let r = self
                        .drive_break(tx_wire, (here.0, here.1 - 1, here.2))
                        .await?;
                    branch = format!("ledge_down {r:?}");
                } else {
                    // no floor, no safe way down and no other way tried: a floor block there, stepped on next (dug out of
                    // the ground over a deep pit, a bot stood on its ledge for the whole 5 minutes)
                    let floor = (step.0, step.1 - 1, step.2);
                    let r = self.try_place_block(tx_wire, floor, None).await?;
                    if matches!(r, PlaceOutcome::Placed) {
                        self.bridge_step = Some((floor, self.tick_num + 60));
                    }
                    branch = format!("step_in ledge {step:?} {r:?}");
                }
            } else {
                branch = format!("carve_nothing head={head:?} feet={feet:?}");
            }
        }
        if self.tick_num % 100 == 0 || self.trace {
            crate::ledger::emit(
                json!({"event":"unstick","worker":self.name,"target":target,"here":[here.0,here.1,here.2],
                    "pillar":allow_pillar,"bridge":allow_bridge,"blocks":self.inv.has_placeable_block(None),
                    "branch":branch}),
            );
        }
        Ok(())
    }

    /// Debug: the blocks a finished clear leaves in its area, and why.
    pub(super) fn log_left_in_area(&self, boxes: &[Box3], excluded: &[Box3]) {
        let skipped = self.active_suite.as_ref().map(|s| &s.skipped);
        let mut left = Vec::new();
        for b in boxes {
            for y in b.y..=b.top {
                for z in b.z..=b.south {
                    for x in b.x..=b.east {
                        if in_any_box(excluded, x, y, z) {
                            continue;
                        }
                        let why = match self.world.get_block(x, y, z) {
                            None => "unloaded",
                            Some(st) => {
                                let info = registry::block_info(st);
                                if info.is_air() || info.is_fluid() {
                                    continue;
                                }
                                if skipped.is_some_and(|s| s.contains(&(x, y, z))) {
                                    "skipped"
                                } else if self.world.touches_fluid_side_or_top(x, y, z) {
                                    "wet"
                                } else if !(y == b.top || is_exposed(&self.world, x, y, z)) {
                                    "buried"
                                } else {
                                    "?"
                                }
                            }
                        };
                        if left.len() < 12 {
                            left.push(json!({"at":[x,y,z],"block":self.world.block_name(x,y,z),"why":why}));
                        }
                    }
                }
            }
        }
        if !left.is_empty() {
            crate::ledger::emit(json!({"event":"area_left","worker":self.name,
                    "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),"left":left}));
        }
    }

    pub(super) fn log_skip(&self, target: (i32, i32, i32), why: &str) {
        crate::ledger::emit(
            json!({"event":"skip","worker":self.name,"target":[target.0,target.1,target.2],"why":why,
                "block":self.world.block_name(target.0,target.1,target.2),
                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone())}),
        );
    }

    /// A tick spent waiting for the server's answer is no tick without getting closer. With 512 bots the wait took longer
    /// than the 5 s after which a bot counts as stuck, and it dug down where it stood, in ground outside the job.
    pub(super) fn hold_stall_clocks(&mut self) {
        let now = self.tick_num;
        self.moved_at.1 = (self.moved_at.1 + 1).min(now);
        if let Some(c) = &mut self.chase {
            c.2 = (c.2 + 1).min(now);
        }
        if let Some(since) = &mut self.fallback_path_since {
            *since = (*since + 1).min(now);
        }
    }

    /// Ticks since we last got 0.5 closer to `key` (a dig target, or an item id); `dist` is how far it is now.
    pub(super) fn stall_ticks(&mut self, key: (i32, i32, i32), dist: f64) -> u64 {
        let since = match self.chase {
            Some((t, best, since)) if t == key => {
                if dist < best - 0.5 {
                    self.chase = Some((key, dist, self.tick_num));
                    self.tick_num
                } else {
                    since
                }
            }
            _ => {
                self.chase = Some((key, dist, self.tick_num));
                self.tick_num
            }
        };
        self.tick_num.saturating_sub(since)
    }

    /// Get within reach of a dig target out of reach: walk, and pillar when it is high above.
    /// No closer for 5 s: to the foot of a target off to the side (until 15 s), else goto's fallbacks (dig
    /// down, carve steps, pillar, bridge) toward it. No closer for 22.5 s: return true, the caller skips it
    /// (a clear step retries its skipped blocks once at the end).
    pub(super) async fn chase_out_of_reach(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
    ) -> Result<bool> {
        let eye = [self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]];
        let dist = ((f64::from(target.0) + 0.5 - eye[0]).powi(2)
            + (f64::from(target.1) + 0.5 - eye[1]).powi(2)
            + (f64::from(target.2) + 0.5 - eye[2]).powi(2))
        .sqrt();
        // a pillar jump lifts the eye closer: counted as progress it reset the stall count, and at the top
        // of the jump the chase was back to walking, so the block was never placed (clear_tall 10 high
        // timed out with 'pillar NeedJumpWait' every ~118 ticks). In the air the count stands; landed on
        // the new block the bot is a block higher, which is progress (held throughout, a 10-high pillar ran
        // past the give-up and the rim of the 64-bot trench was skipped bot after bot)
        let pillaring = self.tick_num < self.pillar_jump_until + 20;
        let stalled = match self.chase {
            Some((key, _, since)) if pillaring && key == target && !self.stepper.on_ground => {
                self.tick_num.saturating_sub(since)
            }
            _ => self.stall_ticks(target, dist),
        };
        self.expire_fallback_path();
        if stalled > 450 {
            self.chase = None;
            self.stepper.clear_path();
            return Ok(true);
        }
        // a pillar under way goes on at once (after each block the stall count starts again)
        // (the placement ends the jump's hold: without pillar_next_until every block waited 100 ticks for the
        // stall again, and a pillar 9 high took 45 s)
        let more =
            self.tick_num < self.pillar_next_until && target.1 >= self.grounded_block_pos().1 + 2;
        let pillar_on = (pillaring || more) && self.chase.is_some_and(|c| c.0 == target);
        // A bridge block in the area to clear is itself the nearest block to mine: the bot mined it before
        // stepping on, and placed it again, until the give-up (clear_tall, five times 22 s). So on it goes first.
        let bridging = self
            .bridge_step
            .filter(|b| self.tick_num < b.1 && self.chase.is_some_and(|c| c.0 == target));
        if let Some((c, _)) = bridging {
            let on = (c.0, c.1 + 1, c.2);
            if self.stepper.has_path() {
                return Ok(false);
            }
            if self.grounded_block_pos() != on {
                if self.world.is_solid(c.0, c.1, c.2) {
                    self.stepper.set_path(vec![on]);
                    self.path_target = None;
                }
                return Ok(false);
            }
        }
        // (standing with no way to walk, 15 ticks are enough: a tunnel to an ore took 5 s of standing per block)
        let no_way = stalled > 15 && self.stepper.on_ground && self.tick_num > self.busy_tick + 15;
        if stalled > 100 || no_way || pillar_on || bridging.is_some() {
            // a path the fallbacks set (path_target None) is walked out; a walk path that got no closer is dropped
            if self.stepper.has_path() && self.path_target.is_none() {
                return Ok(false);
            }
            let here = self.grounded_block_pos();
            let overhead = (target.0 - here.0).abs() <= 2 && (target.2 - here.2).abs() <= 2;
            // a target up to 5.5 off sideways and 2 or more above: a pillar where the bot stands lifts the
            // eye level with it, in reach (across the pit the job dug, with no way round, the bot stood
            // at the ledge until the skip)
            let horiz = (f64::from(target.0) + 0.5 - self.pose.xyz[0])
                .hypot(f64::from(target.2) + 0.5 - self.pose.xyz[2]);
            // (5.5: the 64-bot trench ended with bots 4.5 off and 5 under the last surface blocks)
            let climb = overhead || (horiz <= 5.5 && target.1 >= here.1 + 2);
            if !climb && stalled <= 300 {
                // a target on a cliff top: go to its foot first (within 2 sideways), from there the
                // pillar reaches it. Only the pillar fallback needs that, and only when walking failed.
                if let Some(foot) = self.foot_of(target) {
                    if self.stepper.has_path() && self.path_target == Some(foot) {
                        return Ok(false);
                    }
                    if self.walk_toward_exact(foot) || self.stepper.has_path() {
                        return Ok(false);
                    }
                }
            }
            self.stepper.clear_path();
            self.path_target = None;
            // the feet one below a dig target reach it: a target at head height is tunnelled to straight.
            // A pillar only for a target about overhead or near and above: one far off leaves a scaffold
            // in the area that the clear mines again, and the bot pillars and mines in a loop
            // no bridging in lease work: the gap is the pit the job dug, and every bridge block lands in
            // the area to clear again (the 64-bot trench placed hundreds and its solid count rose)
            // Nor over a drop of a few blocks: stepping down leads to the target's foot. The bridge block in a
            // half-dug pit was mined again as part of the area before the bot stood on it, and placed again,
            // until the give-up left the target standing (stairs_pit, one stone high on the wall)
            let (ax, az) = (
                here.0 + (target.0 - here.0).signum(),
                here.2 + (target.2 - here.2).signum(),
            );
            let short_drop = (2..=4).any(|d| self.world.is_solid(ax, here.1 - d, az));
            // (in a tunnel a cave may cross the floor: the way over it is not in the section)
            let over_cave = self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.tunnel.is_some() && !in_any_box(&l.boxes, ax, here.1 - 1, az));
            let bridge = over_cave || self.active_lease.is_none() && !short_drop;
            // (a block of a schematic to go where its feet are: it dug the ground away under itself, seven times)
            let level = if self.world.built.is_some() && target.1 >= here.1 {
                (target.1 - 1).max(here.1)
            } else {
                target.1 - 1
            };
            self.unstick_toward(tx_wire, [target.0, level, target.2], climb, bridge)
                .await?;
            return Ok(false);
        }
        let reached = self.walk_toward(target);
        let here = self.pose.block_pos();
        let cell = self.pillar_target_cell(here.0, here.2);
        let overhead = (target.0 - here.0).abs() <= 2 && (target.2 - here.2).abs() <= 2;
        if !reached && overhead && target.1 > cell.1 + 3 && self.inv.has_placeable_block(None) {
            let _ = self.try_place_block(tx_wire, cell, None).await?;
        }
        Ok(false)
    }

    /// A target at any height: ahead at the bot's own level, or a step up where the way ahead is one. Aimed at the
    /// start's height, a bot in a valley pillared up to it and stood on the pillar, out of blocks, for good.
    pub(super) fn level_target(&self, target: [i32; 3]) -> [i32; 3] {
        let here = self.grounded_block_pos();
        let ahead = (
            here.0 + (target[0] - here.0).signum(),
            here.2 + (target[2] - here.2).signum(),
        );
        let solid = |y: i32| self.world.is_solid(ahead.0, y, ahead.1);
        let step = solid(here.1) && !solid(here.1 + 1) && !solid(here.1 + 2);
        // over a gap the blocks do not span: down here instead of out on a bridge that ends in the air (a cliff over a
        // valley, 62 blocks out and the last one placed: terrain_nav stood there until the time ran out)
        if !step
            && blocks_to_cross(&self.world, here, target)
                .is_some_and(|n| n > self.inv.count_placeable())
        {
            return [target[0], here.1 - 6, target[2]];
        }
        [target[0], here.1 + i32::from(step), target[2]]
    }

    /// No way on toward a goto's goal: before it digs or climbs down, one wide search for a whole way on foot, back over
    /// its own bridge and round a valley if need be. Four at most per goto, 10 s apart.
    pub(super) fn find_detour(&mut self, goal: (i32, i32, i32), any_y: bool) -> bool {
        let now = self.tick_num;
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let Some(s) = self.active_suite.as_mut() else {
            return false;
        };
        if s.detours >= 4 || now < s.detour_after {
            return false;
        }
        s.detour_after = now + 200;
        s.detours += 1;
        let there = |x: i32, y: i32, z: i32| (x, z) == (goal.0, goal.2) && (any_y || y == goal.1);
        let far = |x: i32, y: i32, z: i32| {
            ((x - goal.0).abs() + (z - goal.2).abs()) * 10
                + if any_y { 0 } else { (y - goal.1).abs() * 10 }
        };
        let way = movement::find_path(&self.world, start, there, far, DETOUR_NODES)
            .filter(|p| p.last().is_some_and(|c| there(c.0, c.1, c.2)));
        crate::ledger::emit(
            json!({"event":"detour","worker":self.name,"from":start,"to":goal,"steps":way.as_ref().map(Vec::len)}),
        );
        let Some(p) = way else { return false };
        self.stepper.set_path(p);
        self.path_target = Some(goal);
        self.active_suite.as_mut().unwrap().detour = true;
        true
    }

    pub(super) fn walk_toward_exact(&mut self, goal: (i32, i32, i32)) -> bool {
        self.walk_to(goal, false)
    }

    /// On the way to a cell at most 2 beside `at` and one above or below it. False with no way there.
    pub(super) fn walk_beside(&mut self, at: (i32, i32, i32)) -> bool {
        if self.path_target == Some(at) && self.stepper.has_path() {
            return true;
        }
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let beside = |x: i32, y: i32, z: i32| {
            (x - at.0).abs() <= 2
                && (z - at.2).abs() <= 2
                && (y - at.1).abs() <= 1
                && (x, z) != (at.0, at.2)
        };
        let path = movement::find_path(
            &self.world,
            start,
            beside,
            |x, y, z| ((x - at.0).abs() + (y - at.1).abs() + (z - at.2).abs()) * 10,
            path_budget(start, at, TRAVEL_NODES),
        );
        match path {
            Some(p) if p.last().is_some_and(|&(x, y, z)| beside(x, y, z)) => {
                self.path_target = Some(at);
                self.stepper.set_path(p);
                true
            }
            _ => false,
        }
    }

    /// Path to the goal cell, or with `any_y` to its column at any height.
    pub(super) fn walk_to(&mut self, goal: (i32, i32, i32), any_y: bool) -> bool {
        let _t = crate::prof::EXACT.time();
        if self.stepper.has_path() && self.path_target == Some(goal) {
            return true;
        }
        if self.path_target == Some(goal) && self.tick_num < self.repath_cooldown_until {
            return false;
        }
        self.path_target = Some(goal);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        if let Some(p) = movement::find_path(
            &self.world,
            start,
            |x, y, z| (x, z) == (goal.0, goal.2) && (any_y || y == goal.1),
            |x, y, z| {
                let up = (y - goal.1).abs();
                ((x - goal.0).abs() + (z - goal.2).abs()) * 10 + if any_y { up } else { up * 10 }
            },
            path_budget(start, goal, 35_000),
        ) {
            let reached = p
                .last()
                .is_some_and(|c| (c.0, c.2) == (goal.0, goal.2) && (any_y || c.1 == goal.1));
            if !p.is_empty() {
                self.stepper.set_path(p);
            }
            if !reached {
                self.repath_cooldown_until = self.tick_num + 6;
            }
            return reached;
        }
        self.repath_cooldown_until = self.tick_num + 6;
        false
    }
}
