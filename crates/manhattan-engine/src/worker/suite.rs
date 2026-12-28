//! The test suite's cases, step by step (tests/suite).

use super::*;

impl WorkerState {
    pub(super) async fn handle_suite_message(
        &mut self,
        tx_wire: &mut WireWriter,
        raw: &str,
    ) -> Result<()> {
        let msg: Value = serde_json::from_str(raw)?;
        match msg["type"].as_str().unwrap_or("") {
            "suite_run" => {
                let case_id = msg["caseId"]
                    .as_str()
                    .context("suite_run missing caseId")?
                    .to_owned();
                let steps: Vec<SuiteStep> = serde_json::from_value(msg["steps"].clone())
                    .context("invalid suite_run steps")?;
                let monitors: SuiteMonitors = if msg["monitors"].is_object() {
                    serde_json::from_value(msg["monitors"].clone()).unwrap_or_default()
                } else {
                    SuiteMonitors::default()
                };
                self.active_lease = None;
                self.base = None;
                self.world.work_boxes = None;
                self.world.kept_boxes.clear();
                self.world.kept_names.clear();
                self.world.basins.clear();
                self.world.built = None;
                self.pending_break = None;
                self.path_target = None;
                self.stepper.clear_path();
                self.stepper.swim_up = false;
                self.inv.open_container = None;
                // Keep the tracked entities: the case's setup spawned its items and mobs before this
                // message, and the server announces an entity only once (removals still arrive).
                self.air_supply = 300;
                self.dist_accum = 0.0;
                self.last_pos = Some(self.pose.xyz);
                self.suite_bot = true;
                self.active_suite = Some(ActiveSuiteRun {
                    case_id: case_id.clone(),
                    steps: steps.into_iter().collect(),
                    monitors,
                    skipped: HashSet::new(),
                    mine_target: None,
                    clear_empty_since: None,
                    clear_empty_game: 0,
                    clear_idle_since: None,
                    skip_retried: false,
                    plugged_fluids: HashSet::new(),
                    seal_rounds: 0,
                    wait_until_tick: 0,
                    step_started_tick: self.tick_num,
                    start_pos: self.pose.xyz,
                    blocks_moved: 0,
                    deaths: 0,
                    pillar_wait_until: 0,
                    last_pillar_y: None,
                    mined_positions: Vec::new(),
                    pickup_wait_until: 0,
                    pickup_target_started: 0,
                    ignored_items: HashSet::new(),
                    pickup_item: None,
                    tried_water: false,
                    goto_best: f64::MAX,
                    goto_best_tick: 0,
                    detour: false,
                    detours: 0,
                    detour_after: 0,
                    water_wait_until: 0,
                    eating_until_tick: 0,
                    eating_start_food: 20,
                    eating_cooldown_until: 0,
                    last_attack_tick: 0,
                    kiting_until_tick: 0,
                    defend_clear_ticks: 0,
                    chest_idx: 0,
                    chest_open_sent_tick: 0,
                    chest_click_cooldown_until: 0,
                    last_dump_slot: None,
                    no_blocks_since: None,
                    arrived: None,
                    inside_since: None,
                    pickup_items_left: None,
                    take_start_count: None,
                    dump_start_count: None,
                    scaffolds_placed: Vec::new(),
                });
                crate::ledger::emit(
                    json!({"event":"suite_run","worker":self.name,"caseId":case_id}),
                );
            }
            "suite_abort" => {
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx_wire, pb.pos).await?;
                }
                self.close_container_if_open(tx_wire).await?;
                self.active_suite = None;
                self.stepper.clear_path();
                self.stepper.swim_up = false;
                self.path_target = None;
                self.set_sneak(tx_wire, false).await?;
            }
            "suite_exit" => {
                crate::ledger::emit(
                    json!({"event":"probe_passed","worker":self.name,"fleet":true,"suite":true}),
                );
                self.done = true;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) async fn send_suite(&self, tx_wire: &mut WireWriter, msg: &Value) -> Result<()> {
        tx_wire
            .send(
                SB_CUSTOM_PAYLOAD,
                &[string(SUITE_CHANNEL), string(&msg.to_string())].concat(),
            )
            .await
    }

    pub(super) async fn step_suite(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let Some(front) = self
            .active_suite
            .as_ref()
            .and_then(|s| s.steps.front().cloned())
        else {
            self.finish_suite(tx_wire, true, "-").await?;
            return Ok(());
        };

        // 1. Drowning protection / escape interrupt.
        if self.drown_guard(tx_wire).await? {
            return Ok(());
        }
        let feet = self.pose.block_pos();

        // 2. Active eating loop.
        let (eating_until, eating_start_food, eating_cd, monitors) = {
            let s = self.active_suite.as_ref().unwrap();
            (
                s.eating_until_tick,
                s.eating_start_food,
                s.eating_cooldown_until,
                s.monitors.clone(),
            )
        };
        // the server ignored the use (the bot is not eating 8 ticks in; seen after a first bread under a strong
        // hunger effect, the bot then stood re-trying for the rest of the run): resend the held slot, try once
        // more, then leave eating for 30 s so the work goes on
        let not_started = eating_until > 0 && self.bite_refused(eating_start_food);
        if eating_until > 0 {
            let eating_until = self.bite_until(eating_until);
            if self.food > eating_start_food || self.tick_num >= eating_until || not_started {
                self.block_seq += 1;
                tx_wire
                    .send(
                        SB_PLAYER_ACTION,
                        &encode_player_action(
                            PlayerActionKind::ReleaseUseItem,
                            0,
                            0,
                            0,
                            Direction::Down,
                            self.block_seq,
                        ),
                    )
                    .await?;
                if not_started {
                    self.eat_fail = self.eat_fail.saturating_add(1);
                    self.held_slot = -1;
                } else if self.food > eating_start_food {
                    self.eat_fail = 0;
                }
                let cooldown = if self.eat_fail >= 2 { 600 } else { 4 };
                if self.eat_fail >= 2 {
                    self.eat_fail = 0;
                }
                if let Some(s) = &mut self.active_suite {
                    s.eating_until_tick = 0;
                    s.eating_cooldown_until = self.tick_num + cooldown;
                }
                if matches!(front, SuiteStep::Eat)
                    && (self.food > eating_start_food || self.food >= 20)
                {
                    // Fall through to finish Eat step below.
                } else {
                    return Ok(());
                }
            } else {
                return Ok(());
            }
        }

        // 3. Urgent self-defense against close hostiles (< 5.5 blocks), then food monitor, then ranged defend monitor.
        if !matches!(front, SuiteStep::Defend { .. }) {
            if let Some(r) = monitors.defend_radius {
                if let Some(mob) = self.entities.nearest_hostile(self.pose.xyz, r.min(5.5)) {
                    self.step_defend_mob(tx_wire, mob).await?;
                    return Ok(());
                }
            }
        }
        if let Some(eat_below) = monitors.eat_below {
            if self.food < eat_below
                && self.tick_num >= eating_cd
                && !matches!(
                    front,
                    SuiteStep::Eat | SuiteStep::Dump { .. } | SuiteStep::Take { .. }
                )
                && self.start_eating(tx_wire).await?
            {
                return Ok(());
            }
        }
        if !matches!(front, SuiteStep::Defend { .. }) {
            if let Some(r) = monitors.defend_radius {
                if let Some(mob) = self.entities.nearest_hostile(self.pose.xyz, r) {
                    self.step_defend_mob(tx_wire, mob).await?;
                    return Ok(());
                }
            }
        }

        if self.tick_num % 200 == 0 {
            let s = self.active_suite.as_ref().unwrap();
            let step_kind = match &front {
                SuiteStep::ClearArea { .. } => "clear_area",
                SuiteStep::FillWater { .. } => "fill_water",
                SuiteStep::MineBlocks { .. } => "mine_blocks",
                SuiteStep::ClearTrees { .. } => "clear_trees",
                SuiteStep::SchemBuild { .. } => "schem_build",
                SuiteStep::Dump { .. } => "dump",
                SuiteStep::Take { .. } => "take",
                SuiteStep::Eat => "eat",
                SuiteStep::Defend { .. } => "defend",
                SuiteStep::Goto { .. } => "goto",
                SuiteStep::ClimbColumn { .. } => "climb_column",
                SuiteStep::Pickup => "pickup",
                SuiteStep::Wait { .. } => "wait",
            };
            crate::ledger::emit(json!({
                "event": "suite_progress",
                "worker": self.name,
                "caseId": s.case_id,
                "remaining": s.steps.len(),
                "step": step_kind,
                "pos": [self.pose.xyz[0].round(), self.pose.xyz[1].round(), self.pose.xyz[2].round()],
                "food": self.food,
                "health": self.health,
                "air": self.air_supply,
                "has_path": self.stepper.has_path(),
                "pending_break": self.pending_break.is_some(),
            }));
        }

        let mut advance = false;
        let mut fail_reason: Option<String> = None;

        match front {
            SuiteStep::Eat => {
                if self.food >= 20 || self.inv.find_food(self.health).is_none() {
                    advance = true;
                } else {
                    let _ = self.start_eating(tx_wire).await?;
                }
            }
            SuiteStep::Defend { radius } => {
                if let Some(mob) = self.entities.nearest_hostile(self.pose.xyz, radius) {
                    if let Some(s) = &mut self.active_suite {
                        s.defend_clear_ticks = 0;
                    }
                    self.step_defend_mob(tx_wire, mob).await?;
                } else {
                    self.stepper.clear_path();
                    let clear_n = {
                        let s = self.active_suite.as_mut().unwrap();
                        s.defend_clear_ticks += 1;
                        s.defend_clear_ticks
                    };
                    if clear_n >= 6 {
                        advance = true;
                    }
                }
            }
            SuiteStep::Dump {
                chests,
                ignore_full,
            } => {
                let dump_start = {
                    let n = self.inv.count_dumpable();
                    *self
                        .active_suite
                        .as_mut()
                        .unwrap()
                        .dump_start_count
                        .get_or_insert(n)
                };
                if !self.inv.has_dumpable_player_items() {
                    self.close_container_if_open(tx_wire).await?;
                    advance = true;
                } else {
                    let cidx = self.active_suite.as_ref().unwrap().chest_idx;
                    if cidx >= chests.len() {
                        self.close_container_if_open(tx_wire).await?;
                        // like the client: chests that took some of it end the dump with a warning, a dump
                        // that fit nothing fails
                        if ignore_full || self.inv.count_dumpable() < dump_start {
                            advance = true;
                        } else {
                            fail_reason = Some("all dump chests are full".into());
                        }
                    } else if self.server_quiet() {
                        // no answer can come: not the chest's fault (a 4 s stall ended a dump as 'full')
                        let now = self.tick_num;
                        if let Some((_, since)) =
                            &mut self.active_suite.as_mut().unwrap().last_dump_slot
                        {
                            *since = now;
                        }
                    } else if self.ensure_chest_open(tx_wire, chests[cidx]).await? {
                        let cd = self
                            .active_suite
                            .as_ref()
                            .unwrap()
                            .chest_click_cooldown_until;
                        if self.tick_num >= cd {
                            if let Some((cid, sid, slot)) =
                                self.inv.find_dumpable_player_slot_in_container()
                            {
                                let stuck_same = {
                                    let s = self.active_suite.as_mut().unwrap();
                                    let since = match s.last_dump_slot {
                                        Some((prev_s, t)) if prev_s == slot => t,
                                        _ => self.tick_num,
                                    };
                                    s.last_dump_slot = Some((slot, since));
                                    // a click the server has not answered yet is no full chest: 15 ticks of lag
                                    // ended dumps with items left (dump_chest). Click again now and then.
                                    let first = since == self.tick_num;
                                    s.chest_click_cooldown_until =
                                        self.tick_num + if first { 3 } else { 10 };
                                    self.tick_num >= since + 100
                                };
                                if stuck_same {
                                    self.close_container_if_open(tx_wire).await?;
                                    if let Some(s) = &mut self.active_suite {
                                        s.chest_idx += 1;
                                        s.chest_open_sent_tick = 0;
                                        s.last_dump_slot = None;
                                    }
                                } else {
                                    tx_wire
                                        .send(
                                            SB_CONTAINER_CLICK,
                                            &encode_container_quick_move(cid as i32, sid, slot),
                                        )
                                        .await?;
                                }
                            } else {
                                self.close_container_if_open(tx_wire).await?;
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_idx += 1;
                                    s.chest_open_sent_tick = 0;
                                    s.last_dump_slot = None;
                                }
                            }
                        }
                    }
                }
            }
            SuiteStep::Take {
                chests,
                item,
                amount,
                upto,
            } => {
                let start_c = {
                    let s = self.active_suite.as_mut().unwrap();
                    *s.take_start_count
                        .get_or_insert_with(|| self.inv.count_item_named(&item))
                };
                let got = self.inv.count_item_named(&item).saturating_sub(start_c);
                if got >= amount {
                    self.take_click = None;
                    self.close_container_if_open(tx_wire).await?;
                    advance = true;
                } else {
                    let cidx = self.active_suite.as_ref().unwrap().chest_idx;
                    if cidx >= chests.len() {
                        self.close_container_if_open(tx_wire).await?;
                        if upto {
                            advance = true;
                        } else {
                            fail_reason = Some(format!("needed {amount} {item}, got {got}"));
                        }
                    } else if self.ensure_chest_open(tx_wire, chests[cidx]).await? {
                        let cd = self
                            .active_suite
                            .as_ref()
                            .unwrap()
                            .chest_click_cooldown_until;
                        if self.tick_num >= cd {
                            if let Some((cid, sid, slot, _cnt)) =
                                self.inv.find_container_item(&item)
                            {
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_click_cooldown_until = self.tick_num + 3;
                                }
                                self.take_click = Some((got, self.tick_num));
                                tx_wire
                                    .send(
                                        SB_CONTAINER_CLICK,
                                        &encode_container_quick_move(cid as i32, sid, slot),
                                    )
                                    .await?;
                            } else if self
                                .take_click
                                .is_some_and(|(had, at)| got == had && self.tick_num < at + 200)
                            {
                                // the slot is empty and the items are not here yet: two messages of the server, and a tick
                                // between them ended the step with 'got 0' and 64 torches on their way
                            } else {
                                self.take_click = None;
                                self.close_container_if_open(tx_wire).await?;
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_idx += 1;
                                    s.chest_open_sent_tick = 0;
                                }
                            }
                        }
                    }
                }
            }
            SuiteStep::ClearTrees { boxes } => {
                let loaded = boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else if let Some(target) = pick_tree_log_target(
                    &self.world,
                    &boxes,
                    &self.active_suite.as_ref().unwrap().skipped,
                    &self.pose,
                    self.chase.map(|c| c.0),
                ) {
                    match self.drive_break(tx_wire, target).await? {
                        DigResult::Breaking | DigResult::Done => self.last_dig_tick = self.tick_num,
                        DigResult::Wet => {}
                        DigResult::Unbreakable => {
                            self.log_skip(target, "unbreakable");
                            self.active_suite.as_mut().unwrap().skipped.insert(target);
                        }
                        DigResult::OutOfReach => {
                            let feet_before = self.pose.block_pos();
                            if self.chase_out_of_reach(tx_wire, target).await? {
                                self.log_skip(target, "out of reach");
                                self.active_suite.as_mut().unwrap().skipped.insert(target);
                            }
                            // a block placed under the feet while chasing a high log is scaffolding: taken down
                            // when the trees are gone
                            let cell = (feet_before.0, feet_before.1, feet_before.2);
                            if self.world.is_solid(cell.0, cell.1, cell.2) {
                                let s = self.active_suite.as_mut().unwrap();
                                if !s.scaffolds_placed.contains(&cell) {
                                    s.scaffolds_placed.push(cell);
                                }
                            }
                        }
                    }
                } else if self.retry_skipped_once() {
                    // the logs given up on are tried once more, from where the bot is now
                } else {
                    // Tear down placed scaffolding top-down.
                    let next_scaf = {
                        let s = self.active_suite.as_ref().unwrap();
                        s.scaffolds_placed
                            .iter()
                            .copied()
                            .filter(|&(x, y, z)| self.world.is_solid(x, y, z))
                            .max_by_key(|&(x, y, z)| {
                                let d2 = ((x - feet.0).pow(2) + (z - feet.2).pow(2)) as i32;
                                (y, -d2)
                            })
                    };
                    if let Some(scaf) = next_scaf {
                        if let DigResult::OutOfReach = self.drive_break(tx_wire, scaf).await? {
                            self.walk_toward(scaf);
                        }
                    } else if self.tick_num >= self.settle_until_tick {
                        advance = true;
                    }
                }
            }
            SuiteStep::SchemBuild { blocks, fix_mode } => {
                let loaded = blocks.is_empty()
                    || blocks
                        .iter()
                        .all(|c| self.world.get_block(c.x, c.y, c.z).is_some());
                if !loaded {
                    if let Some(b0) = blocks.first() {
                        self.walk_toward((b0.x, b0.y, b0.z));
                    }
                } else {
                    let schem_set: HashSet<(i32, i32, i32)> =
                        blocks.iter().map(|c| (c.x, c.y, c.z)).collect();
                    let wrong_target = if fix_mode {
                        pick_schem_fix_target(&self.world, &blocks, &self.pose)
                    } else {
                        None
                    };
                    if let Some(wt) = wrong_target {
                        if let DigResult::OutOfReach = self.drive_break(tx_wire, wt).await? {
                            self.walk_toward(wt);
                        }
                    } else if let Some((cell, has_sup)) = pick_schem_place_target(
                        &self.world,
                        &blocks,
                        &self.inv,
                        &self.pose,
                        fix_mode,
                    ) {
                        let target = (cell.x, cell.y, cell.z);
                        if has_sup {
                            match self
                                .try_place_block_opts(tx_wire, target, Some(&cell.block), true)
                                .await?
                            {
                                PlaceOutcome::Placed => {
                                    self.settle_until_tick = self.tick_num + 1;
                                }
                                // on the finished roof over a gap in the wall, with no way down (combo_build stood
                                // there until the time ran out)
                                PlaceOutcome::TooFar if target.1 < feet.1 - 1 => {
                                    let _ = self.chase_out_of_reach(tx_wire, target).await?;
                                }
                                PlaceOutcome::TooFar => {
                                    let reached = self.walk_toward(target);
                                    let pcell = self.pillar_target_cell(feet.0, feet.2);
                                    if !reached && target.1 > pcell.1 + 3 {
                                        if !schem_set.contains(&pcell)
                                            && matches!(
                                                self.try_place_block(tx_wire, pcell, None).await?,
                                                PlaceOutcome::Placed
                                            )
                                        {
                                            self.active_suite
                                                .as_mut()
                                                .unwrap()
                                                .scaffolds_placed
                                                .push(pcell);
                                        }
                                    }
                                }
                                PlaceOutcome::NoSupport => {}
                                PlaceOutcome::NeedJumpWait => {
                                    if target.0 != feet.0 || target.2 != feet.2 {
                                        let step_away = (
                                            feet.0 + (feet.0 - target.0).signum(),
                                            feet.1,
                                            feet.2 + (feet.2 - target.2).signum(),
                                        );
                                        self.walk_toward_exact(nearest_standable(
                                            &self.world,
                                            step_away,
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        } else if let Some(scaf) =
                            pick_schem_scaffold_cell(&self.world, target, &schem_set)
                        {
                            match self.try_place_block(tx_wire, scaf, None).await? {
                                PlaceOutcome::Placed => {
                                    self.active_suite
                                        .as_mut()
                                        .unwrap()
                                        .scaffolds_placed
                                        .push(scaf);
                                    self.settle_until_tick = self.tick_num + 1;
                                }
                                PlaceOutcome::TooFar => {
                                    self.walk_toward(scaf);
                                }
                                _ => {}
                            }
                        } else {
                            let goal =
                                nearest_standable(&self.world, (target.0, target.1 - 1, target.2));
                            self.walk_toward_exact(goal);
                        }
                    } else {
                        // Clean up scaffolds that aren't part of the schematic.
                        let next_scaf = {
                            let s = self.active_suite.as_ref().unwrap();
                            s.scaffolds_placed
                                .iter()
                                .copied()
                                .filter(|&pos| not_as_planned(&self.world, &blocks, pos))
                                .max_by_key(|pos| pos.1)
                        };
                        if let Some(scaf) = next_scaf {
                            if schem_set.contains(&scaf)
                                && self.pending_break.as_ref().is_none_or(|pb| pb.pos != scaf)
                            {
                                let got = self
                                    .world
                                    .get_block(scaf.0, scaf.1, scaf.2)
                                    .map(|b| registry::block_info(b).name);
                                crate::ledger::emit(
                                    json!({"event":"wrong_block","worker":self.name,"target":scaf,"got":got,"pos":self.pose.xyz}),
                                );
                            }
                            if let DigResult::OutOfReach = self.drive_break(tx_wire, scaf).await? {
                                self.walk_toward(scaf);
                            }
                        } else if self.tick_num >= self.settle_until_tick
                            && self.pending_places.is_empty()
                        {
                            advance = true;
                        }
                    }
                }
            }
            SuiteStep::Wait { ticks } => {
                let s = self.active_suite.as_mut().unwrap();
                if s.wait_until_tick == 0 {
                    s.wait_until_tick = self.tick_num + ticks;
                } else if self.tick_num >= s.wait_until_tick {
                    advance = true;
                }
            }
            SuiteStep::ClimbColumn { x, z, target_y } => {
                let pos = self.pose.block_pos();
                let dx = (self.pose.xyz[0] - (f64::from(x) + 0.5)).abs();
                let dz = (self.pose.xyz[2] - (f64::from(z) + 0.5)).abs();
                if pos.1 >= target_y && (pos.0 - x).abs() <= 1 && (pos.2 - z).abs() <= 1 {
                    self.stepper.clear_path();
                    advance = true;
                } else if (pos.0 != x
                    || pos.2 != z
                    || (self.stepper.on_ground && (dx > 0.30 || dz > 0.30)))
                    && self.stepper.on_ground
                {
                    self.walk_toward_exact((x, pos.1, z));
                } else if self.tick_num >= self.active_suite.as_ref().unwrap().pillar_wait_until {
                    let cell = self.pillar_target_cell(x, z);
                    match self.try_place_block(tx_wire, cell, None).await? {
                        PlaceOutcome::Placed => {
                            if let Some(s) = &mut self.active_suite {
                                s.pillar_wait_until = self.tick_num + 3;
                            }
                        }
                        PlaceOutcome::NoBlocks => {
                            fail_reason = Some("out of blocks to pillar".into());
                        }
                        _ => {}
                    }
                }
            }
            SuiteStep::Goto {
                target,
                radius,
                ignore_y,
                allow_pillar,
                allow_bridge,
            } => {
                let dx = self.pose.xyz[0] - (f64::from(target[0]) + 0.5);
                let dz = self.pose.xyz[2] - (f64::from(target[2]) + 0.5);
                let dy = if ignore_y {
                    0.0
                } else {
                    self.pose.xyz[1] - f64::from(target[1])
                };
                let dist = (dx * dx + dy * dy + dz * dz).sqrt();
                // arrived only when standing (or swimming): at the top of a pillar jump the bot is within the
                // radius for a few ticks and falls back 2 below the target (nav_climb 'player 2.2 blocks
                // from target')
                let standing = self.sent_flags.map_or(false, |f| f.0) || self.stepper.in_water;
                if dist <= radius
                    && (ignore_y || ((self.pose.xyz[1] - f64::from(target[1])).abs() <= 1.2 && standing))
                    // (at the edge of the circle a knock or a step back from a mob ended it outside, terrain_nav: walk
                    // on into it as long as the path goes on, two seconds at most)
                    && !(dist > radius * 0.5
                        && self.stepper.has_path()
                        && self.active_suite.as_ref().unwrap().arrived.is_none()
                        && {
                            let now = self.tick_num;
                            now < *self.active_suite.as_mut().unwrap().inside_since.get_or_insert(now) + 40
                        })
                {
                    self.stepper.clear_path();
                    self.set_sneak(tx_wire, false).await?;
                    // arrived once the server has worked off the steps up to here: seconds behind, it still had the
                    // bot 5 blocks short. It answers a sequence number on its tick, after the moves sent before it.
                    let now = self.tick_num;
                    match self.active_suite.as_ref().unwrap().arrived {
                        Some((seq, since)) => advance = self.acked_seq >= seq || now > since + 600,
                        None => {
                            self.block_seq += 1;
                            let f = self.pose.block_pos();
                            tx_wire
                                .send(
                                    SB_PLAYER_ACTION,
                                    &encode_player_action(
                                        PlayerActionKind::AbortDestroyBlock,
                                        f.0,
                                        f.1,
                                        f.2,
                                        Direction::Down,
                                        self.block_seq,
                                    ),
                                )
                                .await?;
                            self.active_suite.as_mut().unwrap().arrived =
                                Some((self.block_seq, now));
                        }
                    }
                } else {
                    self.active_suite.as_mut().unwrap().arrived = None;
                    let goal = (target[0], target[1], target[2]);
                    let water_wait = self.active_suite.as_ref().map_or(0, |s| s.water_wait_until);
                    let stalled = {
                        let tick = self.tick_num;
                        let on_way = self.stepper.has_path();
                        let s = self.active_suite.as_mut().unwrap();
                        // (a way round leads away from the goal first)
                        s.detour &= on_way;
                        if s.detour {
                            s.goto_best_tick = tick;
                        }
                        if dist < s.goto_best - 0.5 || s.goto_best_tick == 0 {
                            s.goto_best = dist.min(s.goto_best);
                            s.goto_best_tick = tick;
                        }
                        // 10 s without getting closer: the fallbacks for 20 s, then a path from wherever they
                        // got to (once stalled it never planned again)
                        tick.saturating_sub(s.goto_best_tick) % 600 > 200
                    };
                    self.expire_fallback_path();
                    if stalled && self.stepper.has_path() && self.path_target.is_some() {
                        // following a path that leads nowhere (a waterfall, a ledge the server will not
                        // let us onto): drop it and use the fallbacks until we get closer. A path the
                        // fallbacks set (path_target None: a step up, into a carved cell) is walked out.
                        self.stepper.clear_path();
                    }
                    let reached = if stalled {
                        false
                    } else {
                        self.walk_to(goal, ignore_y)
                    };
                    if self.tick_num % 50 == 0 || self.trace {
                        let f = self.pose.block_pos();
                        let mut around = Vec::new();
                        for dy in -1..=2 {
                            let row: String = [
                                (-1, -1),
                                (0, -1),
                                (1, -1),
                                (-1, 0),
                                (0, 0),
                                (1, 0),
                                (-1, 1),
                                (0, 1),
                                (1, 1),
                            ]
                            .iter()
                            .map(|d| {
                                if self.world.is_solid(f.0 + d.0, f.1 + dy, f.2 + d.1) {
                                    '#'
                                } else {
                                    '.'
                                }
                            })
                            .collect();
                            around.push(row);
                        }
                        crate::ledger::emit(json!({"event":"goto_work","worker":self.name,
                                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"dist":dist,"stalled":stalled,
                                "on_ground":self.stepper.on_ground,"vy":self.stepper.vy,"teleports":self.teleports,
                                "path_target":self.path_target.map(|t| [t.0,t.1,t.2]),"reached":reached,
                                "next":self.stepper.waypoints.iter().take(4).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                                "below":self.world.block_name(f.0, f.1 - 1, f.2),"at":self.world.block_name(f.0, f.1, f.2),
                                "ahead":self.stepper.waypoints.front().map(|w| [self.world.block_name(w.0, w.1 - 1, w.2), self.world.block_name(w.0, w.1, w.2), self.world.block_name(w.0, w.1 + 1, w.2)]),
                                "around_dy-1..2_rows_z-1..1_cols_x-1..1":around}));
                    }
                    if !reached
                        && !self.stepper.has_path()
                        && self.tick_num >= water_wait
                        && (stalled
                            || ignore_y
                                && self.level_target(target)[1] < self.grounded_block_pos().1)
                        && self.find_detour(goal, ignore_y)
                    {
                        self.set_sneak(tx_wire, false).await?;
                    } else if !reached && !self.stepper.has_path() && self.tick_num >= water_wait {
                        let toward = if ignore_y {
                            self.level_target(target)
                        } else {
                            target
                        };
                        self.unstick_toward(tx_wire, toward, allow_pillar, allow_bridge)
                            .await?;
                    } else {
                        self.set_sneak(tx_wire, false).await?;
                    }
                }
            }
            SuiteStep::ClearArea {
                boxes,
                excluded,
                kept,
                seal,
            } => {
                if self.world.kept_boxes.is_empty() {
                    self.world.kept_boxes = kept;
                }
                let loaded = boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else {
                    let skipped = &self.active_suite.as_ref().unwrap().skipped;
                    // during a pillar jump keep the target the pillar is for: the jump moved the eye and the
                    // pick flipped between two rim blocks, each flip restarting the chase (clear_tall 10 high)
                    let pillar_for = self
                        .chase
                        .map(|c| c.0)
                        .filter(|t| {
                            let until = (self.pillar_jump_until + 20)
                                .max(self.pillar_next_until)
                                .max(self.bridge_step.map_or(0, |b| b.1));
                            self.tick_num < until && !skipped.contains(t)
                        })
                        .filter(|t| self.world.is_solid(t.0, t.1, t.2));
                    // a dig under way goes on: floating in water the bot's pick swapped between two blocks every tick, each
                    // swap began the dig anew, and neither was ever through (clear_wet, 10 minutes)
                    let under_way = self.pending_break.as_ref().filter(|pb| {
                        self.tick_num < pb.started_tick + pb.expected_ticks * 3 + 60
                            && self.world.is_solid(pb.pos.0, pb.pos.1, pb.pos.2)
                            && in_any_box(&boxes, pb.pos.0, pb.pos.1, pb.pos.2)
                            && !in_any_box(&excluded, pb.pos.0, pb.pos.1, pb.pos.2)
                            && !skipped.contains(&pb.pos)
                            && !self
                                .world
                                .touches_fluid_side_or_top(pb.pos.0, pb.pos.1, pb.pos.2)
                    });
                    let next_dry =
                        pillar_for
                            .or_else(|| under_way.map(|pb| pb.pos))
                            .or_else(|| {
                                pick_clear_target(
                                    &self.world,
                                    &boxes,
                                    &excluded,
                                    None,
                                    skipped,
                                    &self.pose,
                                    false,
                                    self.chase.map(|c| c.0),
                                    &|state| self.inv.held_is_best(state),
                                    self.tick_num >= self.layers_off_until,
                                )
                            });
                    if next_dry.is_some() {
                        let s = self.active_suite.as_mut().unwrap();
                        s.clear_empty_since = None;
                        s.clear_idle_since = None;
                    } else if !seal {
                        // whatever it waits for is not coming: say what it was and go on (nav_descend stood 6 minutes
                        // at the foot of the shaft it had dug)
                        let now = self.tick_num;
                        let since = *self
                            .active_suite
                            .as_mut()
                            .unwrap()
                            .clear_idle_since
                            .get_or_insert(now);
                        if now > since + 600 {
                            let falling: Vec<_> = self
                                .entities
                                .by_id
                                .iter()
                                .filter(|(_, e)| e.name == "falling_block")
                                .map(|(i, e)| (*i, e.xyz))
                                .collect();
                            crate::ledger::emit(
                                json!({"event":"clear_waits","worker":self.name,"pos":self.pose.xyz,"tick":now,
                                "settle":self.settle_until_tick,"acked_seq":self.acked_seq,"block_seq":self.block_seq,"falling":falling,
                                "gone_ahead":self.gone_ahead.iter().map(|g| json!([g.pos, g.seq, g.sent_tick, g.acked])).collect::<Vec<_>>(),
                                "places":self.pending_places.iter().map(|p| json!([p.target, p.seq, p.sent_tick, p.ahead_of])).collect::<Vec<_>>()}),
                            );
                            self.settle_until_tick = now;
                            self.gone_ahead.clear();
                            self.pending_places.clear();
                            self.entities.by_id.retain(|_, e| e.name != "falling_block");
                            self.active_suite.as_mut().unwrap().clear_idle_since = None;
                        }
                    }
                    if let Some(target) = next_dry {
                        let result = self.drive_break(tx_wire, target).await?;
                        if self.tick_num % 100 == 0 {
                            crate::ledger::emit(json!({"event":"clear_work","worker":self.name,
                                    "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                    "target":[target.0,target.1,target.2],"block":self.world.block_name(target.0,target.1,target.2),
                                    "result":format!("{result:?}"),"pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                                    "has_path":self.stepper.has_path(),"teleports":self.teleports,
                                    "chase":self.chase.map(|c| self.tick_num.saturating_sub(c.2)),
                                    "pb":self.pending_break.as_ref().map(|pb| json!({"pos":[pb.pos.0,pb.pos.1,pb.pos.2],
                                        "expected":pb.expected_ticks,"elapsed":self.tick_num.saturating_sub(pb.started_tick),
                                        "stop":pb.stop_sent,"retries":pb.retries})),
                                    "water":self.stepper.in_water,"ground":self.stepper.on_ground}));
                        }
                        match result {
                            DigResult::Breaking | DigResult::Done => {
                                self.last_dig_tick = self.tick_num
                            }
                            DigResult::Wet => {}
                            DigResult::Unbreakable => {
                                self.log_skip(target, "unbreakable");
                                self.active_suite.as_mut().unwrap().skipped.insert(target);
                            }
                            DigResult::OutOfReach => {
                                if self.chase_out_of_reach(tx_wire, target).await? {
                                    self.log_skip(target, "out of reach");
                                    self.layers_off_until = self.tick_num + 600;
                                    self.active_suite.as_mut().unwrap().skipped.insert(target);
                                }
                            }
                        }
                    } else if seal {
                        let plug_cell = pick_seal_plug_cell(
                            &self.world,
                            &boxes,
                            &excluded,
                            &self.active_suite.as_ref().unwrap().plugged_fluids,
                            &self.pose,
                        );
                        if let Some(cell) = plug_cell {
                            match self.try_place_block(tx_wire, cell, None).await? {
                                PlaceOutcome::Placed => {
                                    self.active_suite
                                        .as_mut()
                                        .unwrap()
                                        .plugged_fluids
                                        .insert(cell);
                                    self.settle_until_tick = self.tick_num + 4;
                                }
                                PlaceOutcome::TooFar => {
                                    self.walk_toward(cell);
                                }
                                PlaceOutcome::NoBlocks if self.fetch_drop_for_blocks() => {}
                                PlaceOutcome::NoSupport | PlaceOutcome::NoBlocks => {
                                    self.active_suite
                                        .as_mut()
                                        .unwrap()
                                        .plugged_fluids
                                        .insert(cell);
                                }
                                // swimming in the cell to plug: out of it, there is no jump to wait for (a bot stood
                                // 15 minutes in the pool it was to seal)
                                PlaceOutcome::NeedJumpWait if self.stepper.in_water => {
                                    let b = &boxes[0];
                                    self.walk_toward((
                                        (b.x + b.east) / 2,
                                        b.y,
                                        (b.z + b.south) / 2,
                                    ));
                                }
                                PlaceOutcome::Cooldown | PlaceOutcome::NeedJumpWait => {}
                            }
                        } else if self.tick_num >= self.settle_until_tick
                            && !self.entities.falling_block_near(self.pose.xyz, 48.0)
                            && {
                                // the same second look as below: this end is the one clear_area() takes. Lava near by
                                // takes 30 ticks a block, so the look is a longer one
                                let look = if lava_near(&self.world, &boxes) {
                                    100
                                } else {
                                    30
                                };
                                // (in the server's ticks: at 5 a second lava came in long after the bot's 100)
                                let (now, game) = (self.tick_num, self.game_time);
                                let s = self.active_suite.as_mut().unwrap();
                                if s.clear_empty_since.is_none() {
                                    s.clear_empty_game = game;
                                }
                                let since = *s.clear_empty_since.get_or_insert(now);
                                now >= since + look
                                    && (game >= s.clear_empty_game + look as i64
                                        || now >= since + 10 * look)
                            }
                            && !self.seal_again(&boxes, &excluded)
                            && !self.retry_skipped_once()
                        {
                            // Every reachable fluid cell beside the area is plugged: the blocks that were wet
                            // are dry now and the loop above mined them. A block still beside fluid could not
                            // be sealed (no block to seal with, no support): mining it would let the fluid in.
                            self.log_left_in_area(&boxes, &excluded);
                            advance = true;
                        }
                    } else if self.tick_num >= self.settle_until_tick
                        && !self.entities.falling_block_near(self.pose.xyz, 48.0)
                        && {
                            // look once more 30 ticks on: sand set falling by the last digs landed in the
                            // tunnel after the step ended (clear_tunnel, clear_falling: one sand block left)
                            let now = self.tick_num;
                            let s = self.active_suite.as_mut().unwrap();
                            let since = *s.clear_empty_since.get_or_insert(now);
                            now >= since + 30
                        }
                        && !self.retry_skipped_once()
                    {
                        // (sand still falling lands in the area after the step: clear_tunnel and
                        // clear_falling each left one sand block in full9)
                        if let Some(pb) = self.pending_break.take() {
                            self.maybe_abort_break(tx_wire, pb.pos).await?;
                        }
                        self.log_left_in_area(&boxes, &excluded);
                        advance = true;
                    }
                }
            }
            SuiteStep::FillWater {
                boxes,
                block,
                supply_chest,
            } => {
                let loaded = boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else if let Some(cell) =
                    pick_fill_fluid_cell(&self.world, &boxes, &self.pose, self.chase.map(|c| c.0))
                {
                    let outcome = self
                        .try_place_block(tx_wire, cell, block.as_deref())
                        .await?;
                    if self.tick_num % 100 == 0 {
                        let f = self.pose.block_pos();
                        let around: Vec<_> = [
                            (0, -1, 0),
                            (0, 0, 0),
                            (0, 1, 0),
                            (1, 0, 0),
                            (-1, 0, 0),
                            (0, 0, 1),
                            (0, 0, -1),
                            (1, -1, 0),
                            (-1, -1, 0),
                            (0, -1, 1),
                            (0, -1, -1),
                        ]
                        .iter()
                        .map(|d| {
                            format!(
                                "{},{},{}={}",
                                d.0,
                                d.1,
                                d.2,
                                self.world
                                    .block_name(f.0 + d.0, f.1 + d.1, f.2 + d.2)
                                    .unwrap_or("?")
                            )
                        })
                        .collect();
                        crate::ledger::emit(json!({"event":"fill_work","worker":self.name,
                                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                "cell":[cell.0,cell.1,cell.2],"outcome":format!("{outcome:?}"),
                                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                                "on_ground":self.stepper.on_ground,"in_water":self.stepper.in_water,"teleports":self.teleports,
                                "vy":self.stepper.vy,"wp_ticks":self.stepper.wp_ticks,"stuck":self.stepper.stuck_ticks,
                                "clear_next":self.stepper.waypoints.front().map(|w| movement::aabb_clear(&self.world,
                                    self.pose.xyz[0] + (f64::from(w.0) + 0.5 - self.pose.xyz[0]).clamp(-0.2, 0.2),
                                    self.pose.xyz[1],
                                    self.pose.xyz[2] + (f64::from(w.2) + 0.5 - self.pose.xyz[2]).clamp(-0.2, 0.2))),
                                "dist_acc":self.dist_accum,
                                "next":self.stepper.waypoints.iter().take(4).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                                "around":around}));
                    }
                    match outcome {
                        PlaceOutcome::Placed => {
                            self.settle_until_tick = self.tick_num + 2;
                            self.chase = None;
                            self.active_suite.as_mut().unwrap().no_blocks_since = None;
                        }
                        PlaceOutcome::TooFar => {
                            let d = ((f64::from(cell.0) + 0.5 - self.pose.xyz[0]).powi(2)
                                + (f64::from(cell.1) + 0.5 - self.pose.xyz[1]).powi(2)
                                + (f64::from(cell.2) + 0.5 - self.pose.xyz[2]).powi(2))
                            .sqrt();
                            if self.stall_ticks(cell, d) > 600 {
                                // no closer in 30 s: let the picker choose afresh
                                self.chase = None;
                                self.stepper.clear_path();
                            } else {
                                self.walk_toward(cell);
                            }
                        }
                        PlaceOutcome::NoBlocks => {
                            if let Some(cpos) = supply_chest {
                                let item =
                                    block.clone().unwrap_or_else(|| "cobblestone".to_owned());
                                if let Some(s) = &mut self.active_suite {
                                    s.chest_idx = 0;
                                    s.chest_open_sent_tick = 0;
                                    s.chest_click_cooldown_until = 0;
                                    s.take_start_count = None;
                                    s.steps.push_front(SuiteStep::Take {
                                        chests: vec![cpos],
                                        item,
                                        amount: 64,
                                        upto: true,
                                    });
                                }
                            } else {
                                // the last ones may come back: a slow server has not answered their placement
                                let now = self.tick_num;
                                let since = *self
                                    .active_suite
                                    .as_mut()
                                    .unwrap()
                                    .no_blocks_since
                                    .get_or_insert(now);
                                if now > since + 60 && !self.server_quiet() {
                                    fail_reason = Some("out of blocks for fill_water".into());
                                }
                            }
                        }
                        PlaceOutcome::Cooldown
                        | PlaceOutcome::NeedJumpWait
                        | PlaceOutcome::NoSupport => {}
                    }
                } else if self.tick_num >= self.settle_until_tick {
                    advance = true;
                }
            }
            SuiteStep::MineBlocks { boxes, names } => {
                // keep the target while it is there: two blockers in front of a hidden ore took turns
                // being the best (the bot shook between two spots), each turn restarted the chase's stall
                // count and the bot stood at the box's corner until the timeout (mine_ores)
                let kept = {
                    let s = self.active_suite.as_ref().unwrap();
                    s.mine_target.filter(|&t| {
                        !s.skipped.contains(&t)
                            && self.world.is_solid(t.0, t.1, t.2)
                            && is_exposed(&self.world, t.0, t.1, t.2)
                    })
                };
                // mine what is loaded first: a search box can be wider than the view distance
                let found = kept.or_else(|| {
                    pick_mine_target(
                        &self.world,
                        &boxes,
                        &names,
                        &self.active_suite.as_ref().unwrap().skipped,
                        &self.pose,
                        None, // (kept above)
                    )
                });
                self.active_suite.as_mut().unwrap().mine_target = found;
                let loaded = found.is_some() || boxes.iter().all(|b| self.world.is_box_loaded(b));
                if !loaded {
                    let b0 = boxes[0];
                    self.walk_toward(((b0.x + b0.east) / 2, b0.top + 1, (b0.z + b0.south) / 2));
                } else if let Some(target) = found {
                    let result = self.drive_break(tx_wire, target).await?;
                    if self.tick_num % 100 == 0 {
                        crate::ledger::emit(json!({"event":"mine_work","worker":self.name,
                                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                                "target":[target.0,target.1,target.2],"result":format!("{result:?}"),
                                "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],
                                "has_path":self.stepper.has_path(),"path_target":self.path_target.map(|p| [p.0,p.1,p.2]),
                                "chase":self.chase.map(|c| (self.tick_num.saturating_sub(c.2), [c.0.0,c.0.1,c.0.2]))}));
                    }
                    match result {
                        DigResult::Breaking => self.last_dig_tick = self.tick_num,
                        DigResult::Wet => {}
                        DigResult::Done => {
                            if let Some(s) = &mut self.active_suite {
                                if !s.mined_positions.contains(&target) {
                                    s.mined_positions.push(target);
                                }
                            }
                        }
                        DigResult::Unbreakable => {
                            self.log_skip(target, "unbreakable");
                            self.active_suite.as_mut().unwrap().skipped.insert(target);
                        }
                        DigResult::OutOfReach => {
                            if self.chase_out_of_reach(tx_wire, target).await? {
                                self.log_skip(target, "out of reach");
                                self.active_suite.as_mut().unwrap().skipped.insert(target);
                            }
                        }
                    }
                } else if self.tick_num >= self.settle_until_tick && !self.retry_skipped_once() {
                    advance = true;
                }
            }
            SuiteStep::Pickup => {
                if self.tick_num % 100 == 0 {
                    let items: Vec<_> = self
                        .entities
                        .by_id
                        .values()
                        .filter(|e| e.is_item)
                        .map(|e| [e.xyz[0], e.xyz[1], e.xyz[2]])
                        .take(8)
                        .collect();
                    let n_items = self.entities.by_id.values().filter(|e| e.is_item).count();
                    crate::ledger::emit(json!({"event":"pickup_work","worker":self.name,
                            "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone()),
                            "pos":[self.pose.xyz[0],self.pose.xyz[1],self.pose.xyz[2]],"items":n_items,"near":items,
                            "mined_left":self.active_suite.as_ref().map(|s| s.mined_positions.len()),
                            "has_path":self.stepper.has_path()}));
                }
                let last_pickup = {
                    let n = self.entities.by_id.values().filter(|e| e.is_item).count();
                    let now = self.tick_num;
                    let s = self.active_suite.as_mut().unwrap();
                    if s.pickup_items_left.is_none_or(|(left, _)| n != left) {
                        s.pickup_items_left = Some((n, now));
                    }
                    s.pickup_items_left.map_or(now, |(_, t)| t)
                };
                let nearest = {
                    let ignored = &self.active_suite.as_ref().unwrap().ignored_items;
                    // the drop it is on its way to stays the target, unless another lies right beside the way:
                    // two about as far off took turns with every step, and the bot stood between them until
                    // both despawned (mine_ores)
                    let going_to = self.active_suite.as_ref().unwrap().pickup_item;
                    let p = self.pose.xyz;
                    // 10 s without a pickup: only the drop it is on its way to, whatever lies beside the way. Two of
                    // those took turns too, each turn restarted the stall count, and the bot paced on one spot until
                    // the drops despawned (mine_ores/3d890639bf)
                    let beside = if self.tick_num > last_pickup + 200 {
                        0.0
                    } else {
                        2.5 * 2.5
                    };
                    self.entities
                        .by_id
                        .values()
                        .filter(|e| e.is_item && !ignored.contains(&e.id))
                        .map(|e| {
                            (
                                (e.xyz[0] - p[0]).powi(2)
                                    + (e.xyz[1] - p[1]).powi(2)
                                    + (e.xyz[2] - p[2]).powi(2),
                                e,
                            )
                        })
                        .filter(|(d2, _)| *d2 <= 28.0 * 28.0)
                        .min_by(|a, b| {
                            let rank = |(d2, e): &(f64, &crate::entities::TrackedEntity)| {
                                (*d2 > beside && going_to != Some(e.id), *d2)
                            };
                            rank(a)
                                .partial_cmp(&rank(b))
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .map(|(d2, e)| (d2.sqrt(), e.id, e.xyz))
                };
                if let Some((dist, item_id, item_xyz)) = nearest {
                    let s = self.active_suite.as_mut().unwrap();
                    s.pickup_wait_until = 0;
                    s.pickup_item = Some(item_id);
                    let goal = nearest_standable(
                        &self.world,
                        (
                            item_xyz[0].floor() as i32,
                            item_xyz[1].floor() as i32,
                            item_xyz[2].floor() as i32,
                        ),
                    );
                    // per cell, not per item: two drops in one pocket took turns being the nearest and each
                    // turn restarted the count, so neither the carve nor the give-up came (mine_ores timeouts)
                    let icell = (
                        item_xyz[0].floor() as i32,
                        item_xyz[1].floor() as i32,
                        item_xyz[2].floor() as i32,
                    );
                    let stalled = self.stall_ticks((icell.0, icell.1 - 4096, icell.2), dist);
                    let horiz = ((item_xyz[0] - self.pose.xyz[0]).powi(2)
                        + (item_xyz[2] - self.pose.xyz[2]).powi(2))
                    .sqrt();
                    let above = item_xyz[1] - self.pose.xyz[1];
                    if horiz < 1.6 && above > 1.8 && above < 3.3 && self.stepper.on_ground {
                        // in a hole in the wall above: pickup reaches 0.5 over the head, a jump reaches it
                        self.stepper.trigger_jump();
                    }
                    if stalled > 600 {
                        // no closer in 30 s: leave it, and the others in its cell
                        let in_cell: Vec<i32> = self
                            .entities
                            .by_id
                            .values()
                            .filter(|e| {
                                e.is_item
                                    && (
                                        e.xyz[0].floor() as i32,
                                        e.xyz[1].floor() as i32,
                                        e.xyz[2].floor() as i32,
                                    ) == icell
                            })
                            .map(|e| e.id)
                            .collect();
                        let ignored = &mut self.active_suite.as_mut().unwrap().ignored_items;
                        ignored.insert(item_id);
                        ignored.extend(in_cell);
                        self.stepper.clear_path();
                        self.chase = None;
                    } else if stalled > 60 {
                        // an item on a ledge, a block top or in a hole: climb, carve or dig to it like goto
                        if !(self.stepper.has_path() && self.path_target.is_none()) {
                            self.stepper.clear_path();
                            self.path_target = None;
                            // toward the item's own cell, not the standable cell beside it: an ore's drop
                            // in its pocket in the tunnel wall is out of pickup range from the tunnel, and
                            // carving the block over the pocket lets the bot step in
                            let cell = [
                                item_xyz[0].floor() as i32,
                                item_xyz[1].floor() as i32,
                                item_xyz[2].floor() as i32,
                            ];
                            // a pillar only for a drop 2+ above the feet: one a block up beside the tunnel is
                            // carved to, the pillar made the bot jump in place under it
                            let high = cell[1] >= self.grounded_block_pos().1 + 2;
                            self.unstick_toward(tx_wire, cell, high, true).await?;
                        }
                    } else {
                        let _ = self.walk_toward_exact(goal);
                    }
                } else {
                    // no drop is tracked within 28: a mined spot within 20 has none left (its drop would be
                    // tracked). Going to each in turn (80 ticks for one the bot cannot reach) took 49 spots
                    // over 3 minutes after every drop was picked up (mine_ores timeouts)
                    {
                        let p = self.pose.xyz;
                        let s = self.active_suite.as_mut().unwrap();
                        s.mined_positions.retain(|m| {
                            (f64::from(m.0) + 0.5 - p[0]).powi(2)
                                + (f64::from(m.1) - p[1]).powi(2)
                                + (f64::from(m.2) + 0.5 - p[2]).powi(2)
                                > 20.0 * 20.0
                        });
                    }
                    let next_idx = {
                        let s = self.active_suite.as_ref().unwrap();
                        let px = self.pose.xyz[0];
                        let py = self.pose.xyz[1];
                        let pz = self.pose.xyz[2];
                        s.mined_positions
                            .iter()
                            .enumerate()
                            .min_by(|(_, a), (_, b)| {
                                let da = (f64::from(a.0) + 0.5 - px).powi(2)
                                    + (f64::from(a.1) - py).powi(2)
                                    + (f64::from(a.2) + 0.5 - pz).powi(2);
                                let db = (f64::from(b.0) + 0.5 - px).powi(2)
                                    + (f64::from(b.1) - py).powi(2)
                                    + (f64::from(b.2) + 0.5 - pz).powi(2);
                                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .map(|(idx, &pos)| (idx, pos))
                    };
                    if let Some((idx, mpos)) = next_idx {
                        let dx = self.pose.xyz[0] - (f64::from(mpos.0) + 0.5);
                        let dz = self.pose.xyz[2] - (f64::from(mpos.2) + 0.5);
                        let dy = (self.pose.xyz[1] - f64::from(mpos.1)).abs();
                        if dx * dx + dz * dz <= 0.9 * 0.9 && dy <= 2.2 {
                            let s = self.active_suite.as_mut().unwrap();
                            if s.pickup_wait_until == 0 {
                                s.pickup_wait_until = self.tick_num + 4;
                            } else if self.tick_num >= s.pickup_wait_until {
                                s.mined_positions.remove(idx);
                                s.pickup_wait_until = 0;
                                s.pickup_target_started = 0;
                            }
                        } else {
                            let timed_out = {
                                let s = self.active_suite.as_mut().unwrap();
                                s.pickup_wait_until = 0;
                                if s.pickup_target_started == 0 {
                                    s.pickup_target_started = self.tick_num;
                                }
                                self.tick_num.saturating_sub(s.pickup_target_started) >= 80
                            };
                            if timed_out {
                                let s = self.active_suite.as_mut().unwrap();
                                s.mined_positions.remove(idx);
                                s.pickup_target_started = 0;
                            } else {
                                let goal = nearest_standable(&self.world, mpos);
                                let _ = self.walk_toward_exact(goal);
                            }
                        }
                    } else {
                        let s = self.active_suite.as_mut().unwrap();
                        if s.pickup_wait_until == 0 {
                            s.pickup_wait_until = self.tick_num + 8;
                        } else if self.tick_num >= s.pickup_wait_until {
                            advance = true;
                        }
                    }
                }
            }
        }

        if let Some(reason) = fail_reason {
            self.finish_suite(tx_wire, false, &reason).await?;
            return Ok(());
        }
        if advance {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
            self.set_sneak(tx_wire, false).await?;
            if let Some(s) = &mut self.active_suite {
                s.steps.pop_front();
                s.goto_best = f64::MAX;
                s.goto_best_tick = 0;
                s.detour = false;
                s.detours = 0;
                s.detour_after = 0;
                s.dump_start_count = None;
                s.wait_until_tick = 0;
                s.step_started_tick = self.tick_num;
                s.pillar_wait_until = 0;
                s.last_pillar_y = None;
                s.pickup_wait_until = 0;
                s.pickup_target_started = 0;
                s.tried_water = false;
                s.water_wait_until = 0;
                s.defend_clear_ticks = 0;
                s.chest_idx = 0;
                s.chest_open_sent_tick = 0;
                s.chest_click_cooldown_until = 0;
                s.last_dump_slot = None;
                s.no_blocks_since = None;
                s.arrived = None;
                s.inside_since = None;
                s.pickup_items_left = None;
                s.take_start_count = None;
                s.scaffolds_placed.clear();
                s.skip_retried = false;
                if s.steps.is_empty() {
                    self.finish_suite(tx_wire, true, "-").await?;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn finish_suite(
        &mut self,
        tx_wire: &mut WireWriter,
        ok: bool,
        reason: &str,
    ) -> Result<()> {
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx_wire, pb.pos).await?;
        }
        self.close_container_if_open(tx_wire).await?;
        self.stepper.swim_up = false;
        self.set_sneak(tx_wire, false).await?;
        if let Some(s) = self.active_suite.take() {
            self.suite_rest_until = self.tick_num + 100;
            let moved = self.dist_accum.round() as u64;
            let _ = (
                s.start_pos,
                s.step_started_tick,
                s.blocks_moved,
                s.last_pillar_y,
            );
            self.send_suite(
                tx_wire,
                &json!({
                    "type": "suite_done",
                    "caseId": s.case_id,
                    "ok": ok,
                    "reason": reason,
                    "blocksMoved": moved,
                    "deaths": s.deaths,
                }),
            )
            .await?;
        }
        Ok(())
    }
}
