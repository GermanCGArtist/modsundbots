//! Fighting mobs with sword, bow and shield.

use super::*;

impl WorkerState {
    /// Lets go of a drawn bow (the arrow flies wherever the bot looks).
    pub(super) async fn release_bow(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let shield = std::mem::take(&mut self.shield_up);
        if self.bow_draw.take().is_some() || shield {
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
        }
        Ok(())
    }

    /// Shield up between two hits (it takes 5 ticks to cover, a hit needs 13), into the other hand first.
    pub(super) async fn raise_shield(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        if self.shield_up || self.bow_draw.is_some() || !use_shield() {
            return Ok(());
        }
        if !self.inv.shield_ready() {
            let Some(slot) = self.inv.shield_to_equip() else {
                return Ok(());
            };
            tx_wire
                .send(
                    SB_CONTAINER_CLICK,
                    &encode_swap_to_hotbar(self.inv.state_id, slot as i16, 40),
                )
                .await?;
            self.inv.slots.swap(slot, 45);
            return Ok(());
        }
        self.block_seq += 1;
        tx_wire
            .send(
                SB_USE_ITEM,
                &encode_use_item(1, self.block_seq, self.pose.angles[0], self.pose.angles[1]),
            )
            .await?;
        self.shield_up = true;
        Ok(())
    }

    /// Shoots at a mob it cannot reach: draws, aims for the arrow's drop each tick, lets go at full draw.
    pub(super) async fn shoot_bow(
        &mut self,
        tx_wire: &mut WireWriter,
        mob: &TrackedEntity,
    ) -> Result<()> {
        self.stepper.clear_path();
        self.path_target = None;
        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let (tx, ty, tz) = (mob.xyz[0], mob.xyz[1] + 1.0, mob.xyz[2]);
        let horiz = (tx - ex).hypot(tz - ez);
        let (yaw, direct) = look_at(ex, ey, ez, tx, ty, tz);
        let pitch = bow_pitch(horiz, ty - (ey - 0.1)).unwrap_or(direct);
        self.pose.angles = [yaw, pitch];
        match self.bow_draw {
            Some((id, t0)) if id == mob.id => {
                // hold the shot while another bot stands in the line of fire
                let target = [tx, ty, tz];
                let blocked = bot_positions().lock().is_ok_and(|m| {
                    m.iter().any(|(n, p)| {
                        *n != self.name
                            && near_segment([ex, ey, ez], target, [p[0], p[1] + 0.9, p[2]], 1.3)
                    })
                });
                if self.tick_num >= t0 + 22 && !blocked {
                    self.release_bow(tx_wire).await?;
                    self.shots_since_hit += 1;
                    crate::ledger::emit(
                        json!({"event":"bow_shot","worker":self.name,"mob":mob.name,"dist":horiz,"dy":ty - ey,"pitch":pitch}),
                    );
                }
            }
            _ => {
                self.release_bow(tx_wire).await?;
                let Some(bow) = self.inv.find_item_named("bow") else {
                    return Ok(());
                };
                self.select_slot_choice(tx_wire, bow).await?;
                self.block_seq += 1;
                tx_wire
                    .send(SB_USE_ITEM, &encode_use_item(0, self.block_seq, yaw, pitch))
                    .await?;
                self.bow_draw = Some((mob.id, self.tick_num));
            }
        }
        Ok(())
    }

    pub(super) async fn step_defend_mob(
        &mut self,
        tx_wire: &mut WireWriter,
        mut mob: TrackedEntity,
    ) -> Result<()> {
        // Several slow walkers at once: finish the one that is being fought while it is in reach (the nearest changes
        // every few ticks, and the hits went to all five of them), and step back while the weapon recharges. A bot
        // without armor that stood still among five husks sometimes died (defend_work).
        let walkers: Vec<TrackedEntity> = self
            .entities
            .hostiles_near(self.pose.xyz, 6.0)
            .into_iter()
            .filter(|e| matches!(e.name, "zombie" | "husk" | "zombie_villager" | "drowned"))
            .cloned()
            .collect();
        let crowd = walkers.len() >= 2 && walkers.iter().any(|e| e.id == mob.id);
        if crowd {
            let eye = [self.pose.xyz[0], self.pose.xyz[1] + 0.72, self.pose.xyz[2]];
            if let Some(same) = self
                .fight
                .and_then(|f| walkers.iter().find(|e| e.id == f.0))
            {
                if (0..3)
                    .map(|i| (same.xyz[i] - eye[i]).powi(2))
                    .sum::<f64>()
                    .sqrt()
                    <= 3.0
                {
                    mob = same.clone();
                }
            }
        }
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx_wire, pb.pos).await?;
        }
        self.close_container_if_open(tx_wire).await?;
        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let tx = mob.xyz[0];
        let ty = mob.xyz[1] + 0.9;
        let tz = mob.xyz[2];
        let dx = tx - ex;
        let dy = ty - ey;
        let dz = tz - ez;
        let dist = (dx * dx + dy * dy + dz * dz).sqrt();
        let now = self.tick_num;
        // which mob, since when, and whether the bot still gets closer to it
        match &mut self.fight {
            Some(f) if f.0 == mob.id => {
                if dist < f.2 - 0.5 || dist <= 3.15 {
                    f.2 = f.2.min(dist);
                    f.3 = now;
                }
            }
            _ => {
                // (the shield stays up: in a crowd the target changes all the time, and it takes 5 ticks to cover)
                if self.bow_draw.is_some() {
                    self.release_bow(tx_wire).await?;
                }
                self.shots_since_hit = 0;
                self.fight = Some((mob.id, now, dist, now));
                crate::ledger::emit(
                    json!({"event":"fight","worker":self.name,"mob":mob.name,"dist":dist,"dy":mob.xyz[1] - self.pose.xyz[1],
                           "hurt_by":self.hurt_by.is_some_and(|(i, _)| i == mob.id)}),
                );
            }
        }
        let (_, since, _, closer) = self.fight.unwrap_or((mob.id, now, dist, now));
        if self.active_suite.is_none() && dist > 3.15 {
            let shot = clear_shot(&self.world, [ex, ey, ez], [tx, mob.xyz[1] + 1.0, tz]);
            let bow =
                self.inv.count_item_named("bow") > 0 && self.inv.count_item_named("arrow") > 0;
            let missing = self.shots_since_hit >= 6;
            // out of reach and no longer getting closer (on the rim above, across water), or far: shoot,
            // unless 6 arrows in a row missed it (into an edge the straight line clears)
            let held = self
                .bow_draw
                .is_some_and(|(id, t0)| id == mob.id && now > t0 + 62);
            if held {
                // another bot has stood in the line of fire for 2 s: up to the mob instead, 5 s at most
                self.bow_off_until = now + 100;
                if let Some(f) = &mut self.fight {
                    f.3 = now;
                }
            }
            let bow = bow && now >= self.bow_off_until;
            let closer = if held { now } else { closer };
            if bow
                && shot
                && !missing
                && mob.name != "creeper"
                && now < since + 1200
                && (dist > 8.0 || now >= closer + 40)
            {
                return self.shoot_bow(tx_wire, &mob).await;
            }
            // (also when each of them is out of range before its time is up: 17 minutes over a spawner's room)
            if !shot {
                self.walled = (
                    if now <= self.walled.1 + 100 {
                        self.walled.0 + 1
                    } else {
                        1
                    },
                    now,
                );
                if self.walled.0 >= 200 {
                    self.walled = (0, now);
                    self.walled_until = now + 600;
                    crate::ledger::emit(
                        json!({"event":"mob_walled","worker":self.name,"mob":mob.name,"dist":dist}),
                    );
                }
            }
            // neither: leave it and go back to work, rather than stand under its arrows
            if now >= closer + 100 || now >= since + 1200 || (missing && now >= closer + 40) {
                self.mob_skip.insert(mob.id, now + 600);
                // (over a spawner's room a bot turned to one zombie after another under its floor, for 3 minutes)
                if !shot {
                    self.walled_until = now + 600;
                }
                self.fight = None;
                self.end_bout("gave_up");
                self.release_bow(tx_wire).await?;
                crate::ledger::emit(
                    json!({"event":"mob_unreachable","worker":self.name,"mob":mob.name,"dist":dist,"shot":shot,"bow":bow,"missed":self.shots_since_hit,
                           "secs":(now - since) / 20}),
                );
                return Ok(());
            }
        }
        // (down for a hit, for a walk and against nobody near)
        let guard =
            use_shield() && (self.inv.shield_ready() || self.inv.shield_to_equip().is_some());
        let hit_due = dist <= 3.15 && now >= self.lease_attack_tick + 13;
        // (whoever stands next to the bot hits it: no step then, the shield stays up)
        let close = guard
            && mob.name != "creeper"
            && self.entities.nearest_hostile(self.pose.xyz, 3.5).is_some();
        if close {
            self.stepper.clear_path();
        }
        if self.bow_draw.is_some() || hit_due || self.stepper.has_path() || dist > 6.0 {
            self.release_bow(tx_wire).await?;
        }
        if let Some(weapon) = self.inv.best_weapon() {
            self.select_slot_choice(tx_wire, weapon).await?;
        }
        let (yaw, pitch) = look_at(ex, ey, ez, tx, ty, tz);
        self.pose.angles = [yaw, pitch];

        let (last_atk, kiting_until) = self
            .active_suite
            .as_ref()
            .map_or((self.lease_attack_tick, self.kite_until), |s| {
                (s.last_attack_tick, s.kiting_until_tick)
            });

        // (also with a shield: standing its ground behind it cost 15 bots in 60 mob cases, stepping back 3. The shield is
        // down for every hit, and takes 5 ticks to cover again)
        if mob.name == "creeper" && self.tick_num < kiting_until {
            let away = (
                self.pose.xyz[0].floor() as i32 - dx.signum() as i32 * 4,
                self.pose.xyz[1].floor() as i32,
                self.pose.xyz[2].floor() as i32 - dz.signum() as i32 * 4,
            );
            let goal = nearest_standable(&self.world, away);
            let _ = self.walk_toward_exact(goal);
            return Ok(());
        }

        // hit whatever comes into reach (3 to the box, 0.3 before its middle), on the way back too, and never walk into
        // the group: they come by themselves. Only one that has not come closer for 3 s is gone after.
        if crowd && (dist <= 3.25 || now < closer + 60) {
            if dist <= if guard { 3.15 } else { 3.25 } && self.tick_num >= last_atk + 13 {
                tx_wire.send(SB_ATTACK, &encode_attack(mob.id)).await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                self.lease_attack_tick = self.tick_num;
                if let Some(s) = &mut self.active_suite {
                    s.last_attack_tick = self.tick_num;
                }
            }
            // (a husk hits from about 1.5 away)
            let too_close = walkers
                .iter()
                .any(|e| (e.xyz[0] - ex).hypot(e.xyz[2] - ez) < 2.8);
            if guard {
                // behind a shield it stands its ground
                if self.tick_num > self.lease_attack_tick && dist <= 6.0 {
                    self.stepper.clear_path();
                    self.raise_shield(tx_wire).await?;
                }
            } else if too_close && (!self.stepper.has_path() || self.tick_num % 5 == 0) {
                if let Some(way) = way_back(&self.world, &self.pose, &walkers) {
                    self.stepper.set_path(way);
                    self.path_target = None;
                }
            }
            return Ok(());
        }
        if dist <= 3.15 {
            if self.tick_num >= last_atk + 13 {
                tx_wire.send(SB_ATTACK, &encode_attack(mob.id)).await?;
                tx_wire.send(SB_PUNCH, &[]).await?;
                self.lease_attack_tick = self.tick_num;
                if mob.name == "creeper" {
                    self.kite_until = self.tick_num + 10;
                }
                if let Some(s) = &mut self.active_suite {
                    s.last_attack_tick = self.tick_num;
                    if mob.name == "creeper" {
                        s.kiting_until_tick = self.tick_num + 10;
                    }
                }
            }
            if mob.name != "creeper" && dist > 2.2 && !close {
                let goal = nearest_standable(
                    &self.world,
                    (
                        tx.floor() as i32,
                        mob.xyz[1].floor() as i32,
                        tz.floor() as i32,
                    ),
                );
                let _ = self.walk_toward_exact(goal);
            } else {
                self.stepper.clear_path();
                if guard && self.tick_num > self.lease_attack_tick {
                    self.raise_shield(tx_wire).await?;
                }
            }
        } else {
            let mob_cell = (
                tx.floor() as i32,
                mob.xyz[1].floor() as i32,
                tz.floor() as i32,
            );
            if let Some(pt) = self.path_target {
                if (pt.0 - mob_cell.0).abs() + (pt.2 - mob_cell.2).abs() >= 2 {
                    self.path_target = None;
                }
            }
            let goal = nearest_standable(&self.world, mob_cell);
            if self.leads_into_cave(goal) {
                self.stepper.clear_path();
                if guard {
                    self.raise_shield(tx_wire).await?;
                }
            } else {
                let _ = self.walk_toward_exact(goal);
            }
        }
        Ok(())
    }
}
