//! Placing and breaking single blocks, and what is done ahead of the server's answer.

use super::*;

/// Which of its own blocks a bot in a hole of the tunnel's roof may take out from there: one that is not in the tunnel, and
/// the one it stands on. (Afloat in the hole it dug the ones down in the tunnel too: it goes down for those.)
pub(super) fn own_from_roof(
    world: &World,
    feet: (i32, i32, i32),
    on_ground: bool,
    target: (i32, i32, i32),
) -> bool {
    !world.by_tunnel(target.0, target.2)
        || world.off_tunnel(target.0, target.1, target.2)
        || on_ground && target == (feet.0, feet.1 - 1, feet.2)
}

/// These two slots were swapped with a click the server has not come to. (A second at most: no click may follow the swap.)
pub(super) fn swapped_since(
    ops: &[(i32, u64, SlotOp)],
    inv_slot: u8,
    hotbar_slot: u8,
    done: i32,
    now: u64,
) -> bool {
    ops.iter().any(|o| {
        o.0 > done && now < o.1 + 20 && matches!(o.2, SlotOp::Swap { inv, hotbar, .. } if inv == inv_slot && hotbar == hotbar_slot)
    })
}

/// Whether the stop of this dig goes out once more: the server has answered the last one, and had 3 ticks to say that the
/// block is gone. `need` is the dig's ticks by now, `game` the server's time: a long dig is begun anew only when the server
/// would have broken the block by itself after a stop that came too early, at 100 % (`need` is up to 70 %). (One that came
/// out of a stall 147 ticks behind was sent five stops in 3 s, all too early, and the bot drowned.)
pub(super) fn stop_again(pb: &PendingBreak, need: u64, now: u64, acked: i32, game: i64) -> bool {
    let since = now - pb.started_tick;
    let counted = if pb.game == 0 {
        0
    } else {
        (game - pb.game).max(0) as u64
    };
    let wait = 3 + 4 * u64::from(pb.again.0.min(3));
    let worth =
        since < need + 16 || need > LONG_DIG && counted < need * 3 / 2 + 40 && since < 4 * need;
    pb.stop_sent && need > 1 && acked >= pb.seq && now >= pb.again.1 + wait && worth
}

/// Ticks for a whole dig over which the block counts as gone only when the server says so.
const LONG_DIG: u64 = 40;

impl WorkerState {
    pub(super) async fn select_slot_choice(
        &mut self,
        tx_wire: &mut WireWriter,
        choice: SlotChoice,
    ) -> Result<u8> {
        match choice {
            SlotChoice::Hotbar(hb) => {
                if self.held_slot != i16::from(hb) {
                    self.held_slot = i16::from(hb);
                    self.inv.held_hotbar = hb;
                    tx_wire
                        .send(
                            SB_SET_CARRIED_ITEM,
                            &encode_set_carried_item(self.held_slot),
                        )
                        .await?;
                }
                Ok(hb)
            }
            SlotChoice::SwapFromInv {
                inv_slot,
                hotbar_slot,
            } => {
                tx_wire
                    .send(
                        SB_CONTAINER_CLICK,
                        &encode_swap_to_hotbar(
                            self.inv.state_id,
                            i16::from(inv_slot),
                            hotbar_slot as i8,
                        ),
                    )
                    .await?;
                let had = self.inv.slots[usize::from(inv_slot)];
                self.inv.apply_local_swap(inv_slot, hotbar_slot);
                self.slot_ops.push((
                    self.block_seq + 1,
                    self.tick_num,
                    SlotOp::Swap {
                        inv: inv_slot,
                        hotbar: hotbar_slot,
                        had,
                    },
                ));
                if self.held_slot != i16::from(hotbar_slot) {
                    self.held_slot = i16::from(hotbar_slot);
                    self.inv.held_hotbar = hotbar_slot;
                    tx_wire
                        .send(
                            SB_SET_CARRIED_ITEM,
                            &encode_set_carried_item(self.held_slot),
                        )
                        .await?;
                }
                Ok(hotbar_slot)
            }
        }
    }

    /// The same two slots were swapped and the server has not answered: swapped once more, its next word on them fits both
    /// before the first swap and after the second. (The bot took basalt for soul soil and built three blocks of it.)
    pub(super) fn swap_under_way(&self, choice: SlotChoice) -> bool {
        let SlotChoice::SwapFromInv {
            inv_slot,
            hotbar_slot,
        } = choice
        else {
            return false;
        };
        let (done, now) = (self.told_seq.max(self.acked_seq), self.tick_num);
        swapped_since(&self.slot_ops, inv_slot, hotbar_slot, done, now)
    }

    pub(super) async fn close_container_if_open(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if let Some(cid) = self.inv.close_container() {
            tx_wire
                .send(SB_CONTAINER_CLOSE, &encode_container_close(cid as i32))
                .await?;
        }
        Ok(())
    }

    /// The server handled every click up to `seq`; the block updates of those it accepted came before this. A
    /// cell still open was refused (out of reach, someone in the way): the server took no item and sends no slot
    /// update, so the one counted off comes back. Without that a build with exactly enough blocks ended one
    /// short, and fill_water ran "out of blocks" with one left.
    pub(super) fn settle_placements(&mut self, seq: i32) {
        let (done, open): (Vec<_>, Vec<_>) =
            self.pending_places.drain(..).partition(|p| p.seq <= seq);
        self.pending_places = open;
        for p in done {
            // counted as placed when it was sent, and the server never said what is there now: refused
            if let Some(before) = p.ahead_of {
                self.world
                    .set_block(p.target.0, p.target.1, p.target.2, before);
            }
            let accepted = self.world.is_solid(p.target.0, p.target.1, p.target.2);
            if self.trace_clicks {
                crate::ledger::emit(
                    json!({"event":"place_settled","worker":self.name,"seq":p.seq,"target":p.target,"accepted":accepted,
                    "told":p.ahead_of.is_none(),"ack":seq,"sent":p.sent_tick,"tick":self.tick_num,"teleports":self.teleports}),
                );
            }
            if accepted {
                self.refused_run = 0;
                self.refused_at.remove(&p.target);
            } else {
                self.refused_run += 1;
                let n = self.refused_here(p.target);
                self.refused_at.insert(p.target, (n + 1, self.tick_num));
                self.inv.give_back_hotbar(p.hotbar, p.item);
            }
        }
    }

    /// How often in a row the server refused a block in that cell. After 30 s it is worth another try.
    pub(super) fn refused_here(&mut self, c: (i32, i32, i32)) -> u32 {
        let now = self.tick_num;
        self.refused_at.retain(|_, v| now < v.1 + 600);
        self.refused_at.get(&c).map_or(0, |v| v.0)
    }

    /// After the server wrote slots: the clicks it had not come to are done on top of what it said.
    pub(super) fn count_under_way(&mut self, before: u32) {
        let (mut done, now) = (self.told_seq.max(self.acked_seq), self.tick_num);
        // (the server says what a swap changed at once, before it comes to the click after it)
        let swapped = self.slot_ops.iter().rposition(|o| matches!(o.2, SlotOp::Swap { inv, had, .. } if self.inv.truth[usize::from(inv)] != had));
        if let Some(i) = swapped {
            done = done.max(self.slot_ops[i].0 - 1);
            self.slot_ops.drain(..=i);
        }
        self.slot_ops
            .retain(|o| o.0 > done && now < o.1 + ACTION_ACK_TICKS);
        if self.inv.writes() == before || self.slot_ops.is_empty() {
            return;
        }
        let ops: Vec<SlotOp> = self.slot_ops.iter().map(|o| o.2).collect();
        self.inv.replay(&ops);
        for p in self.pending_places.iter_mut().filter(|p| p.seq > done) {
            p.item.1 = self.inv.server_writes[36 + usize::from(p.hotbar.min(8))];
        }
    }

    pub(super) async fn try_place_block(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
        preferred: Option<&str>,
    ) -> Result<PlaceOutcome> {
        self.try_place_block_opts(tx_wire, target, preferred, false)
            .await
    }

    pub(super) async fn try_place_block_opts(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
        preferred: Option<&str>,
        exact_only: bool,
    ) -> Result<PlaceOutcome> {
        if self.tick_num < self.place_cooldown_until {
            return Ok(PlaceOutcome::Cooldown);
        }
        let now = self.tick_num;
        if self.refused_run >= 4
            && self.pending_places.is_empty()
            && self.inv.open_container.is_none()
        {
            // nothing goes down any more, wherever: the bot holds something else than it thinks (a stack counted one too
            // many: each refused click gave the block back that was not there)
            self.refused_run = 0;
            self.held_slot = -1;
            tx_wire
                .send(SB_CONTAINER_CLICK, &encode_resync(self.inv.state_id))
                .await?;
            let c = [
                f64::from(target.0) + 0.5,
                f64::from(target.1) + 0.5,
                f64::from(target.2) + 0.5,
            ];
            let near: Vec<_> = self
                .entities
                .by_id
                .values()
                .filter(|e| (0..3).all(|i| (e.xyz[i] - c[i]).abs() < 2.0))
                .map(|e| (e.name, e.xyz))
                .take(6)
                .collect();
            crate::ledger::emit(
                json!({"event":"resync","worker":self.name,"target":[target.0,target.1,target.2],"near":near,"pos":self.pose.xyz,"held":self.inv.held_hotbar,
                "count":self.inv.slots[36 + usize::from(self.inv.held_hotbar.min(8))].as_ref().map(|i| i.count)}),
            );
            self.place_cooldown_until = now + 10;
            return Ok(PlaceOutcome::Cooldown);
        }
        if self
            .pending_places
            .iter()
            .any(|p| now >= p.sent_tick + ACTION_ACK_TICKS)
        {
            for p in self
                .pending_places
                .iter()
                .filter(|p| now >= p.sent_tick + ACTION_ACK_TICKS)
            {
                if let Some(before) = p.ahead_of {
                    self.world
                        .set_block(p.target.0, p.target.1, p.target.2, before);
                }
            }
            self.pending_places
                .retain(|p| now < p.sent_tick + ACTION_ACK_TICKS);
        }
        if self.world.is_solid(target.0, target.1, target.2) {
            return Ok(PlaceOutcome::Placed);
        }
        // (what stands there of a schematic, a wire or a torch, makes no room for a filler)
        if self.world.built.is_some()
            && !self.world.is_air(target.0, target.1, target.2)
            && !self.world.is_fluid(target.0, target.1, target.2)
            && !self
                .world
                .block_name(target.0, target.1, target.2)
                .is_some_and(|n| n == "snow" || jobs::grows_over(n))
        {
            return Ok(PlaceOutcome::NoSupport);
        }
        // (nor water or lava of it that is poured already: a filler beside a farm's shaft took the place of its lava. A bot that
        // is in lava itself puts a block wherever that gets it out)
        let in_lava = [self.pose.block_pos(), self.grounded_block_pos()]
            .iter()
            .any(|f| self.world.is_lava(f.0, f.1, f.2));
        if !in_lava
            && self
                .world
                .built
                .as_ref()
                .is_some_and(|p| jobs::poured_as_planned(&self.world, p, target))
        {
            return Ok(PlaceOutcome::NoSupport);
        }
        if self.pending_places.iter().any(|p| p.target == target) {
            // a second click on a cell whose first one is still on its way is refused by the server
            return Ok(PlaceOutcome::Cooldown);
        }
        if self.world.is_protected(target.0, target.1, target.2)
            || (!exact_only
                && self
                    .world
                    .would_shut_container(target.0, target.1, target.2))
        {
            return Ok(PlaceOutcome::NoSupport);
        }
        if self.strays(target) {
            crate::ledger::emit(
                json!({"event":"stray","worker":self.name,"cell":target,"pos":self.pose.xyz,"trip":self.trip.is_some(),"surfacing":self.surfacing,
                "swims":self.stepper.in_water,"path":self.stepper.waypoints.iter().take(3).collect::<Vec<_>>()}),
            );
            return Ok(PlaceOutcome::NoSupport);
        }
        let Some((sup, face)) = self
            .click_on
            .take()
            .or_else(|| self.world.find_place_support(target.0, target.1, target.2))
        else {
            return Ok(PlaceOutcome::NoSupport);
        };
        let choice_opt = if exact_only {
            preferred.and_then(|p| self.inv.find_exact_placeable_block(p))
        } else {
            self.inv.find_placeable_block(preferred)
        };
        let Some(choice) = choice_opt else {
            // the last block may come back: the server has not answered its placement yet
            return Ok(if self.pending_places.is_empty() {
                PlaceOutcome::NoBlocks
            } else {
                PlaceOutcome::Cooldown
            });
        };

        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        // the server measures from the eye to the clicked block's nearest point (4.5 plus a 1.0 buffer);
        // to its centre, a cell at a pool's floor was out of reach from the surface
        if dist_to_block(ex, ey, ez, sup.0, sup.1, sup.2) > dig_reach() {
            return Ok(PlaceOutcome::TooFar);
        }

        let pmin_x = self.pose.xyz[0] - 0.30;
        let pmax_x = self.pose.xyz[0] + 0.30;
        let pmin_y = self.pose.xyz[1];
        let pmax_y = self.pose.xyz[1] + 1.80;
        let pmin_z = self.pose.xyz[2] - 0.30;
        let pmax_z = self.pose.xyz[2] + 0.30;
        let overlaps = pmax_x > f64::from(target.0)
            && pmin_x < f64::from(target.0 + 1)
            && pmax_y > f64::from(target.1)
            && pmin_y < f64::from(target.1 + 1) + 0.02
            && pmax_z > f64::from(target.2)
            && pmin_z < f64::from(target.2 + 1);
        // no pillar out through a tunnel's roof
        if overlaps && self.world.off_tunnel(target.0, target.1 + 1, target.2) {
            return Ok(PlaceOutcome::NoSupport);
        }
        // (a torch goes in the cell the bot stands in)
        if overlaps && !(exact_only && preferred == Some("torch")) {
            if self.stepper.on_ground {
                let off = ((f64::from(target.0) + 0.5 - self.pose.xyz[0]).powi(2)
                    + (f64::from(target.2) + 0.5 - self.pose.xyz[2]).powi(2))
                .sqrt();
                if off > 0.15
                    && target.0 == self.pose.block_pos().0
                    && target.2 == self.pose.block_pos().2
                {
                    // off-centre against a wall the jump's box clips the wall and the player never rises:
                    // centre on the cell first
                    if !self.stepper.has_path() {
                        self.stepper.set_path(vec![self.pose.block_pos()]);
                        self.path_target = None;
                    }
                } else if self.cell_taken(target)
                    && self
                        .bots_in(target)
                        .iter()
                        .any(|p| p[1] > self.pose.xyz[1] + 0.01)
                {
                    // another bot pillars in this cell: up together with it, on its next jump (each on its own jump, one
                    // of the two always stood in the cell, and the server refused every block: S1 Airport)
                } else if !self
                    .world
                    .is_solid(target.0, self.pose.block_pos().1 + 2, target.2)
                {
                    // (with a block over the head the jump cannot rise: no jump, and no hold on breaking
                    // that block either)
                    self.stepper.trigger_jump();
                    self.pillar_jump_until = self.tick_num + 12;
                }
            }
            return Ok(PlaceOutcome::NeedJumpWait);
        }
        let me = self.pose.block_pos();
        // (one that waits for work there never jumps: it is asked to walk off. Two bots stood under such a one for minutes)
        if (me.0, me.2) == (target.0, target.2) && self.cell_taken(target) {
            return Ok(PlaceOutcome::NeedJumpWait);
        }
        if self
            .world
            .info(target.0, target.1, target.2)
            .is_some_and(|b| b.is_kelp())
        {
            // (the server puts no block into kelp)
            self.drive_break(tx_wire, target).await?;
            return Ok(PlaceOutcome::Cooldown);
        }

        if self.swap_under_way(choice) {
            return Ok(PlaceOutcome::Cooldown);
        }
        let hb = self.select_slot_choice(tx_wire, choice).await?;
        let cursor = match face {
            Direction::Up => [0.5f32, 1.0, 0.5],
            Direction::Down => [0.5, 0.0, 0.5],
            Direction::North => [0.5, 0.5, 0.0],
            Direction::South => [0.5, 0.5, 1.0],
            Direction::West => [0.0, 0.5, 0.5],
            Direction::East => [1.0, 0.5, 0.5],
        };
        let (yaw, pitch) = look_at(
            ex,
            ey,
            ez,
            f64::from(sup.0) + f64::from(cursor[0]),
            f64::from(sup.1) + f64::from(cursor[1]),
            f64::from(sup.2) + f64::from(cursor[2]),
        );
        self.pose.angles = [yaw, pitch];
        self.block_seq += 1;
        // (without it a filler block against a repeater set its delay instead)
        let opens = self
            .world
            .block_name(sup.0, sup.1, sup.2)
            .is_some_and(crate::schem::opens);
        let sneaked = self.sneaking;
        self.set_sneak(tx_wire, sneaked || opens).await?;
        tx_wire
            .send(
                SB_USE_ITEM_ON,
                &encode_use_item_on(
                    0,
                    sup.0,
                    sup.1,
                    sup.2,
                    face,
                    cursor,
                    false,
                    false,
                    self.block_seq,
                ),
            )
            .await?;
        tx_wire.send(SB_PUNCH, &[]).await?;
        self.set_sneak(tx_wire, sneaked).await?;
        if self.trace_clicks {
            crate::ledger::emit(
                json!({"event":"place_click","worker":self.name,"for":self.active_lease.as_ref().map(|l| l.job.doing()),"way":self.active_lease.as_ref().map(|l| l.job.way()),"seq":self.block_seq,"target":target,"support":sup,
                "pos":self.pose.xyz,"hotbar":hb,"held":self.inv.slots[36 + usize::from(hb)].as_ref().map(|i| i.count)}),
            );
        }
        let mut ahead_of = None;
        if let Some(item) = self.inv.consume_one_hotbar(hb) {
            self.slot_ops
                .push((self.block_seq, self.tick_num, SlotOp::Use { hotbar: hb }));
            self.last_place_tick = self.tick_num;
            // the cell counts as built at once: the next block may stand on it in the same tick (the server works
            // through the clicks in order and has no limit on them)
            if fast() {
                let block = registry::item_info(item.0.item_id)
                    .and_then(|i| registry::find_block_by_name(i.name));
                if let (Some(b), Some(before)) =
                    (block, self.world.get_block(target.0, target.1, target.2))
                {
                    self.world
                        .set_block(target.0, target.1, target.2, b.start_id);
                    ahead_of = Some(before);
                    self.acted_now = true;
                }
            }
            self.pending_places.push(PendingPlace {
                seq: self.block_seq,
                target,
                hotbar: hb,
                item,
                sent_tick: self.tick_num,
                ahead_of,
            });
        }
        self.place_cooldown_until = if ahead_of.is_some() {
            self.tick_num
        } else {
            self.tick_num + 3
        };
        if self.pillar_jump_until > self.tick_num {
            self.pillar_next_until = self.tick_num + 20;
        }
        self.pillar_jump_until = 0;
        // (a new block: what failed on the one before it is no reason to call this one unbreakable)
        self.break_failures.remove(&target);
        if self.active_suite.is_none() {
            self.world.own_placed.insert(target);
            self.note_filler(target, true);
            if self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.kind == "FILL_WATER")
            {
                fill::note_filled(target);
            }
        }
        // every block placed while felling trees is scaffolding to take down at the end (the fallbacks
        // place pillar blocks and steps the step itself never sees). In a build the ones that are not what
        // the plan wants there are taken out again.
        if let Some(s) = &mut self.active_suite {
            if matches!(
                s.steps.front(),
                Some(SuiteStep::ClearTrees { .. } | SuiteStep::SchemBuild { .. })
            ) && !s.scaffolds_placed.contains(&target)
            {
                s.scaffolds_placed.push(target);
            }
        }
        Ok(PlaceOutcome::Placed)
    }

    /// Whether a dig of this block may end at 70 % and count as gone at once. The server takes a stop at 70 % of the
    /// dig as finished and breaks any number of blocks a tick that one tick of digging breaks. MANHATTAN_FAST=0 keeps
    /// the bots to what the normal client does (a server with an anti-cheat). Clearing, trees and
    /// ores only: the other kinds of work finish on what the world says and do not wait for the server's word. A block
    /// it refused once is dug normally.
    pub(super) fn hurried(&self, target: (i32, i32, i32)) -> bool {
        fast()
            && !self.break_failures.contains_key(&target)
            && (self
                .active_lease
                .as_ref()
                .is_some_and(|l| matches!(l.kind.as_str(), "CLEAR_AREA" | "CLEAR_TREES" | "MINE"))
                || self
                    .active_lease
                    .as_ref()
                    .is_some_and(|l| l.kind == "FILL_WATER")
                    && self.wade == Some(target)
                || self.active_suite.as_ref().is_some_and(|s| {
                    matches!(
                        s.steps.front(),
                        Some(SuiteStep::ClearArea { .. } | SuiteStep::ClearTrees { .. })
                    )
                }))
    }

    /// The dig of `pos` is through as far as the bot is concerned; the server's word comes later.
    pub(super) fn go_ahead(&mut self, pos: (i32, i32, i32), state: u32, full: u64) {
        if self.world.has_falling_above(pos.0, pos.1, pos.2)
            || registry::block_info(state).is_falling()
        {
            self.settle_until_tick = self.settle_until_tick.max(self.tick_num + 25);
        }
        self.gone_ahead.push(GoneAhead {
            pos,
            state,
            seq: self.block_seq,
            sent_tick: self.tick_num,
            acked: None,
            full,
        });
        self.world.set_block(pos.0, pos.1, pos.2, 0);
        self.pending_break = None;
        self.last_dig_tick = self.tick_num;
        self.acted_now = true;
    }

    /// Too many digs the server has not answered: wait for it. It answers at the end of a tick and handles every packet it
    /// has before that, so without a limit the digs of 64 bots make a slow tick longer still.
    pub(super) fn far_ahead(&self) -> bool {
        self.gone_ahead.len() >= digs_ahead()
            && self.gone_ahead.iter().filter(|g| g.acked.is_none()).count() >= digs_ahead()
    }

    /// Puts back the blocks the server did not break, and holds the end of the work until it has answered for all.
    pub(super) fn check_gone_ahead(&mut self) {
        let now = self.tick_num;
        let mut i = 0;
        while i < self.gone_ahead.len() {
            let g = &self.gone_ahead[i];
            let refused = g
                .acked
                .is_some_and(|t| now > t + 4 && now > g.sent_tick + g.full + 6)
                || now > g.sent_tick + ACTION_ACK_TICKS;
            if !refused {
                i += 1;
                continue;
            }
            let g = self.gone_ahead.swap_remove(i);
            if self.world.is_air(g.pos.0, g.pos.1, g.pos.2) {
                self.world.set_block(g.pos.0, g.pos.1, g.pos.2, g.state);
                self.put_back.push_back((g.pos, now));
                if self.put_back.len() > 200 {
                    self.put_back.pop_front();
                }
                self.break_failures.entry(g.pos).or_insert(0);
                crate::ledger::emit(
                    json!({"event":"dig_refused","worker":self.name,"target":g.pos,"full":g.full,
                    "waited":now - g.sent_tick,"pos":self.pose.xyz}),
                );
            }
        }
        if !self.gone_ahead.is_empty() || self.pending_places.iter().any(|p| p.ahead_of.is_some()) {
            self.settle_until_tick = self.settle_until_tick.max(now + 2);
        }
    }

    /// Fills one fluid cell beside or over this block, so that it can be dug. At most five of them, then it is dry.
    pub(super) async fn dry_off(
        &mut self,
        tx_wire: &mut WireWriter,
        b: (i32, i32, i32),
    ) -> Result<Option<(i32, i32, i32)>> {
        let me = self.pose.block_pos();
        for (dx, dy, dz) in [(0, 1, 0), (1, 0, 0), (0, 0, 1), (-1, 0, 0), (0, 0, -1)] {
            let c = (b.0 + dx, b.1 + dy, b.2 + dz);
            if !self.world.is_fluid(c.0, c.1, c.2)
                || (c.0, c.2) == (me.0, me.2) && (0..=1).contains(&(c.1 - me.1))
            {
                continue;
            }
            if matches!(
                self.try_place_block(tx_wire, c, None).await?,
                PlaceOutcome::Placed
            ) {
                // (not in own_placed: taking it down would let the water back. Round a schematic's water that is as it should be)
                if self.world.built.is_none() {
                    self.world.own_placed.remove(&c);
                }
                return Ok(Some(c));
            }
        }
        Ok(None)
    }

    /// Walled in on all four sides, and this is a block round the bot with no lava at it: it may dig there, water or not.
    /// (Among the blocks it had plugged the water with, a bot stood in a hole one block wide until the job timed out: no
    /// room to jump, and every side 'wet'.)
    pub(super) fn boxed_in(&self, target: (i32, i32, i32)) -> bool {
        let f = self.pose.block_pos();
        // (in lava already, the block over the head is the way out)
        if target == (f.0, f.1 + 2, f.2) && self.world.is_lava(f.0, f.1, f.2) {
            return true;
        }
        let solid = |x: i32, y: i32, z: i32| self.world.is_solid(x, y, z);
        let sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
        let near = (target.0 - f.0).abs() + (target.2 - f.2).abs() <= 1
            && (0..=2).contains(&(target.1 - f.1));
        let lava = [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, 1), (0, 0, -1)]
            .iter()
            .any(|d| {
                self.world
                    .is_lava(target.0 + d.0, target.1 + d.1, target.2 + d.2)
            });
        // (a step up counts as a way out only with room to jump)
        let roof = solid(f.0, f.1 + 2, f.2);
        if !near || lava {
            return false;
        }
        let walled = sides.iter().all(|(dx, dz)| {
            let (x, z) = (f.0 + dx, f.2 + dz);
            solid(x, f.1 + 1, z) || solid(x, f.1, z) && (roof || solid(x, f.1 + 2, z))
        });
        // or a pocket of a few cells with no way out of it
        walled
            || movement::find_path(
                &self.world,
                f,
                |x, y, z| (x - f.0).abs() + (z - f.2).abs() > 4 || (y - f.1).abs() > 2,
                |_, _, _| 0,
                400,
            )
            .is_none()
    }

    pub(super) async fn drive_break(
        &mut self,
        tx_wire: &mut WireWriter,
        target: (i32, i32, i32),
    ) -> Result<DigResult> {
        DUG.store(true, std::sync::atomic::Ordering::Relaxed);
        let (bx, by, bz) = target;
        if self.no_ground(target) {
            return Ok(DigResult::Unbreakable);
        }
        self.log_ground(target);
        self.note_reopened(target);
        let state = self.world.get_block(bx, by, bz).unwrap_or(0);
        let kelp = registry::block_info(state).is_kelp();
        if registry::block_info(state).is_air() || (registry::block_info(state).is_fluid() && !kelp)
        {
            if let Some(old) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, old.pos).await?;
            }
            return Ok(DigResult::Done);
        }
        if registry::block_info(state).is_unbreakable() || self.world.is_unbreakable(bx, by, bz) {
            return Ok(DigResult::Unbreakable);
        }
        // a tunnel is dug from inside, not from the top of a jump over its roof
        let feet = self.pose.block_pos();
        if self.world.off_tunnel(feet.0, feet.1, feet.2)
            && !(self.world.own_placed.contains(&target)
                && own_from_roof(&self.world, feet, self.stepper.on_ground, target))
        {
            return Ok(DigResult::OutOfReach);
        }
        if self.world.let_out {
            self.opens_build(target);
        }
        // Fleet work never opens a fluid: a block with fluid beside or over it holds that fluid back.
        // Travel, unstick and pillar digs broke the floor of a lava pool over the dug trench and the lava
        // ran over the trench floor (and killed bots). The fluid is plugged first; then the block is dry.
        // (a tree job's log in a pond is cut: the water fills the gap and nothing under it is dug. Refused, the bot
        // floated beside the log for good; logs beside lava stay)
        let pond_log = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "CLEAR_TREES" && in_any_box(&l.boxes, bx, by, bz))
            && self
                .world
                .block_name(bx, by, bz)
                .is_some_and(|n| n.ends_with("_log") || n.ends_with("_wood"))
            && ![(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
                .iter()
                .any(|d| {
                    self.world
                        .info(bx + d.0, by + d.1, bz + d.2)
                        .is_some_and(|b| b.is_lava())
                });
        // (nor its own pillar out of the basin it floods)
        let own_in_basin = self.world.own_placed.contains(&target)
            && self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.kind == "FLOOD");
        // (short of air, or with the head in a block, the bot digs itself free whatever is beside it)
        let free = (self.surfacing || target == self.eye_cell())
            && ![(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
                .iter()
                .any(|d| self.world.is_lava(bx + d.0, by + d.1, bz + d.2));
        // (outside its section, hanging gravel that would come down and open one is left alone too)
        let opens = self.world.touches_fluid_side_or_top(bx, by, bz)
            || self
                .active_lease
                .as_ref()
                .is_some_and(|l| !in_any_box(&l.boxes, bx, by, bz))
                && self.world.loosens_fluid(target, true);
        // (nor a plug in the only way into a tunnel)
        let door = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .is_some_and(|t| t.door == Some(target));
        // (nor the way in from the water outside: once in, the bot closes the opening behind it)
        let way_in = self.in_wet_opening()
            && in_any_box(&self.active_lease.as_ref().unwrap().boxes, bx, by, bz)
            && !tunnel::lava_by(&self.world, target);
        if self.active_lease.is_some()
            && !free
            && !kelp
            && !pond_log
            && !own_in_basin
            && !door
            && !way_in
            && opens
            && self.wade != Some(target)
            && !self.boxed_in(target)
        {
            if let Some(old) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, old.pos).await?;
            }
            return Ok(DigResult::Wet);
        }
        if self.tick_num < self.pillar_jump_until
            && !self
                .pending_break
                .as_ref()
                .is_some_and(|pb| pb.pos == target)
            && dist_to_block(
                self.pose.xyz[0],
                self.pose.xyz[1] + 1.62,
                self.pose.xyz[2],
                bx,
                by,
                bz,
            ) > 3.0
        {
            // a far target only comes in reach at the top of the jump: let the jump place its block first
            return Ok(DigResult::OutOfReach);
        }

        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let tx = f64::from(bx) + 0.5;
        let ty = f64::from(by) + 0.5;
        let tz = f64::from(bz) + 0.5;
        // the server measures reach from the eye to the block's nearest point (range 4.5 plus a 1.0 buffer).
        // Start within the client's 4.5, keep a break going within 5.2: a bot that jumps to pillar would
        // otherwise start it at the top of the jump and abort it on landing, forever
        let breaking_this = self
            .pending_break
            .as_ref()
            .is_some_and(|pb| pb.pos == target);
        let reach = if breaking_this {
            dig_reach().max(5.2)
        } else {
            dig_reach()
        };
        if dist_to_block(ex, ey, ez, bx, by, bz) > reach {
            // keep a break of another block that is in reach: the fallbacks that get us closer (dig down,
            // carve steps, mine overhead) started it, and they run right after this
            let keep = self.pending_break.as_ref().is_some_and(|pb| {
                pb.pos != target && dist_to_block(ex, ey, ez, pb.pos.0, pb.pos.1, pb.pos.2) <= 5.2
            });
            if !keep {
                if let Some(old) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, old.pos).await?;
                }
            }
            return Ok(DigResult::OutOfReach);
        }

        self.stepper.clear_path();
        self.path_target = None;
        let (yaw, pitch) = look_at(ex, ey, ez, tx, ty, tz);
        self.pose.angles = [yaw, pitch];
        let face = best_face(ex, ey, ez, tx, ty, tz);

        if self
            .pending_break
            .as_ref()
            .is_some_and(|pb| pb.pos != target)
        {
            let old = self.pending_break.take().unwrap();
            self.maybe_abort_break(tx_wire, old.pos).await?;
        }

        // the server weighs the break by the player's state when the stop arrives: off the ground or in
        // water mining is 5x slower each, and a stop sent by the on-ground count failed and restarted 16
        // ticks later (4-bot trench: 284 dirt retries, 4x the expected time, bots on pillars and in water)
        let need_now = if self
            .pending_break
            .as_ref()
            .is_some_and(|pb| pb.pos == target && pb.expected_ticks > 1)
            && (!self.stepper.on_ground || self.stepper.in_water)
        {
            let (_, p) =
                self.inv
                    .best_progress_for(state, self.stepper.on_ground, self.stepper.in_water);
            Some(
                if self.pending_break.as_ref().is_some_and(|pb| pb.hurried) {
                    hurried_ticks(p)
                } else {
                    self.inv
                        .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water)
                        .1
                },
            )
        } else {
            None
        };
        let full = self
            .inv
            .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water)
            .1;
        let steady = self.stepper.on_ground && !self.stepper.in_water;
        if let Some(pb) = &mut self.pending_break {
            let elapsed = self.tick_num - pb.started_tick;
            // (the server's count begins when it comes to the start, which may be seconds later)
            if !pb.stop_sent && self.acked_seq < pb.seq {
                pb.game = self.game_time;
            }
            // begun afloat, and now it stands in the dry: the server counts all of it at the speed it has at the end. It
            // went on for the 3 minutes that stone takes under water, where 7 seconds were enough
            let need = if pb.hurried {
                hurried_ticks(self.inv.best_progress_for(state, true, false).1)
            } else {
                full
            };
            if steady && !pb.stop_sent && need.saturating_mul(4) < pb.expected_ticks {
                pb.expected_ticks = need.max(2);
            }
            let expected_now = need_now.map_or(pb.expected_ticks, |n| n.max(pb.expected_ticks));
            if pb.expected_ticks <= 1 && !pb.hurried {
                if elapsed >= 5 {
                    pb.expected_ticks = 6;
                    // (no instant break after all: the server had it in the air still, just off the block before. It has
                    // counted since, and with the stop it is through; without, the bot waited 22 ticks and began again)
                    self.block_seq += 1;
                    let stop = encode_player_action(
                        PlayerActionKind::StopDestroyBlock,
                        bx,
                        by,
                        bz,
                        face,
                        self.block_seq,
                    );
                    tx_wire.send(SB_PLAYER_ACTION, &stop).await?;
                    pb.seq = self.block_seq;
                }
                return Ok(DigResult::Breaking);
            }
            if elapsed >= expected_now && !pb.stop_sent {
                self.block_seq += 1;
                tx_wire
                    .send(
                        SB_PLAYER_ACTION,
                        &encode_player_action(
                            PlayerActionKind::StopDestroyBlock,
                            bx,
                            by,
                            bz,
                            face,
                            self.block_seq,
                        ),
                    )
                    .await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                pb.stop_sent = true;
                pb.seq = self.block_seq;
                pb.again = (0, self.tick_num);
                // (a long one waits for the server's word: the stop may have come too early for it. The bot took the lid
                // over its head for gone, swam up into it, and noticed only after the whole dig once more)
                if pb.hurried && full <= LONG_DIG {
                    self.go_ahead(target, state, full);
                }
            } else if stop_again(
                pb,
                expected_now,
                self.tick_num,
                self.acked_seq,
                self.game_time,
            ) {
                // Answered, and the block still stands: the server had counted a tick or two less than the bot, and a stop
                // under 70 % breaks nothing. It counts on from the same start: a second stop finishes the dig, where
                // beginning anew took all of it once more. (Bots under a lid had no air left for that.)
                self.block_seq += 1;
                let stop = encode_player_action(
                    PlayerActionKind::StopDestroyBlock,
                    bx,
                    by,
                    bz,
                    face,
                    self.block_seq,
                );
                tx_wire.send(SB_PLAYER_ACTION, &stop).await?;
                pb.again = (pb.again.0.saturating_add(1), self.tick_num);
                pb.seq = self.block_seq;
            } else if elapsed >= expected_now + 16
                && elapsed < expected_now + ACTION_ACK_TICKS
                && (self.acked_seq < pb.seq || self.tick_num < self.acked_tick + 16)
            {
                // The server has not got to this dig yet (or only just): a server that stalls for seconds is
                // no reason to give the block up. Four such 'failures' in a stall marked it unbreakable.
            } else if elapsed >= expected_now + 16 {
                let fails = self.break_failures.entry(target).or_insert(0);
                *fails = fails.saturating_add(1);
                let retries = pb.retries.max(*fails);
                let pb_expected = pb.expected_ticks;
                self.block_seq += 1;
                tx_wire
                    .send(
                        SB_PLAYER_ACTION,
                        &encode_player_action(
                            PlayerActionKind::AbortDestroyBlock,
                            bx,
                            by,
                            bz,
                            face,
                            self.block_seq,
                        ),
                    )
                    .await?;
                self.pending_break = None;
                crate::ledger::emit(
                    json!({"event":"break_retry","worker":self.name,"target":[bx,by,bz],"retries":retries,
                        "block":self.world.block_name(bx,by,bz),"expected":pb_expected,"elapsed":elapsed,
                        "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"ground":self.stepper.on_ground}),
                );
                if retries >= 4 {
                    return Ok(DigResult::Unbreakable);
                }
                let (choice, expected) =
                    self.inv
                        .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water);
                if let Some(c) = choice {
                    self.select_slot_choice(tx_wire, c).await?;
                }
                self.block_seq += 1;
                tx_wire
                    .send(
                        SB_PLAYER_ACTION,
                        &encode_player_action(
                            PlayerActionKind::StartDestroyBlock,
                            bx,
                            by,
                            bz,
                            face,
                            self.block_seq,
                        ),
                    )
                    .await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                self.pending_break = Some(PendingBreak {
                    hurried: false,
                    pos: target,
                    started_tick: self.tick_num,
                    expected_ticks: expected.max(1) + u64::from(retries) * 4,
                    last_swing_tick: self.tick_num,
                    stop_sent: false,
                    again: (0, 0),
                    game: self.game_time,
                    seq: self.block_seq,
                    retries,
                    had_falling_above: self.world.has_falling_above(bx, by, bz)
                        || registry::block_info(state).is_falling(),
                });
            } else if !pb.stop_sent && self.tick_num - pb.last_swing_tick >= 4 {
                tx_wire.send(SB_PUNCH, &[]).await?;
                pb.last_swing_tick = self.tick_num;
            }
        } else {
            let (choice, expected) =
                self.inv
                    .best_tool_for(state, self.stepper.on_ground, self.stepper.in_water);
            if expected == u64::MAX {
                return Ok(DigResult::Unbreakable);
            }
            let held_before = self.held_slot;
            let swapped = matches!(choice, Some(SlotChoice::SwapFromInv { .. }));
            if let Some(c) = choice {
                self.select_slot_choice(tx_wire, c).await?;
            }
            // the server applies a newly held tool's efficiency at the player's next tick: a START sent
            // with the switch is no instant break there, and the block stayed until the 22-tick retry.
            // Finish it like a normal dig instead: STOP two ticks later.
            let switched = swapped || self.held_slot != held_before;
            let expected = if expected <= 1 && switched {
                2
            } else {
                expected
            };
            let hurried = self.hurried(target);
            let (at_once, full) = (expected <= 1, expected);
            let expected = if hurried && !at_once {
                let p = self
                    .inv
                    .best_progress_for(state, self.stepper.on_ground, self.stepper.in_water)
                    .1;
                hurried_ticks(p).max(u64::from(switched))
            } else {
                expected
            };
            self.block_seq += 1;
            if self.trace_clicks {
                crate::ledger::emit(
                    json!({"event":"dig_start","worker":self.name,"for":self.active_lease.as_ref().map(|l| l.job.doing()),"way":self.active_lease.as_ref().map(|l| l.job.way()),"seq":self.block_seq,"target":target,
                    "expected":expected,"tick":self.tick_num}),
                );
            }
            tx_wire
                .send(
                    SB_PLAYER_ACTION,
                    &encode_player_action(
                        PlayerActionKind::StartDestroyBlock,
                        bx,
                        by,
                        bz,
                        face,
                        self.block_seq,
                    ),
                )
                .await?;
            tx_wire.send(SB_PUNCH, &[]).await?;
            if hurried && expected == 0 {
                self.block_seq += 1;
                let stop = encode_player_action(
                    PlayerActionKind::StopDestroyBlock,
                    bx,
                    by,
                    bz,
                    face,
                    self.block_seq,
                );
                tx_wire.send(SB_PLAYER_ACTION, &stop).await?;
            }
            if hurried && (at_once || expected == 0) {
                self.go_ahead(target, state, full);
                return Ok(DigResult::Breaking);
            }
            self.pending_break = Some(PendingBreak {
                hurried,
                pos: target,
                started_tick: self.tick_num,
                expected_ticks: expected,
                last_swing_tick: self.tick_num,
                // (an instant break needs no stop; a hurried dig of one tick does: without it every hasted dirt block
                // waited for the retry, and a 16x10x5 box took 17 minutes)
                stop_sent: at_once,
                again: (0, 0),
                game: self.game_time,
                seq: self.block_seq,
                retries: 0,
                had_falling_above: self.world.has_falling_above(bx, by, bz),
            });
        }
        Ok(DigResult::Breaking)
    }

    pub(super) async fn maybe_abort_break(
        &mut self,
        tx_wire: &mut WireWriter,
        pos: (i32, i32, i32),
    ) -> Result<()> {
        if !self.world.is_air(pos.0, pos.1, pos.2) {
            self.block_seq += 1;
            tx_wire
                .send(
                    SB_PLAYER_ACTION,
                    &encode_player_action(
                        PlayerActionKind::AbortDestroyBlock,
                        pos.0,
                        pos.1,
                        pos.2,
                        Direction::Up,
                        self.block_seq,
                    ),
                )
                .await?;
        }
        Ok(())
    }
}
