//! A section of a job: getting in reach, plugging water, digging, collecting the drops, reporting.

use super::*;

/// Whether a section this far off is one to head for over ground.
fn still_far(dist: f64, near: bool) -> bool {
    dist > if near { 96.0 } else { 64.0 }
}

/// The middle of a section to fill, whatever height the way there aims at: that is never under the bot itself. (One bobbed in
/// a flooded shaft: with each wave the aim was one higher or lower, and the count of time with no way began anew.)
pub(super) fn fill_middle(boxes: &[Box3], center: (i32, i32, i32)) -> (i32, i32, i32) {
    boxes.first().map_or(center, |b| {
        (
            (b.x + b.east).div_euclid(2),
            (b.y + b.top).div_euclid(2),
            (b.z + b.south).div_euclid(2),
        )
    })
}

/// Whether a section with its middle at `y` is no climb from height `me`, and close.
pub(super) fn below_here(y: i32, me: i32, d: f64) -> bool {
    // (about as high counts: 2 lower and 40 off under rock, a bot dug itself out three times instead of on. S1 End Portal)
    y < me + 8 && d < 130.0
}

/// Stuck on the way, a bot digs one to its section: in a clear job from anywhere in the pit, in a fill down to one close by.
/// (The bot of a lowest section was killed on the way, and all round it was filled up meanwhile. What was left of the caves
/// ended 14 off: one bot after the other climbed in, dug its way out again and gave the section back. S1 End Portal)
pub(super) fn digs_to_section(clear: bool, down: bool, d: f64) -> bool {
    clear || down && d < 40.0
}

/// Five minutes of work within 4 blocks with nothing dug or placed. (A jump on the spot is no way.)
pub(super) fn stands_still(still: &mut ([f64; 3], u32), me: [f64; 3], acts: bool) -> bool {
    let moved = (0..3).any(|i| (still.0[i] - me[i]).abs() > 4.0);
    if moved || acts {
        *still = (me, 0);
        return false;
    }
    still.1 += 1;
    if still.1 > 6000 {
        still.1 = 0;
        return true;
    }
    false
}

impl WorkerState {
    pub(super) async fn step_active_lease(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if self.survive(tx_wire).await? {
            return Ok(());
        }
        // no pickaxe, or no food while hungry: go to the base with the section held (the heartbeat keeps
        // its lease; handed back, each section used a retry, and a 16-bot run failed 429 sections that way
        // while the first leases taught the bots where the base is)
        if self.trip.is_none() && self.tick_num % 20 == 0 {
            if let Some(reason) = self.trip_reason(true) {
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                self.start_trip(reason);
            }
        }
        if let Some((began, idle)) = self
            .trip
            .as_ref()
            .map(|t| (t.started, t.took.is_empty() && t.dumped == 0))
        {
            self.step_trip(tx_wire).await?;
            if self.trip.is_none() {
                // back to the section: its watchdogs start over (after a trip for nothing they only leave its time out:
                // bots that went five times a second were never found out)
                let now = self.tick_num;
                if let Some(l) = &mut self.active_lease {
                    l.progress_tick = if idle {
                        (l.progress_tick + now.saturating_sub(began)).min(now)
                    } else {
                        now
                    };
                    l.started_tick = now;
                    l.travel_best = (f64::MAX, now);
                }
            }
            return Ok(());
        }
        // at the base with its tools: the respawn point before the walk to the section
        if self.step_spawn_bed(tx_wire).await? || self.step_sleep(tx_wire).await? {
            self.act = Some("bed");
            // the section's watchdogs start over, as after a base trip: the time in bed or on the way to it
            // counted as no progress and the section went back as 'stuck 284 blocks away' (4 times in a
            // 2-bot trench run)
            let now = self.tick_num;
            if let Some(l) = &mut self.active_lease {
                l.progress_tick = now;
                l.started_tick = now;
                l.travel_best = (f64::MAX, now);
            }
            return Ok(());
        }
        for _ in 0..acts_a_tick() {
            if self.far_ahead() {
                if let Some(l) = &mut self.active_lease {
                    l.progress_tick = self.tick_num;
                }
                break;
            }
            self.acted_now = false;
            self.step_lease_work(tx_wire).await?;
            if !self.acted_now || self.active_lease.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Hands the lease back with this outcome and asks for the next one in the same message.
    pub(super) async fn report_lease(
        &mut self,
        tx_wire: &mut WireWriter,
        lease: ActiveLease,
        outcome: String,
        reason: String,
    ) -> Result<()> {
        self.world.roof = None;
        let msg_id = uuid::Uuid::new_v4().to_string();
        self.claim_serial += 1;
        let next_cid = (self.tick_num >= self.rest_until)
            .then(|| format!("{}-{}", self.name, self.claim_serial));
        let msg = chunk_report_msg(
            &msg_id,
            &lease.job_id,
            &lease.chunk_key,
            &outcome,
            &reason,
            lease.lease_epoch,
            next_cid.is_some(),
            next_cid.as_deref(),
            Some(&lease.project_hash),
        );
        tx_wire.send_fleet(&msg).await?;
        self.pending_claim = next_cid.clone();
        self.pending_report = Some(PendingReport {
            msg_id,
            job_id: lease.job_id,
            chunk_key: lease.chunk_key,
            outcome,
            reason,
            lease_epoch: lease.lease_epoch,
            claim_id: next_cid,
            known_project_hash: Some(lease.project_hash),
            last_sent: Instant::now(),
        });
        self.path_target = None;
        self.stepper.clear_path();
        Ok(())
    }

    /// Lease clear with the picked target out of reach: walk to the nearest spot with any clear target in
    /// reach instead of chasing that one block. True while such a walk is under way.
    pub(super) fn step_reach_walk(&mut self, target: (i32, i32, i32)) -> bool {
        if self.tick_num < self.reach_walk_until {
            if self.stepper.has_path() {
                return true;
            }
            // arrived (or the path was dropped): pick from here
            self.reach_walk_until = 0;
            // (in a tunnel look again at once: in those 10 ticks the walk to the pick's own block had taken the bot 40
            // blocks out of the far end, and this search called it back)
            if self
                .active_lease
                .as_ref()
                .is_none_or(|l| l.tunnel.is_none())
            {
                self.reach_search_after = self.tick_num + 10;
                return false;
            }
        }
        let feet = self.pose.block_pos();
        if self
            .reach_pillar
            .is_some_and(|(x, z, t)| t == target && x == feet.0 && z == feet.2)
        {
            // climbing at the spot: no new search until the climb ends
            return false;
        }
        let eye = (self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]);
        if dist_to_block(eye.0, eye.1, eye.2, target.0, target.1, target.2) <= 4.5
            || self.pending_break.is_some()
            || self.tick_num < self.reach_search_after
            || self.tick_num < self.pillar_jump_until + 20
            || !self.stepper.on_ground
        {
            return false;
        }
        let now_millis = now_ms();
        let cands = {
            let lease = self.active_lease.as_ref().unwrap();
            clear_candidates(
                &self.world,
                &lease.boxes,
                &[],
                Some((
                    &lease.assignment,
                    &self.work_world,
                    &lease.chunk_key,
                    lease.lease_epoch,
                    now_millis,
                    &self.lock_boxes,
                )),
                &lease.skipped,
                false,
            )
        };
        // its own pillar and steps last: from the first block of a pillar the nearest thing to mine was that block, so it
        // stepped off, mined it and began again, under every block left hanging over the pit
        let cands = without_own(cands, &self.world.own_placed);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        // (the layer being dug first)
        let layer = if self.tick_num >= self.layers_off_until {
            layer_floor(&cands, feet)
        } else {
            i32::MIN
        };
        let upper: Vec<_> = cands.iter().copied().filter(|c| c.1 >= layer).collect();
        let flat = find_reach_spot_path(&self.world, start, &upper, 3000, 0).or_else(|| {
            (upper.len() < cands.len())
                .then(|| find_reach_spot_path(&self.world, start, &cands, 3000, 0))
                .flatten()
        });
        if let Some((p, c)) = &flat {
            if p.is_empty() {
                // in reach of a candidate already: that one next (the pick's own may be out of reach)
                self.reach_goal = Some(*c);
                // (in a tunnel at once: the walk to the pick's own led out at the far end, over the hill and through a
                // cave to its other side, and on the way there this search called the bot back, for ten minutes)
                let l = self.active_lease.as_ref().unwrap();
                if l.tunnel.is_some()
                    && *c != target
                    && !l.skipped.contains(c)
                    && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
                {
                    self.chase = None;
                    self.stepper.clear_path();
                    self.path_target = None;
                    return true;
                }
            }
        }
        // standing in reach of a candidate already (the pick prefers another): no pillar walk either,
        // two bots walked back and forth between two cells for the rest of a 64-bot run
        let here_ok = flat.as_ref().is_some_and(|(p, _)| p.is_empty());
        let flat = flat.filter(|(p, _)| !p.is_empty());
        let pillar_walk = flat.is_none();
        let found = flat.or_else(|| {
            if !here_ok && self.inv.has_placeable_block(None) {
                find_reach_spot_path(&self.world, start, &cands, 3000, 12)
            } else {
                None
            }
        });
        // the goal of a pillar search: climb there at once (the chase's pillar waited out a 5 s stall
        // before every block, a block up counted as progress, and 7 blocks ran past the 60 s skip; two
        // 64-bot trench bots skipped a grass block 12 over the floor round after round)
        // the walk's goal block is the next target: the pick's own was out of reach, and pillaring toward
        // it while the reach search walked to another block's spot ended in a climb-and-ride-down loop
        // under floating blocks (16-bot trench, 1100 pillar_down events for one bot)
        if let Some((_, c)) = &found {
            self.reach_goal = Some(*c);
        }
        let goal_t = found.as_ref().map_or(target, |(_, c)| *c);
        self.reach_pillar = match (&found, pillar_walk) {
            // an empty path: the pillar spot is the cell the bot stands in
            (Some((p, _)), true) => Some(
                p.last()
                    .map_or((start.0, start.2, goal_t), |c| (c.0, c.2, goal_t)),
            ),
            _ => None,
        };
        if self
            .reach_pillar
            .is_some_and(|(x, z, _)| (x, z) != (start.0, start.2))
            || self.reach_pillar.is_none()
        {
            self.reach_pillar_rise = (i32::MIN, self.tick_num);
        }
        match found.map(|(p, _)| p) {
            Some(p) if !p.is_empty() => {
                // there twice and nothing dug since: the chase goes for the target instead (the walk to a block by a
                // pool and the way round to the target took turns until the job timed out)
                let to = p.last().copied().unwrap_or(start);
                let progress = self.active_lease.as_ref().map_or(0, |l| l.progress_tick);
                let again = if (self.reach_again.0, self.reach_again.1) == (to, progress) {
                    self.reach_again.2 + 1
                } else {
                    0
                };
                self.reach_again = (to, progress, again);
                if again >= 2 {
                    crate::ledger::emit(
                        json!({"event":"reach_again","worker":self.name,"pos":self.pose.xyz,"to":[to.0,to.1,to.2],
                        "goal":[goal_t.0,goal_t.1,goal_t.2],"target":[target.0,target.1,target.2],
                        "below":self.world.block_name(goal_t.0, goal_t.1 - 1, goal_t.2)}),
                    );
                    self.reach_again.2 = 0;
                    self.reach_goal = None;
                    // (kept: its way round led past a nearer block, that one's way back past this one, and the bot paced
                    // between the two for 200 s)
                    self.hold_target = Some((target, self.tick_num + 600));
                    self.reach_search_after = self.tick_num + 600;
                    return false;
                }
                let n = p.len() as u64;
                if self.tick_num % 20 == 0 {
                    crate::ledger::emit(
                        json!({"event":"reach_walk","worker":self.name,"target":[target.0,target.1,target.2],
                            "to":p.last().map(|c| [c.0,c.1,c.2]),"len":n,
                            "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                    );
                }
                self.stepper.set_path(p);
                self.path_target = None;
                self.chase = None;
                self.reach_walk_until = self.tick_num + 40 + n * 12;
                true
            }
            _ => {
                // nothing in reach of any walkable spot: the chase's fallbacks (dig, pillar) for a while
                self.reach_search_after = self.tick_num + 100;
                let feet = self.pose.block_pos();
                // (not with the target above: a bot climbing out of a water shaft under the trench rode
                // its pillar back into the water at the top, again and again)
                self.reach_on_own_pillar = !here_ok
                    && target.1 <= feet.1 + 1
                    && self.stepper.on_ground
                    && self.pillar_cells.contains(&(feet.0, feet.1 - 1, feet.2))
                    && self.world.is_solid(feet.0, feet.1 - 1, feet.2);
                if self.reach_on_own_pillar {
                    // one block down: look again from there at once
                    self.reach_search_after = self.tick_num + 10;
                }
                false
            }
        }
    }

    /// Waiting for work in a cell another bot wants to build in: walk off. (A finished bot stood in its neighbour's
    /// wall, the server refused the blocks and the section failed.)
    pub(super) fn make_room(&mut self) {
        let me = self.pose.xyz;
        if let Ok(mut m) = bot_positions().lock() {
            m.insert(self.name.clone(), me);
        }
        if self.stepper.has_path() || self.tick_num % 5 != 0 {
            return;
        }
        let wanted: Vec<(i32, i32, i32)> = {
            let Ok(mut m) = wanted_cells().lock() else {
                return;
            };
            let now = Instant::now();
            m.retain(|_, until| *until > now);
            m.keys().copied().collect()
        };
        if !wanted.iter().any(|c| stands_in(me, *c)) {
            return;
        }
        let f = self.pose.block_pos();
        let free = |x: i32, y: i32, z: i32| {
            (x - f.0).abs() + (z - f.2).abs() >= 3
                && !wanted
                    .iter()
                    .any(|c| stands_in([f64::from(x) + 0.5, f64::from(y), f64::from(z) + 0.5], *c))
        };
        let path = movement::find_path(
            &self.world,
            nearest_standable(&self.world, f),
            free,
            |_, _, _| 0,
            3000,
        );
        if let Some(p) = path.filter(|p| p.last().is_some_and(|c| free(c.0, c.1, c.2))) {
            crate::ledger::emit(
                json!({"event":"make_room","worker":self.name,"pos":me,"to":p.last()}),
            );
            self.stepper.set_path(p);
            self.path_target = None;
        } else if self.stepper.on_ground {
            // no room to walk off: up along with the other one, block by block
            self.stepper.trigger_jump();
        }
    }

    /// Leaves a block of the section alone for 10 s.
    pub(super) fn spare(&mut self, c: (i32, i32, i32)) {
        let until = self.tick_num + 200;
        if let Some(l) = &mut self.active_lease {
            l.skipped.insert(c);
            // (two minutes with nothing dug: given up like any other, the server's audit opens the section again)
            if self.tick_num < l.started_tick.max(l.progress_tick) + 2400 {
                l.spared.insert(c, until);
            }
        }
        self.reach_goal = None;
        self.chase = None;
    }

    /// Where this Engine's other bots are that have their body in the cell.
    pub(super) fn bots_in(&self, cell: (i32, i32, i32)) -> Vec<[f64; 3]> {
        bot_positions().lock().map_or(Vec::new(), |m| {
            m.iter()
                .filter(|(n, p)| **n != self.name && stands_in(**p, cell))
                .map(|(_, p)| *p)
                .collect()
        })
    }

    /// Another block of the section in reach that can be dug from here.
    pub(super) fn other_in_reach(&self, not: (i32, i32, i32)) -> Option<(i32, i32, i32)> {
        let l = self.active_lease.as_ref()?;
        let (f, p) = (self.pose.block_pos(), self.pose.xyz);
        let mut best: Option<(f64, (i32, i32, i32))> = None;
        for y in f.1 - 4..=f.1 + 6 {
            for z in f.2 - 5..=f.2 + 5 {
                for x in f.0 - 5..=f.0 + 5 {
                    let d = dist_to_block(p[0], p[1] + 1.62, p[2], x, y, z);
                    if (x, y, z) != not
                        && d <= 4.3
                        && best.is_none_or(|b| d < b.0)
                        && self.world.is_solid(x, y, z)
                        && in_any_box(&l.boxes, x, y, z)
                        && !l.skipped.contains(&(x, y, z))
                        && !self.world.touches_fluid_side_or_top(x, y, z)
                        && !self.world.is_unbreakable(x, y, z)
                        && !self.world.is_protected(x, y, z)
                    {
                        best = Some((d, (x, y, z)));
                    }
                }
            }
        }
        best.map(|b| b.1)
    }

    /// Another bot stands on this block and would not get over the fall.
    pub(super) fn drops_a_bot(&self, c: (i32, i32, i32)) -> bool {
        let on = (c.0, c.1 + 1, c.2);
        let bots: Vec<(String, [f64; 3])> = bot_positions().lock().map_or(Vec::new(), |m| {
            m.iter()
                .filter(|(n, p)| **n != self.name && stands_in(**p, on))
                .map(|(n, p)| (n.clone(), *p))
                .collect()
        });
        bots.iter().any(|(n, p)| {
            let health = bot_health()
                .lock()
                .ok()
                .and_then(|m| m.get(n).copied())
                .unwrap_or(20.0);
            would_fall(&self.world, *p, c, health)
        })
    }

    /// The cells other bots of this Engine have their feet in.
    pub(super) fn feet_of_others(&self) -> Vec<(i32, i32, i32)> {
        bot_positions().lock().map_or(Vec::new(), |m| {
            m.iter()
                .filter(|(n, _)| **n != self.name)
                .map(|(_, p)| {
                    (
                        p[0].floor() as i32,
                        (p[1] + 0.01).floor() as i32,
                        p[2].floor() as i32,
                    )
                })
                .collect()
        })
    }

    /// Another bot of this Engine stands in the cell: asks it to move off.
    pub(super) fn cell_taken(&self, cell: (i32, i32, i32)) -> bool {
        let taken = bot_positions().lock().is_ok_and(|m| {
            m.iter()
                .any(|(n, p)| *n != self.name && stands_in(*p, cell))
        });
        if taken {
            if let Ok(mut m) = wanted_cells().lock() {
                m.insert(cell, Instant::now() + Duration::from_secs(3));
            }
        }
        taken
    }

    /// Record this bot's position; with 10 or more of this Engine's bots in its spot, step to a free
    /// neighbouring cell (the one with the fewest bots). True while stepping aside.
    pub(super) fn step_uncrowd(&mut self) -> bool {
        let me = self.pose.xyz;
        let (crowd, near): (usize, Vec<[f64; 3]>) = {
            let Ok(mut m) = bot_positions().lock() else {
                return false;
            };
            m.insert(self.name.clone(), me);
            if self.tick_num % 5 != 0 || self.tick_num < self.uncrowd_until {
                return self.tick_num < self.uncrowd_until && self.stepper.has_path();
            }
            let near: Vec<[f64; 3]> = m
                .iter()
                .filter(|(n, p)| {
                    **n != self.name
                        && (p[0] - me[0]).abs() < 3.0
                        && (p[2] - me[2]).abs() < 3.0
                        && (p[1] - me[1]).abs() < 2.5
                })
                .map(|(_, p)| *p)
                .collect();
            let crowd = near
                .iter()
                .filter(|p| {
                    (p[0] - me[0]).abs() < 0.7
                        && (p[2] - me[2]).abs() < 0.7
                        && (p[1] - me[1]).abs() < 1.0
                })
                .count();
            (crowd, near)
        };
        if crowd < 9 || self.pending_break.is_some() {
            return false;
        }
        let feet = self.pose.block_pos();
        let mut best: Option<((i32, i32, i32), usize)> = None;
        for (dx, dz) in [
            (1, 0),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (1, -1),
            (-1, 1),
            (-1, -1),
        ] {
            for dy in [0, 1, -1] {
                let c = (feet.0 + dx, feet.1 + dy, feet.2 + dz);
                if !movement::is_standable_dry(&self.world, c.0, c.1, c.2) {
                    continue;
                }
                let n = near
                    .iter()
                    .filter(|p| p[0].floor() as i32 == c.0 && p[2].floor() as i32 == c.2)
                    .count();
                if best.is_none_or(|b| n < b.1) {
                    best = Some((c, n));
                }
                break;
            }
        }
        let Some((cell, _)) = best else {
            return false;
        };
        // it did not get there twice (a step up round a corner): work on instead of trying for the rest of the job
        self.uncrowd_from = if self.uncrowd_from.0 == feet {
            (feet, self.uncrowd_from.1 + 1)
        } else {
            (feet, 1)
        };
        if self.uncrowd_from.1 > 2 {
            return false;
        }
        crate::ledger::emit(
            json!({"event":"uncrowd","worker":self.name,"crowd":crowd,"to":[cell.0,cell.1,cell.2],
                "pos":[me[0],me[1],me[2]]}),
        );
        self.stepper.set_path(vec![cell]);
        self.path_target = None;
        self.uncrowd_until = self.tick_num + 30;
        true
    }

    /// One tick of plugging the fluid in and beside the lease's boxes. False when nothing is left to plug.
    pub(super) async fn step_lease_plug(
        &mut self,
        tx_wire: &mut WireWriter,
        near_only: bool,
    ) -> Result<bool> {
        if self.in_wet_opening() {
            return Ok(false);
        }
        let (cell, since) = {
            let lease = self.active_lease.as_ref().unwrap();
            let stick = lease.plug_chase.map(|c| c.0);
            let Some(cell) = pick_lease_plug_cell(
                &self.world,
                &lease.boxes,
                &lease.plug_given_up,
                &self.pose,
                stick,
                near_only,
                lease.tunnel.is_none() && lease.plugged_out.len() < 96,
            ) else {
                self.active_lease.as_mut().unwrap().plug_chase = None;
                return Ok(false);
            };
            let since = match lease.plug_chase {
                Some((c, t)) if c == cell => t,
                _ => self.tick_num,
            };
            (cell, since)
        };
        self.active_lease.as_mut().unwrap().plug_chase = Some((cell, since));
        let boxes = &self.active_lease.as_ref().unwrap().boxes;
        let outside = !near_boxes(boxes, cell, 1);
        // out there nothing is dug, not on the way either: up out of the pit on a pillar
        self.world.plug_only = outside.then(|| boxes.clone());
        let give_up = |w: &mut Self, why: &str| {
            crate::ledger::emit(
                json!({"event":"plug_give_up","worker":w.name,"cell":[cell.0,cell.1,cell.2],"why":why,
                    "block":w.world.block_name(cell.0,cell.1,cell.2),
                    "pos":[w.pose.xyz[0],w.pose.xyz[1],w.pose.xyz[2]]}),
            );
            let l = w.active_lease.as_mut().unwrap();
            l.plug_given_up.insert(cell);
            l.plug_chase = None;
        };
        // 60 s on one cell: a cell the bot cannot get near does not hold the section for ever
        if self.tick_num > since + 1200 {
            give_up(self, "timeout");
            return Ok(true);
        }
        // (of cobblestone in a tunnel: a door in it is told by that)
        let kind = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .map(|_| "cobblestone");
        let placed = self.try_place_block(tx_wire, cell, kind).await?;
        let waited = self.tick_num - since;
        if waited > 0 && waited % 100 == 0 {
            crate::ledger::emit(
                json!({"event":"plug_wait","worker":self.name,"cell":[cell.0,cell.1,cell.2],"result":format!("{placed:?}"),
                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
            );
        }
        match placed {
            PlaceOutcome::Placed => {
                // (not in own_placed: the end-of-section teardown would open a plug outside the boxes again)
                self.world.own_placed.remove(&cell);
                let now = self.tick_num;
                let l = self.active_lease.as_mut().unwrap();
                if outside && l.plugged_out.insert(cell) {
                    crate::ledger::emit(
                        json!({"event":"plug_out","worker":self.name,"cell":[cell.0,cell.1,cell.2],"n":l.plugged_out.len()}),
                    );
                }
                if near_only {
                    l.plug_chase = None;
                }
                l.progress_tick = now;
                self.settle_until_tick = self.tick_num + 4;
                if self.tick_num % 20 == 0 {
                    crate::ledger::emit(
                        json!({"event":"plug_work","worker":self.name,"cell":[cell.0,cell.1,cell.2],
                            "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                    );
                }
            }
            PlaceOutcome::TooFar | PlaceOutcome::NoBlocks if near_only => {
                self.active_lease.as_mut().unwrap().plug_chase = None;
                return Ok(false);
            }
            // (water over a tunnel's roof: up to it on a pillar)
            PlaceOutcome::TooFar
                if self
                    .active_lease
                    .as_ref()
                    .is_some_and(|l| l.tunnel.is_some()) =>
            {
                if self.chase_out_of_reach(tx_wire, cell).await? {
                    give_up(self, "out of reach");
                }
            }
            PlaceOutcome::TooFar => {
                // (no walk leads to a cell 10 up the wall: bots stood under the lake beside S1 Airport's pit, a minute a cell)
                let sup = self
                    .world
                    .find_place_support(cell.0, cell.1, cell.2)
                    .map_or(cell, |s| s.0);
                // on foot while there is a way (20 s at most), then along a planned one, and with none of these up to it
                let climbing = self.stepper.has_path() && self.path_target.is_none();
                let walks =
                    !self.dry.on_the_way() && !climbing && waited <= 400 && self.walk_toward(cell);
                let stands = self.dry.on_the_way() || !self.stepper.has_path();
                if !walks && stands && self.step_work_way(tx_wire, sup).await? {
                    // every step of a long climb counts
                    let l = self.active_lease.as_mut().unwrap();
                    l.plug_chase = Some((cell, since.max(self.tick_num.saturating_sub(900))));
                } else if !walks
                    && (waited > 100
                        || waited > 20
                            && self.tick_num < self.plug_far_until
                            && !self.stepper.has_path())
                {
                    // (the next cell at once: 5 s of waiting for each cell of a pool with no way to it)
                    self.plug_far_until = self.tick_num + 200;
                    // no way there on foot (water left hanging over the pit): up to it, as to a block out of reach
                    // afloat over it, too deep to reach: the water right under the feet first, the rest from on top of that
                    let p = self.pose.block_pos();
                    if self.stepper.in_water || self.world.is_water(p.0, p.1 - 1, p.2) {
                        let given_up = &self.active_lease.as_ref().unwrap().plug_given_up;
                        let under =
                            (cell.1 + 1..p.1)
                                .rev()
                                .take(3)
                                .map(|y| (p.0, y, p.2))
                                .find(|c| {
                                    self.world.is_water(c.0, c.1, c.2)
                                        && !given_up.contains(c)
                                        && self.world.find_place_support(c.0, c.1, c.2).is_some()
                                });
                        if let Some(c) = under.filter(|_| (p.0, p.2) == (cell.0, cell.2)) {
                            let now = self.tick_num;
                            self.active_lease.as_mut().unwrap().plug_chase = Some((c, now));
                            return Ok(true);
                        }
                    }
                    self.expire_fallback_path();
                    if !(self.stepper.has_path() && self.path_target.is_none()) {
                        self.stepper.clear_path();
                        self.path_target = None;
                        let p = self.pose.block_pos();
                        let near = (p.0 - cell.0).abs().max((p.2 - cell.2).abs()) <= 4;
                        self.unstick_toward(tx_wire, [cell.0, cell.1, cell.2], near, true)
                            .await?;
                    }
                }
            }
            PlaceOutcome::NeedJumpWait if waited > 60 && !self.stepper.has_path() => {
                // it stands in the cell and cannot jump clear of it: a step aside, from the water also up onto the bank
                let p = self.pose.block_pos();
                let sides = [(1, 0), (0, 1), (-1, 0), (0, -1)];
                let solid = |c: (i32, i32, i32)| self.world.is_solid(c.0, c.1, c.2);
                let lid = (p.0, p.1 + 2, p.2);
                let up = if self.stepper.in_water && !solid(lid) {
                    2
                } else {
                    0
                };
                let aside = (0..=up)
                    .flat_map(|dy| sides.map(|(dx, dz)| (p.0 + dx, p.1 + dy, p.2 + dz)))
                    .find(|&(x, y, z)| {
                        solid((x, y - 1, z))
                            && !solid((x, y, z))
                            && !solid((x, y + 1, z))
                            && !self.world.is_lava(x, y, z)
                    });
                if let Some(c) = aside {
                    self.stepper.set_path(vec![c]);
                    self.path_target = None;
                } else {
                    // walled in: the block over its head, for room to jump, or afloat with that open a step in the wall
                    let wall = sides
                        .iter()
                        .flat_map(|(dx, dz)| [1, 2].map(|dy| (p.0 + dx, p.1 + dy, p.2 + dz)))
                        .find(|&c| {
                            solid(c)
                                && !self.world.is_unbreakable(c.0, c.1, c.2)
                                && self.boxed_in(c)
                        });
                    let dig = if solid(lid) || !self.stepper.in_water {
                        Some(lid)
                    } else {
                        wall
                    };
                    let shut = match dig {
                        Some(c) => matches!(self.drive_break(tx_wire, c).await?, DigResult::Wet),
                        None => true,
                    };
                    if shut {
                        // that one stays (water behind it): out of here the way there is, and back from the other side
                        let out = |x: i32, y: i32, z: i32| {
                            (x - p.0).abs() + (z - p.2).abs() > 2 && !self.world.is_fluid(x, y, z)
                        };
                        if let Some(way) =
                            movement::find_path(&self.world, p, out, |_, _, _| 0, 400)
                        {
                            self.stepper.set_path(way);
                            self.path_target = None;
                        }
                    }
                }
            }
            PlaceOutcome::NoBlocks if self.fetch_drop_for_blocks() => {}
            PlaceOutcome::NoSupport => give_up(self, "no support"),
            // in a tunnel no block comes by itself: some from the chest, or on without (it stood 60 s at each of five cells,
            // four or five minutes in all, in one run of ten through a river's bed)
            PlaceOutcome::NoBlocks
                if waited > 100
                    && self
                        .active_lease
                        .as_ref()
                        .is_some_and(|l| l.tunnel.is_some()) =>
            {
                let asked = self
                    .trip_unmet_until
                    .get("cobblestone")
                    .is_some_and(|t| *t > self.tick_num);
                let mine = self.tunnel().mine.is_some();
                if !asked
                    && !mine
                    && self
                        .base
                        .as_ref()
                        .is_some_and(|b| b.1.has_tools() && b.1.restock)
                {
                    self.active_lease.as_mut().unwrap().plug_chase = None;
                    self.start_trip("restock cobblestone".into());
                } else {
                    give_up(self, "no blocks");
                }
            }
            // out of blocks: wait (drops, a top-up); the 60 s timeout still ends the wait for this cell
            PlaceOutcome::NoBlocks => {}
            PlaceOutcome::Cooldown | PlaceOutcome::NeedJumpWait => {}
        }
        Ok(true)
    }

    /// One tick of the way to a far section; hands it back after 3 minutes without getting closer.
    pub(super) async fn step_travel(
        &mut self,
        tx_wire: &mut WireWriter,
        center: (i32, i32, i32),
    ) -> Result<()> {
        // (in the pit the job digs, the next section is across its floor or down its wall, not out of it and in again)
        let clear = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "CLEAR_AREA");
        if self.step_on_work_way(tx_wire).await? {
            let now = self.tick_num;
            let l = self.active_lease.as_mut().unwrap();
            l.progress_tick = now;
            l.travel_best.1 = now;
            return Ok(());
        }
        // (it had not worked under rock yet, and knew of no way it may dig: fallen into a flooded mineshaft under the fill it
        // went round in there for minutes, on its way to a section 80 higher. S1 Airport)
        let fill = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "FILL_WATER");
        // (at its water the bot goes from cell to cell this way too: those are no far section, and each new one is a new try. One on
        // the shore was taken for stuck and stood there. flow-06)
        let far = fill && self.active_lease.as_ref().is_some_and(|l| l.travelling);
        let mid = if far {
            fill_middle(&self.active_lease.as_ref().unwrap().boxes, center)
        } else {
            center
        };
        if fill {
            self.may_dig_out();
        }
        let d = (f64::from(center.0) + 0.5 - self.pose.xyz[0])
            .hypot(f64::from(center.2) + 0.5 - self.pose.xyz[2]);
        // (to a section under it out is the wrong way: it dug itself up to the grass, climbed down into the pit again and
        // dug itself up again, for 7 minutes. S1 End Portal)
        let me = self.pose.block_pos().1;
        let down = if far {
            below_here(mid.1, me, d)
        } else {
            center.1 + 4 < me && d < 130.0
        };
        if self.from_above.is_some_and(|c| c != mid || !down) {
            self.from_above = None;
        }
        if (!(clear || down) || self.dry.leaving()) && self.step_way_out(tx_wire).await? {
            return Ok(());
        }
        // no closer for 5 s (no way out of the pit the job dug: the walls are higher than a step):
        // goto's fallbacks, carve steps or pillar, toward the lease. The 64-bot trench ended with
        // dozens of bots standing in the pit with no path to their next lease.
        // 3 minutes without getting 8 closer: hand the section back for a bot that can get there (a
        // 64-bot trench bot sat in a stone pit 196 off for the rest of the run, holding the last lease)
        let gave_up = {
            let now = self.tick_num;
            let l = self.active_lease.as_mut().unwrap();
            // (travel has its own watchdog: the work's 5-minute count starts when work does)
            l.progress_tick = now;
            // (to the next place of the same job: it is as far off as it is)
            if l.kind == "SCHEM_BUILD" && l.job.sets_out(center) {
                l.travel_best = (d, now);
            }
            if d < l.travel_best.0 - 8.0 {
                l.travel_best = (d, now);
            }
            now > l.travel_best.1 + 3600
        };
        if gave_up {
            crate::ledger::emit(
                json!({"event":"lease_unreached","worker":self.name,"dist":d,
                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
            );
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            self.hand_on_own_blocks();
            let lease = self.active_lease.take().unwrap();
            self.chase = None;
            self.report_lease(
                tx_wire,
                lease,
                "DEFERRED".to_owned(),
                format!("could not reach the chunk: stuck {d:.0} blocks away"),
            )
            .await?;
            return Ok(());
        }
        if self.way_in(tx_wire, center).await? {
            return Ok(());
        }
        // (it climbed out of the caves: not into them again, but down from over the section)
        if self.from_above.is_some() && d <= 6.0 {
            if self.step_work_way(tx_wire, mid).await? || !self.no_work_way() {
                return Ok(());
            }
            self.from_above = None;
        }
        let stalled = self.stall_ticks((mid.0, mid.1 + 8192, mid.2), d);
        self.expire_fallback_path();
        // (from under rock only: one on the shore built itself a way through the water, 22 blocks outside the area. flow-06)
        let own_way =
            clear || far && digs_to_section(clear, down, d) && stalled > 60 && self.under_cover();
        if (clear || down)
            && stalled > 60
            && d < 130.0
            && (own_way && self.step_work_way(tx_wire, mid).await?
                || self.step_way_out(tx_wire).await?)
        {
            if far && self.dry.leaving() {
                self.from_above = Some(mid);
            }
            return Ok(());
        }
        let reached = if stalled > self.climb_wait() && !self.keeps_its_way(center, stalled) {
            self.climb_until = self.tick_num + 60;
            if !(self.stepper.has_path() && self.path_target.is_none()) {
                self.stepper.clear_path();
                self.path_target = None;
                // a pillar only for a lease centre about overhead: 470 blocks off, bots in a village house
                // tried to pillar on stairs and trapdoors ('pillar TooFar') for the rest of the run
                let near = (f64::from(center.0) + 0.5 - self.pose.xyz[0])
                    .hypot(f64::from(center.2) + 0.5 - self.pose.xyz[2])
                    <= 6.0;
                self.unstick_toward(tx_wire, [center.0, center.1, center.2], near, false)
                    .await?;
            }
            if stalled > 400 {
                // try the planner again from wherever the fallbacks got us
                self.chase = None;
            }
            false
        } else {
            let over = self.from_above.and_then(|c| {
                (c.1..c.1 + 200)
                    .rev()
                    .find(|&y| self.world.is_solid(c.0, y, c.2))
                    .map(|y| (c.0, y + 1, c.2))
            });
            self.walk_toward(over.unwrap_or(center))
        };
        if self.tick_num % 40 == 0 {
            let (bx, by, bz) = self.pose.block_pos();
            let mut around = Vec::new();
            for dy in 0..=2 {
                for dz in -1..=1 {
                    for dx in -1..=1 {
                        if self.world.is_solid(bx + dx, by + dy, bz + dz) {
                            around.push(format!(
                                "{},{},{}:{}",
                                bx + dx,
                                by + dy,
                                bz + dz,
                                self.world
                                    .block_name(bx + dx, by + dy, bz + dz)
                                    .unwrap_or("?")
                            ));
                        }
                    }
                }
            }
            crate::ledger::emit(
                json!({"event":"lease_travel","worker":self.name,"target":[center.0,center.1,center.2],
                    "pos":[self.pose.xyz[0].round(),self.pose.xyz[1].round(),self.pose.xyz[2].round()],
                    "reached":reached,"stride":self.stepper.stride,"careful":self.stepper.careful,"short":self.stepper.short,"vy":self.stepper.vy,"teleports":self.teleports,"food":self.food,"lead":self.lead.blocks(),
                    "fight":self.fight.map(|f| f.0),"has_path":self.stepper.has_path(),"pending_break":self.pending_break.is_some(),
                    "next":self.stepper.waypoints.iter().take(3).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                    "y":self.pose.xyz[1],"ground":self.stepper.on_ground,"water":self.stepper.in_water,
                    "x":self.pose.xyz[0],"z":self.pose.xyz[2],
                    "chunks":self.world.chunks.len(),"batches":self.chunk_batches,
                    "own_chunk":self.world.chunks.contains_key(&(bx >> 4, bz >> 4)),
                    "next_chunk":self.stepper.waypoints.front().map(|w| self.world.chunks.contains_key(&(w.0 >> 4, w.2 >> 4))),
                    "missing_box_chunks":self.active_lease.as_ref().map(|l| l.boxes.iter().flat_map(|b| {
                        let mut v = Vec::new();
                        for cz in (b.z >> 4)..=(b.south >> 4) { for cx in (b.x >> 4)..=(b.east >> 4) {
                            if !self.world.chunks.contains_key(&(cx, cz)) { v.push([cx, cz]); } } }
                        v }).collect::<Vec<_>>()),
                    "around":around}),
            );
        }
        if !reached && !self.stepper.has_path() && self.tick_num >= self.repath_cooldown_until {
            let near = (f64::from(center.0) + 0.5 - self.pose.xyz[0])
                .hypot(f64::from(center.2) + 0.5 - self.pose.xyz[2])
                <= 6.0;
            self.unstick_toward(tx_wire, [center.0, center.1, center.2], near, true)
                .await?;
        }
        Ok(())
    }

    /// The drops the bot can still fetch for its section: in its boxes or right beside them, nearest first.
    pub(super) fn nearest_section_drop(&self) -> Option<(i32, [f64; 3], f64)> {
        let lease = self.active_lease.as_ref()?;
        let p = self.pose.xyz;
        self.entities
            .by_id
            .values()
            .filter(|e| {
                e.is_item
                    && !lease.collect.given_up.contains(&e.id)
                    && lease.boxes.iter().any(|b| drop_belongs(b, e.xyz))
            })
            .map(|e| {
                let d = ((e.xyz[0] - p[0]).powi(2)
                    + (e.xyz[1] - p[1]).powi(2)
                    + (e.xyz[2] - p[2]).powi(2))
                .sqrt();
                // (the drop it is on its way to stays the target: two about as far off would take turns)
                let going = lease.collect.item == Some(e.id);
                (e.id, e.xyz, d, if going { d - 1.5 } else { d })
            })
            .filter(|(_, _, d, _)| *d <= 28.0)
            .min_by(|a, b| a.3.total_cmp(&b.3))
            .map(|(id, xyz, d, _)| (id, xyz, d))
    }

    /// Whether a walk leads to any of the section's drops that are not given up.
    pub(super) fn drop_in_walk(&self) -> bool {
        let Some(lease) = self.active_lease.as_ref() else {
            return false;
        };
        let cells: HashSet<(i32, i32, i32)> = self
            .entities
            .by_id
            .values()
            .filter(|e| {
                e.is_item
                    && !lease.collect.given_up.contains(&e.id)
                    && lease.boxes.iter().any(|b| drop_belongs(b, e.xyz))
            })
            .map(|e| {
                nearest_standable(
                    &self.world,
                    (
                        e.xyz[0].floor() as i32,
                        e.xyz[1].floor() as i32,
                        e.xyz[2].floor() as i32,
                    ),
                )
            })
            .collect();
        way_to_any(
            &self.world,
            nearest_standable(&self.world, self.pose.block_pos()),
            &cells,
        )
    }

    /// The section is dug: walk over its drops before it is reported (the project's `pickupEnabled`). Only walks,
    /// never digs or builds for a drop. With a full inventory it goes to the dump chests, the section held, and
    /// comes back for the rest. True while the bot is at it.
    pub(super) fn step_collect(&mut self) -> bool {
        let now = self.tick_num;
        let Some(base) = self.base.as_ref().map(|b| b.1.clone()) else {
            return false;
        };
        if !base.pickup || self.active_lease.as_ref().is_none_or(|l| l.collect.done) {
            return false;
        }
        let next = self.nearest_section_drop();
        let items = self.entities.by_id.values().filter(|e| e.is_item).count();
        let full = self.inv.free_player_slots() == 0;
        let dump_due = full && self.trip_dump_due(&base, false);
        let Some(lease) = &mut self.active_lease else {
            return false;
        };
        let c = &mut lease.collect;
        if c.since == 0 {
            c.since = now;
            c.items = items;
            c.progress = now;
        }
        if items != c.items {
            c.items = items;
            c.progress = now;
        }
        let trip = dump_due && next.is_some() && c.trips < COLLECT_TRIPS;
        // (the last block's drop comes a moment after the block is gone, and can be picked up half a second later)
        let waiting = next.is_none() && now < c.since + 12;
        if !waiting
            && !trip
            && (next.is_none()
                || full
                || now > c.since + COLLECT_TICKS
                || now > c.progress + COLLECT_IDLE_TICKS)
        {
            c.done = true;
            c.item = None;
            crate::ledger::emit(
                json!({"event":"collected","worker":self.name,"chunk":lease.chunk_key,
                "ticks":now - c.since,"trips":c.trips,"given_up":c.given_up.len(),"full":full,"left":next.is_some()}),
            );
            self.stepper.clear_path();
            self.path_target = None;
            self.chase = None;
            return false;
        }
        lease.progress_tick = now;
        self.act = Some("collect");
        if trip {
            // the time on the way does not count
            c.trips += 1;
            c.since = 0;
            c.item = None;
            // (into a tunnel it finds its own way back)
            c.back = lease.tunnel.is_none().then(|| (self.pose.block_pos(), 0));
            self.start_trip("dump".into());
            return true;
        }
        let Some((id, xyz, dist)) = next else {
            return true;
        };
        c.item = Some(id);
        let cell = (
            xyz[0].floor() as i32,
            xyz[1].floor() as i32,
            xyz[2].floor() as i32,
        );
        if self.stall_ticks((cell.0, cell.1 - 4096, cell.2), dist) > 60 {
            // (from the bottom of the shaft it had dropped into it gave up 23 drops one by one, 3 s each)
            // in a hole beside the pit with a way in and none out it still gave up 33 drops one by one, 100 s
            let at = self.pose.block_pos();
            let again = self.active_lease.as_mut().map_or(0, |l| {
                let (p, n) = l.collect.stuck;
                let same = n > 0
                    && (p.0 - at.0).abs() <= 3
                    && (p.1 - at.1).abs() <= 3
                    && (p.2 - at.2).abs() <= 3;
                l.collect.stuck = if same {
                    (p, n.saturating_add(1))
                } else {
                    (at, 1)
                };
                l.collect.stuck.1
            });
            let cut_off =
                again >= 2 && self.stepper.on_ground && (again >= 6 || !self.drop_in_walk());
            let climbs = self.active_lease.as_ref().map_or(0, |l| l.collect.climbs);
            if climbs < 3
                && self
                    .active_lease
                    .as_ref()
                    .is_some_and(|l| l.tunnel.is_none())
                && self.stepper.on_ground
                && self.inv.has_placeable_block(None)
                && (cut_off || self.in_pocket())
                && self.start_climb_out()
            {
                if let Some(l) = &mut self.active_lease {
                    l.collect.climbs += 1;
                    l.collect.stuck.1 = 0;
                }
                self.chase = None;
                return true;
            }
            // no closer in 3 s: leave it and the others in its cell (all of them with no way to any)
            let in_cell: Vec<i32> = self
                .entities
                .by_id
                .values()
                .filter(|e| {
                    e.is_item
                        && (cut_off
                            || [0, 1, 2]
                                .iter()
                                .all(|&i| e.xyz[i].floor() == xyz[i].floor()))
                })
                .map(|e| e.id)
                .collect();
            if let Some(l) = &mut self.active_lease {
                l.collect.given_up.extend(in_cell);
            }
            self.stepper.clear_path();
            self.path_target = None;
            self.chase = None;
            return true;
        }
        let goal = nearest_standable(&self.world, cell);
        let _ = self.walk_toward_exact(goal);
        true
    }

    pub(super) async fn step_lease_work(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if self.step_uncrowd() {
            return Ok(());
        }
        if self.step_job_lease(tx_wire).await? {
            return Ok(());
        }
        if self.mine_deadly(tx_wire).await? || self.step_tunnel(tx_wire).await? {
            return Ok(());
        }
        if self.step_mine(tx_wire).await? {
            return Ok(());
        }

        let now = self.tick_num;
        // (whatever it is that holds it, and whatever counts as progress there: three bots held their sections for up to 70
        // minutes, jumping on the spot, and twelve waited for these. S1 End Portal)
        let acts = self.pending_break.is_some()
            || now <= self.last_dig_tick.max(self.last_place_tick) + 40;
        if stands_still(&mut self.still, self.pose.xyz, acts) {
            crate::ledger::emit(
                json!({"event":"lease_unreached","worker":self.name,"why":"stood still","pos":self.pose.xyz,
                "ground":self.stepper.on_ground,"dry":format!("{:?}", self.dry)}),
            );
            let lease = self.active_lease.take().unwrap();
            self.chase = None;
            self.stepper.clear_path();
            return self
                .report_lease(
                    tx_wire,
                    lease,
                    "DEFERRED".to_owned(),
                    "stood still for 5 minutes".to_owned(),
                )
                .await;
        }
        if let Some(l) = self.active_lease.as_mut().filter(|l| !l.spared.is_empty()) {
            let over: Vec<_> = l
                .spared
                .iter()
                .filter(|(_, t)| **t <= now)
                .map(|(c, _)| *c)
                .collect();
            for c in over {
                l.spared.remove(&c);
                l.skipped.remove(&c);
            }
        }
        let now_millis = now_ms();
        let (loaded, center, kind, next_target, travelling, own_since, own_next) = {
            let lease = self.active_lease.as_ref().unwrap();
            if now_millis >= lease.assignment.expires_ms {
                self.pending_break = None;
                self.stepper.clear_path();
                return Ok(());
            }
            let loaded = lease.boxes.iter().all(|b| self.world.is_box_loaded(b));
            // far from every box the bot is travelling, loaded or not: in work mode two 64-bot trench bots
            // sealed in a water cave 50 off skipped the section's blocks one by one for 10+ minutes, with
            // neither the travel watchdog nor travel's leave to dig its way out
            let (px, pz) = (self.pose.xyz[0], self.pose.xyz[2]);
            let box_dist = lease
                .boxes
                .iter()
                .map(|b| {
                    let dx = (f64::from(b.x) - px)
                        .max(px - f64::from(b.east + 1))
                        .max(0.0);
                    let dz = (f64::from(b.z) - pz)
                        .max(pz - f64::from(b.south + 1))
                        .max(0.0);
                    dx.hypot(dz)
                })
                .fold(f64::MAX, f64::min);
            // (a margin: at 19-20 off a bot in a water pit flipped between travel's path west and work's
            // path east every few ticks and followed neither, 4 bots in a row on one section)
            // (on the way round to one of its blocks it goes on: 20 off travel took over and led it back)
            let on_way = self.stepper.has_path()
                && self
                    .path_target
                    .is_some_and(|t| in_any_box(&lease.boxes, t.0, t.1, t.2));
            let far = lease.tunnel.is_none()
                && box_dist
                    > match (lease.travelling, on_way) {
                        (true, _) => 12.0,
                        (_, true) => 40.0,
                        _ => 20.0,
                    };
            let b0 = lease.boxes[0];
            let center = (
                (b0.x + b0.east).div_euclid(2),
                b0.top + 1,
                (b0.z + b0.south).div_euclid(2),
            );
            let target = if loaded {
                match lease.kind.as_str() {
                    "CLEAR_TREES" => pick_tree_log_target(
                        &self.world,
                        &lease.boxes,
                        &lease.skipped,
                        &self.pose,
                        self.chase.map(|c| c.0),
                    ),
                    "MINE" if !lease.mine_blocks.is_empty() => pick_mine_target(
                        &self.world,
                        &lease.boxes,
                        &lease.mine_blocks,
                        &lease.skipped,
                        &self.pose,
                        self.chase.map(|c| c.0),
                    ),
                    // a break under way goes on: two blocks at the edge of reach with near-equal scores
                    // swapped every tick, each swap restarted the break, and a 64-bot trench bot stood
                    // there for the rest of the run with neither mined
                    _ if self.pending_break.as_ref().is_some_and(|pb| {
                        self.tick_num < pb.started_tick + pb.expected_ticks * 3 + 60
                            && self.world.is_solid(pb.pos.0, pb.pos.1, pb.pos.2)
                            && in_any_box(&lease.boxes, pb.pos.0, pb.pos.1, pb.pos.2)
                            && !lease.skipped.contains(&pb.pos)
                            && !self
                                .world
                                .touches_fluid_side_or_top(pb.pos.0, pb.pos.1, pb.pos.2)
                    }) =>
                    {
                        self.pending_break.as_ref().map(|pb| pb.pos)
                    }
                    // during a pillar jump keep the target the pillar is for (see the clear step)
                    _ if self.tick_num < self.pillar_jump_until + 20
                        && self.chase.is_some_and(|c| {
                            let t = c.0;
                            !lease.skipped.contains(&t)
                                && self.world.is_solid(t.0, t.1, t.2)
                                && lease.boxes.iter().any(|b| {
                                    (b.x..=b.east).contains(&t.0)
                                        && (b.y..=b.top).contains(&t.1)
                                        && (b.z..=b.south).contains(&t.2)
                                })
                        }) =>
                    {
                        self.chase.map(|c| c.0)
                    }
                    _ if lease.kind == "CLEAR_AREA"
                        && self.hold_target.is_some_and(|(g, until)| {
                            self.tick_num < until
                                && self.world.is_solid(g.0, g.1, g.2)
                                && in_any_box(&lease.boxes, g.0, g.1, g.2)
                                && !lease.skipped.contains(&g)
                                && !self.world.touches_fluid_side_or_top(g.0, g.1, g.2)
                        }) =>
                    {
                        self.hold_target.map(|h| h.0)
                    }
                    // the block the reach search walked or climbed to reach goes first
                    _ if lease.kind == "CLEAR_AREA"
                        && self.reach_goal.is_some_and(|g| {
                            self.world.is_solid(g.0, g.1, g.2)
                                && in_any_box(&lease.boxes, g.0, g.1, g.2)
                                && !lease.skipped.contains(&g)
                                && !self.world.touches_fluid_side_or_top(g.0, g.1, g.2)
                        }) =>
                    {
                        self.reach_goal
                    }
                    _ => pick_clear_target(
                        &self.world,
                        &lease.boxes,
                        &[],
                        Some((
                            &lease.assignment,
                            &self.work_world,
                            &lease.chunk_key,
                            lease.lease_epoch,
                            now_millis,
                            &self.lock_boxes,
                        )),
                        &lease.skipped,
                        &self.pose,
                        false,
                        self.chase.map(|c| c.0),
                        &|state| self.inv.held_is_best(state),
                        self.tick_num >= self.layers_off_until,
                    ),
                }
            } else {
                None
            };
            // only its own blocks left: with those above and beside the section from the top down, below. (Up a new tower to one
            // of its old blocks over the section, a bot found the tower's foot in the section, dug that first and began
            // again, each time with more left above: S1 Airport)
            let only_own = loaded
                && lease.kind == "CLEAR_AREA"
                && target.is_none_or(|t| {
                    self.world.own_placed.contains(&t)
                        && only_own_dry(
                            &self.world,
                            &lease.boxes,
                            &lease.skipped,
                            &self.world.own_placed,
                        )
                });
            let since = if only_own {
                lease.own_since.unwrap_or(self.tick_num)
            } else {
                self.tick_num
            };
            // (three minutes of that: what is left in the section, and done. The server's audit opens others again)
            let long = self.tick_num > since + 3600;
            let nearest = target;
            let target = target.filter(|t| {
                // (not the one it was sent to from its footing, below: the two took turns, and two bots stood still for good)
                // (nor away from a dig that has begun: its pillar and a block above it took turns every tick for three minutes)
                !only_own
                    || long
                    || self.reach_goal == Some(*t)
                    || self.pending_break.as_ref().is_some_and(|p| p.pos == *t)
            });
            // the section is clear: take down this bot's own pillars and steps nearby, top first
            // (not while it fetches the drops: a drop on one side and a pillar on the other took turns every tick, and the
            // bot paced on one spot until the job timed out)
            let collecting = lease.collect.since > 0 && !lease.collect.done;
            let mut own_next = None;
            let target = if target.is_none() && loaded && !long && !collecting {
                let feet = self.pose.block_pos();
                let cave = |c: &(i32, i32, i32)| {
                    lease.tunnel.as_ref().is_some_and(|t| {
                        t.in_a_cave(&self.world, *c) || !t.in_range(&lease.boxes, *c)
                    })
                };
                // (the one under way stays it: the way to a block 24 off led out of the pit, past the 24, another one came
                // first from there, and the bot turned round every few steps until the job timed out)
                let kept = self.own_target.filter(|c| {
                    self.world.own_placed.contains(c)
                        && !lease.skipped.contains(c)
                        && self.world.is_solid(c.0, c.1, c.2)
                        && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
                        && (c.0 - feet.0).abs().max((c.2 - feet.2).abs()) <= 64
                        && !cave(c)
                });
                let top = kept.or_else(|| self.world.own_placed
                    .iter()
                    .filter(|c| {
                        !lease.skipped.contains(c)
                            && self.world.is_solid(c.0, c.1, c.2)
                            && !cave(c)
                            && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
                            // (steps it left in a cave far below stay, but none in the pit the job digs)
                            && (c.1 >= feet.1 - 8 || self.dry.in_area(**c))
                            && (c.0 - feet.0).abs() <= 24
                            && (c.2 - feet.2).abs() <= 24
                            && !self.lock_boxes.iter().any(|l| l.protects(&self.work_world, c.0, c.2))
                    })
                    // (those near it first: highest first everywhere, one went to and fro between two heaps 15 apart, over new
                    // blocks each time: S1 End Portal)
                    .max_by_key(|c| {
                        let d = (c.0 - feet.0).abs() + (c.2 - feet.2).abs();
                        (d <= 6, c.1, std::cmp::Reverse(d), *c)
                    })
                    .copied());
                own_next = top;
                top.or(nearest)
            } else {
                target.or(nearest)
            };
            // (a section with nothing left is done from afar: 9 in 10 of the trench's sections are)
            // (its own blocks outside the section are work wherever they are: on the way to them it stood on the last one
            // for minutes, as travel never digs)
            let far = far && target.is_some_and(|t| in_any_box(&lease.boxes, t.0, t.1, t.2));
            let loaded = loaded && !(far && target.is_some());
            (
                loaded,
                center,
                lease.kind.clone(),
                target,
                far && target.is_some(),
                only_own.then_some(since),
                own_next,
            )
        };
        let l = self.active_lease.as_mut().unwrap();
        l.travelling = travelling;
        l.own_since = own_since;
        // (the same one while it is there: at the rim the nearest block was one or another with every step, each change began
        // the count of time with no way anew, and four bots in a row paced above the section, never on their way down)
        let next_target = match (travelling, next_target) {
            (true, Some(t)) => {
                let kept = l.heading.filter(|h| {
                    // (its own pillars beside the section too: they are looked for up to 24 off, and with each step one came into
                    // that and went out of it again, for four minutes)
                    let ours =
                        in_any_box(&l.boxes, h.0, h.1, h.2) || self.world.own_placed.contains(h);
                    ours && self.world.is_solid(h.0, h.1, h.2) && !l.skipped.contains(h)
                });
                l.heading = kept.or(Some(t));
                l.heading
            }
            (_, t) => {
                l.heading = None;
                t
            }
        };
        self.own_target = own_next;
        // a far section with work: travel to its next block, not the box top's centre (in the open trench
        // that is a cell in the air, no path ends there, and a 4-bot trench bot wandered 35 off for minutes)
        let center = match (travelling, next_target) {
            (true, Some(t)) => (t.0, t.1, t.2),
            _ => center,
        };
        // from far off over ground, a section that is not loaded yet too: aimed at one 40 down, the way led through the caves
        // between the base and it (S1 End Portal, a dozen bots)
        let far_off =
            (f64::from(center.0) - self.pose.xyz[0]).hypot(f64::from(center.2) - self.pose.xyz[2]);
        // (and at one place all the way: 100 off the section came into sight and went out of it again every few steps, its next
        // block one way and its middle the other, and a bot ran to and fro there for minutes)
        // (near it stays near until it is well away: the way down to a section at the bottom of the pit led two steps back, over
        // the 64 again, and three bots went to and fro there for 3 minutes each. S1 End Portal)
        let l = self.active_lease.as_mut().unwrap();
        let far_off = still_far(far_off, l.near);
        l.near = !far_off;
        l.aim = if far_off {
            l.aim.or(Some((center.0, center.2)))
        } else {
            None
        };
        let center = match l.aim {
            Some((x, z)) => (
                x,
                over_ground(&self.world, self.pose.block_pos(), (x, center.1, z)),
                z,
            ),
            None => center,
        };

        if !loaded {
            return self.step_travel(tx_wire, center).await;
        }

        let Some(target) = next_target else {
            if self.tick_num < self.settle_until_tick
                || !self.active_lease.as_ref().unwrap().spared.is_empty()
            {
                return Ok(());
            }
            // Dry blocks are all mined. Fluid in the boxes (a lava pool in the trench) and the blocks beside
            // it are left: fill every fluid cell in the boxes, and every fluid cell beside them, with a
            // block. The fills are dry blocks then, and the pick above mines them with the rest.
            if kind == "CLEAR_AREA" && self.step_lease_plug(tx_wire, false).await? {
                return Ok(());
            }
            if self.tunnel_torches(tx_wire).await? {
                return Ok(());
            }
            if self.tunnel_in(tx_wire).await? {
                return Ok(());
            }
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            // taken over from a bot that died: all dug, seen from a hundred blocks off, and its drops (and all it carried)
            // lay out of sight. There once before the section is reported
            let pickup = self.base.as_ref().is_some_and(|b| b.1.pickup);
            let me = self.pose.block_pos();
            if let Some(l) = self.active_lease.as_mut().filter(|l| {
                pickup
                    && l.kind == "CLEAR_AREA"
                    && l.tunnel.is_none()
                    && l.lease_epoch > 1
                    && !l.collect.visited
            }) {
                l.collect.visited = true;
                if let Some(b) = l.boxes.first().filter(|_| l.collect.back.is_none()) {
                    let mid = ((b.x + b.east) / 2, b.y, (b.z + b.south) / 2);
                    if (me.0 - mid.0).abs() + (me.2 - mid.2).abs() > 16 {
                        l.collect.back = Some((mid, 0));
                    }
                }
            }
            // back from the chests to where the drops lie
            if let Some((at, until)) = self.active_lease.as_ref().and_then(|l| l.collect.back) {
                let p = self.pose.block_pos();
                let near = (p.0 - at.0).abs() + (p.2 - at.2).abs() <= 8 && (p.1 - at.1).abs() <= 6;
                let now = self.tick_num;
                if let Some(l) = &mut self.active_lease {
                    l.collect.back = match until {
                        _ if near => None,
                        0 => Some((at, now + 1200)),
                        u if now > u => None,
                        u => Some((at, u)),
                    };
                    if l.collect.back.is_some() {
                        l.progress_tick = now;
                    }
                }
                if !near && (until == 0 || now <= until) {
                    self.act = Some("collect");
                    return self.step_travel(tx_wire, at).await;
                }
            }
            if self.step_collect() {
                return Ok(());
            }
            self.hand_on_own_blocks();
            let lease = self.active_lease.take().unwrap();
            {
                let mut own = std::mem::take(&mut self.world.own_placed);
                own.retain(|c| self.world.is_solid(c.0, c.1, c.2));
                self.world.own_placed = own;
            }
            // own pillar blocks given up on outside the section do not hold the section back
            let left = lease
                .skipped
                .iter()
                // (nor does ore beside a branch that turned out to be out of reach)
                .filter(|c| {
                    in_any_box(
                        lease
                            .tunnel
                            .as_ref()
                            .and_then(|t| t.mine.as_ref())
                            .map_or(&lease.boxes, |m| &m.own),
                        c.0,
                        c.1,
                        c.2,
                    )
                })
                .count();
            let (outcome, reason) = if left == 0 {
                let dark = lease.tunnel.as_ref().map_or(0, |t| t.no_torch);
                let holes = lease.tunnel.as_ref().map_or(0, |t| t.no_blocks);
                if holes > 0 {
                    (
                        "DEFERRED".to_owned(),
                        format!("no blocks to close holes with: {holes} open"),
                    )
                } else if dark > 0 {
                    // (for a bot that has some)
                    ("DEFERRED".to_owned(), format!("no torches: {dark} missing"))
                } else {
                    ("DONE".to_owned(), "cleared".to_owned())
                }
            } else {
                (
                    "DEFERRED".to_owned(),
                    format!("{left} unbreakable block(s)"),
                )
            };
            self.report_lease(tx_wire, lease, outcome, reason).await?;
            return Ok(());
        };

        if kind == "CLEAR_AREA" && self.step_on_work_way(tx_wire).await? {
            // (the way is no time held up)
            let now = self.tick_num;
            self.active_lease.as_mut().unwrap().held_skip_tick = now;
            return Ok(());
        }
        // on its way to water left hanging over the pit: the bridge and the pillar it builds to get there stay until the
        // water is plugged (it mined each of these blocks at once and placed it again, for the whole minute)
        if kind == "CLEAR_AREA"
            && self.world.own_placed.contains(&target)
            && self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.plug_chase.is_some())
        {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            if self.step_lease_plug(tx_wire, false).await? {
                return Ok(());
            }
        }
        // on its own pillar, or on its way down with one: the block it stands on, none further down. (It dug the pillar away
        // under that one, had to put a block back to get down, dug that in the same tick and put it back, 160 times in ten
        // seconds: S1 Airport)
        let feet = self.pose.block_pos();
        let under = (feet.0, feet.1 - 1, feet.2);
        let rides = self.world.own_placed.contains(&under)
            && self.world.is_solid(under.0, under.1, under.2)
            || self.lowering() == Some(under);
        let target = if kind == "CLEAR_AREA"
            && rides
            && (target.0, target.2) == (under.0, under.2)
            && target.1 < under.1
        {
            under
        } else {
            target
        };
        // (5 minutes with nothing dug: on to where the section is handed back)
        let quiet = self
            .active_lease
            .as_ref()
            .is_some_and(|l| self.tick_num > l.started_tick.max(l.progress_tick) + 6000);
        let pit = kind == "CLEAR_AREA"
            && self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.tunnel.is_none());
        if pit && !self.stepper.in_water && !quiet {
            let me = self.pose.xyz;
            if would_fall(&self.world, me, target, NO_HARM) {
                // its own step or pillar, or the last of an island: what else is in reach first, then down with it, a block
                // under it each time. (Six bots dug the block under their feet and fell up to 34 deep; one that went to dig
                // it from elsewhere went to and fro between the last two blocks for two hours: S1 Airport)
                if self.pending_break.as_ref().is_some_and(|p| p.pos == target) {
                    self.pending_break = None;
                    self.maybe_abort_break(tx_wire, target).await?;
                }
                if !self.stepper.on_ground {
                    return Ok(());
                }
                if let Some(c) = self.other_in_reach(target) {
                    self.reach_goal = Some(c);
                    return Ok(());
                }
                if self.step_lower(tx_wire, target).await? {
                    return Ok(());
                }
                if would_fall(&self.world, me, target, self.health) {
                    self.spare(target);
                    return Ok(());
                }
            }
            if self.stepper.on_ground
                && self
                    .pending_places
                    .iter()
                    .any(|p| p.target == (target.0, target.1 - 1, target.2))
                && dug_from_under(&self.world, me, target, false)
            {
                // (the block it is to land on: when the server has taken it)
                return Ok(());
            }
            if dug_from_under(&self.world, me, target, self.stepper.on_ground)
                && self.tick_num >= self.pillar_jump_until
            {
                // (down its pillar: the next block when it has landed on it, or the falls add up)
                return Ok(());
            }
            if self.drops_a_bot(target) {
                self.spare(target);
                return Ok(());
            }
        }
        // the water beside the section is closed in passing, while the wall is in reach: once the section was dug the bot
        // stood 10 under it
        if pit
            && self.pending_break.is_none()
            && self.stepper.on_ground
            && self.inv.has_placeable_block(None)
        {
            let closing = self
                .active_lease
                .as_ref()
                .is_some_and(|l| l.plug_chase.is_some());
            if (closing || self.tick_num % 10 == 0) && self.step_lease_plug(tx_wire, true).await? {
                return Ok(());
            }
        }

        // swimming with the target out of reach: plug the water in reach first, a floor to stand and pillar
        // on (16-bot trench: bots in a water pit under the floor carved at its walls for 10+ minutes; the
        // plug came only once no dry block was left, and the dry ones were out of reach from the water)
        let feet = self.pose.block_pos();
        // (floating at the surface the feet cell is air over the water: in_water is not set)
        let swimming = self.stepper.in_water
            || (!self.stepper.on_ground
                && (self.world.is_fluid(feet.0, feet.1, feet.2)
                    || self.world.is_fluid(feet.0, feet.1 - 1, feet.2)));
        // out of a pool beside the job and onto dry ground: the bot that had plugged its sources stayed in what was left
        // of it and dug the job from there, afloat, for 150 s
        if kind == "CLEAR_AREA" && swimming && self.go_ashore(feet) {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            return Ok(());
        }
        if (kind == "CLEAR_AREA" || kind == "CLEAR_TREES")
            && swimming
            && self.pending_break.is_none()
        {
            let eye = (self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]);
            if dist_to_block(eye.0, eye.1, eye.2, target.0, target.1, target.2) > 4.5
                && self.inv.has_placeable_block(None)
            {
                // (a tree job leaves the ponds in its boxes alone but for the block it stands on)
                if kind == "CLEAR_AREA" && self.step_lease_plug(tx_wire, true).await? {
                    return Ok(());
                }
                // out of the water to dry ground by the target
                if kind == "CLEAR_AREA" && self.step_work_way(tx_wire, target).await? {
                    return Ok(());
                }
                // a pit under the job (water at y62, the boxes from 69): no plug cell; a block in the water
                // at the feet or beside them, toward the target, to stand on and pillar from
                if target.1 > feet.1 + 1
                    && self.tick_num >= self.place_cooldown_until
                    && self.tick_num >= self.water_step_off_until
                {
                    // its own cell only with room to jump over the block
                    let can_jump = !self.world.is_solid(feet.0, feet.1 + 2, feet.2);
                    let mut best: Option<(i32, (i32, i32, i32))> = None;
                    for dy in [-1, 0] {
                        for dz in -1..=1 {
                            for dx in -1..=1 {
                                let c = (feet.0 + dx, feet.1 + dy, feet.2 + dz);
                                if !self.world.is_fluid(c.0, c.1, c.2)
                                    || (!can_jump && dy == 0 && dx == 0 && dz == 0)
                                    || self.world.is_solid(c.0, c.1 + 1, c.2)
                                    || self.world.find_place_support(c.0, c.1, c.2).is_none()
                                {
                                    continue;
                                }
                                let d =
                                    (target.0 - c.0).abs() + (target.2 - c.2).abs() + (dy + 1) * 2;
                                if best.is_none_or(|b| d < b.0) {
                                    best = Some((d, c));
                                }
                            }
                        }
                    }
                    if let Some((_, c)) = best {
                        let r = self.try_place_block(tx_wire, c, None).await?;
                        if matches!(r, PlaceOutcome::Placed) || self.water_step_tries.0 != c {
                            self.water_step_tries = (c, 0);
                        } else {
                            self.water_step_tries.1 += 1;
                            if self.water_step_tries.1 >= 60 {
                                self.water_step_tries.1 = 0;
                                self.water_step_off_until = self.tick_num + 200;
                            }
                        }
                        if self.tick_num % 20 == 0 || matches!(r, PlaceOutcome::Placed) {
                            crate::ledger::emit(
                                json!({"event":"water_step","worker":self.name,"cell":[c.0,c.1,c.2],"result":format!("{r:?}"),
                                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                            );
                        }
                        if matches!(r, PlaceOutcome::Placed) {
                            // stand on it: walk onto the new block
                            self.stepper.set_path(vec![(c.0, c.1 + 1, c.2)]);
                            self.path_target = None;
                            return Ok(());
                        }
                        if matches!(r, PlaceOutcome::NeedJumpWait | PlaceOutcome::Cooldown) {
                            return Ok(());
                        }
                    }
                }
            }
        }

        // (trees too: three tree sections of 11,200 were held for good by bots floating under a log 6 up)
        if kind == "CLEAR_AREA" || kind == "CLEAR_TREES" {
            if !matches!(self.target_since, Some((t, _)) if t == target) {
                // the last target is gone: a block of the section was mined (not one the bot placed: a
                // bot in a pocket pillared, mined its pillar block and pillared again, and each of those
                // counted, so the skip never came; 64-bot run, 5+ min on oak leaves 6 up)
                if let Some((t, _)) = self.target_since {
                    if !self.world.is_solid(t.0, t.1, t.2) && !self.world.own_placed.contains(&t) {
                        let now = self.tick_num;
                        if let Some(l) = &mut self.active_lease {
                            l.progress_tick = now;
                        }
                    }
                }
                self.target_since = Some((target, self.tick_num));
            }
            // 5 minutes with no block of the section mined: hand it back for another bot (a 64-bot trench bot
            // held its section the whole run from a water shaft 12 under the floor, skipping a block a minute)
            let quiet = {
                let l = self.active_lease.as_ref().unwrap();
                l.started_tick.max(l.progress_tick)
            };
            if self.tick_num > quiet + 6000 {
                crate::ledger::emit(
                    json!({"event":"lease_unreached","worker":self.name,"why":"no progress",
                        "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]]}),
                );
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                self.hand_on_own_blocks();
                let lease = self.active_lease.take().unwrap();
                self.chase = None;
                self.report_lease(
                    tx_wire,
                    lease,
                    "DEFERRED".to_owned(),
                    "could not reach the chunk: no block mined in 5 minutes".to_owned(),
                )
                .await?;
                return Ok(());
            }
            // a minute with no block mined in the section: whatever holds it (a break that never lands, a
            // chase that never stalls out, two targets taking turns, a reach walk back and forth between
            // two cells), skip the target and leave it to the DEFERRED report and the server's audit
            let since = {
                let l = self.active_lease.as_ref().unwrap();
                l.started_tick.max(l.held_skip_tick).max(l.progress_tick)
            };
            if self.tick_num > since + 1200 {
                if let Some(l) = &mut self.active_lease {
                    l.held_skip_tick = self.tick_num;
                }
                self.log_skip(target, "held 60 s");
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                if let Some(lease) = &mut self.active_lease {
                    lease.skipped.insert(target);
                }
                self.target_since = None;
                self.chase = None;
                return Ok(());
            }
            // a path the bot does not move along (in a pit, the next waypoint a step it cannot take) and no
            // break under way: 10 s without a block of movement drops the path and runs the fallbacks
            // (4-bot trench: a bot stood 190 s in a stone pit with a path, replanning every target)
            let p = self.pose.xyz;
            let m = self.moved_at.0;
            // net movement: shuffling between two cells 2 apart (a path it cannot follow) is no progress
            if ((p[0] - m[0]).powi(2) + (p[1] - m[1]).powi(2) + (p[2] - m[2]).powi(2)).sqrt() >= 2.5
            {
                self.moved_at = (p, self.tick_num);
            } else if self.pending_break.is_none()
                && self.tick_num > self.moved_at.1 + 200
                && self.tick_num > self.last_dig_tick + 200
                && self.tick_num >= self.pillar_jump_until + 20
            {
                crate::ledger::emit(
                    json!({"event":"no_move","worker":self.name,"target":[target.0,target.1,target.2],
                        "pos":[p[0],p[1],p[2]],"has_path":self.stepper.has_path()}),
                );
                self.moved_at = (p, self.tick_num);
                self.stepper.clear_path();
                self.path_target = None;
                self.reach_walk_until = 0;
                self.reach_search_after = self.tick_num + 100;
                self.unstick_toward(tx_wire, [target.0, target.1 - 1, target.2], true, false)
                    .await?;
                return Ok(());
            }
        }
        if kind == "CLEAR_AREA" {
            if self.step_reach_walk(target) {
                return Ok(());
            }
            if let Some((cx, cz, t)) = self.reach_pillar {
                let feet = self.pose.block_pos();
                let eye = (self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]);
                let in_reach =
                    dist_to_block(eye.0, eye.1, eye.2, target.0, target.1, target.2) <= 4.3;
                if t != target
                    || in_reach
                    || !self.world.is_solid(t.0, t.1, t.2)
                    || !self.inv.has_placeable_block(None)
                {
                    self.reach_pillar = None;
                } else if feet.0 == cx && feet.2 == cz && !self.stepper.has_path() {
                    if self.stepper.on_ground && feet.1 > self.reach_pillar_rise.0 {
                        if self.reach_pillar_rise.0 != i32::MIN {
                            if let Some(l) = self.active_lease.as_mut() {
                                // every block up is progress for the 60 s skip
                                l.progress_tick = self.tick_num;
                            }
                        }
                        self.reach_pillar_rise = (feet.1, self.tick_num);
                    }
                    if self.tick_num > self.reach_pillar_rise.1 + 200 {
                        // 10 s without a block up (another bot in the cell, no support): the chase decides
                        self.reach_pillar = None;
                    } else {
                        self.chase = None;
                        self.unstick_toward(
                            tx_wire,
                            [target.0, target.1 - 1, target.2],
                            true,
                            false,
                        )
                        .await?;
                        return Ok(());
                    }
                }
            }
            if std::mem::take(&mut self.reach_on_own_pillar) {
                // on top of its own pillar with nothing in reach from there or from anywhere it can walk to
                // (a pillar top 5 over the floor drops further than a path step): ride the pillar down, and
                // the search from the floor finds a pillar spot by the wall (two 16-bot trench bots stood on
                // their pillars 5 from the wall for 10+ minutes, skipping a block a minute)
                let feet = self.pose.block_pos();
                let r = self
                    .drive_break(tx_wire, (feet.0, feet.1 - 1, feet.2))
                    .await?;
                if r != DigResult::Breaking {
                    // one try a block: the column ends at the first block that is not a pillar block
                    self.pillar_cells.remove(&(feet.0, feet.1 - 1, feet.2));
                }
                if r == DigResult::Breaking {
                    self.reach_on_own_pillar = true;
                    return Ok(());
                }
                crate::ledger::emit(
                    json!({"event":"pillar_down","worker":self.name,"pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                        "result":format!("{r:?}")}),
                );
            }
        }

        if self.tick_num % 100 == 0 {
            let feet = self.pose.block_pos();
            let below = self.world.block_name(feet.0, feet.1 - 1, feet.2);
            let (key, skipped) = self.active_lease.as_ref().map_or((String::new(), 0), |l| {
                (l.chunk_key.clone(), l.skipped.len())
            });
            crate::ledger::emit(
                json!({"event":"lease_work","worker":self.name,"key":key,"target":[target.0,target.1,target.2],
                    "block":self.world.block_name(target.0,target.1,target.2),
                    "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"has_path":self.stepper.has_path(),
                    "pending_break":self.pending_break.as_ref().map(|p| [p.pos.0,p.pos.1,p.pos.2]),
                    "skipped":skipped,"chase":self.chase.map(|c| self.tick_num.saturating_sub(c.2)),
                    "ground":self.stepper.on_ground,"teleports":self.teleports,
                    "path_target":self.path_target.map(|t| [t.0,t.1,t.2]),
                    "next":self.stepper.waypoints.iter().take(3).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                    "below":below}),
            );
        }
        // in a strip mine nothing is dug that the bot does not see
        if self.pending_break.as_ref().is_none_or(|p| p.pos != target) && self.mine_unseen(target) {
            self.active_lease.as_mut().unwrap().skipped.insert(target);
            return Ok(());
        }
        match self.drive_break(tx_wire, target).await? {
            DigResult::Breaking => self.last_dig_tick = self.tick_num,
            DigResult::Done => {
                self.last_dig_tick = self.tick_num;
                if let Some(l) = &mut self.active_lease {
                    l.progress_tick = self.tick_num;
                }
            }
            // a kept pillar target that turned wet: pick again
            DigResult::Wet => self.chase = None,
            DigResult::Unbreakable => {
                if let Some(lease) = &mut self.active_lease {
                    lease.skipped.insert(target);
                }
            }
            DigResult::OutOfReach => {
                // no closer for 3 s: down the wall, up it or through what is left standing
                let held = self
                    .chase
                    .is_some_and(|c| c.0 == target && self.tick_num > c.2 + 60);
                if kind == "CLEAR_AREA" && self.step_off_work_island(tx_wire).await? {
                    return Ok(());
                }
                if held
                    && kind == "CLEAR_AREA"
                    && self.stepper.on_ground
                    && self.step_work_way(tx_wire, target).await?
                {
                    return Ok(());
                }
                if self.chase_out_of_reach(tx_wire, target).await? {
                    self.log_skip(target, "out of reach");
                    // (what is in reach meanwhile: one bot gave up block after block on top of a section, 22 s each,
                    // with 1400 to dig beside it)
                    self.layers_off_until = self.tick_num + 600;
                    if let Some(lease) = &mut self.active_lease {
                        lease.skipped.insert(target);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::still_far;

    #[test]
    fn a_section_that_is_near_stays_near_a_few_steps_back() {
        assert!(still_far(64.5, false) && !still_far(63.5, false));
        assert!(!still_far(64.5, true) && still_far(97.0, true));
    }
}
