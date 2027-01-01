//! Staying alive: air, lava, falling blocks, food, and when to fight or flee.

use super::*;

/// Whether a creeper this far off is one to see to. (Given up on, it is only when it is close by and in sight: it does not
/// go off through rock, and two bots stood before one behind the wall of their branch for 17 minutes.)
fn creeper_counts(dist: f64, dy: f64, given_up: bool, seen: impl Fn() -> bool) -> bool {
    let by = dist <= 3.5 && dy.abs() < 2.0;
    if given_up { by && seen() } else { by || seen() }
}

/// Ticks to swim that way up: 5 for a block straight up, 10 for one sideways.
fn up_time(from: (i32, i32, i32), way: &[(i32, i32, i32)]) -> i64 {
    std::iter::once(&from)
        .chain(way)
        .zip(way)
        .map(|(a, b)| if (a.0, a.2) == (b.0, b.2) { 5 } else { 10 })
        .sum()
}

/// On a long way only a mob this close is fought.
const AT_HAND: f64 = 2.5;

/// Whether the way to `next` leads towards `mob`, or by it.
fn ahead(me: [f64; 3], next: Option<(i32, i32, i32)>, mob: [f64; 3]) -> bool {
    let Some(n) = next else { return true };
    let (nx, nz) = (f64::from(n.0) + 0.5 - me[0], f64::from(n.2) + 0.5 - me[2]);
    let (mx, mz) = (mob[0] - me[0], mob[2] - me[2]);
    nx * mx + nz * mz > -0.3 * nx.hypot(nz) * mx.hypot(mz)
}

impl WorkerState {
    /// On the way over land with more than 48 blocks to go. It runs on past mobs, faster than a creeper or a
    /// zombie: on the 1,100 blocks to the S1 End Portal bots turned to each skeleton and creeper or stopped to eat under fire,
    /// and ten of 16 died in one night.
    fn passing(&self) -> bool {
        !self.stepper.in_water && self.far_to_go()
    }

    fn far_to_go(&self) -> bool {
        if self.active_suite.is_some() || !self.stepper.has_path() {
            return false;
        }
        if self.trip.is_some() {
            return self.base_far() > 48.0;
        }
        self.active_lease
            .as_ref()
            .and_then(|l| l.boxes.first())
            .is_some_and(|b| {
                let (x, z) = (
                    f64::from(b.x + b.east) / 2.0,
                    f64::from(b.z + b.south) / 2.0,
                );
                (x - self.pose.xyz[0]).hypot(z - self.pose.xyz[2]) > 48.0
            })
    }

    /// Gravel or sand has come down on the bot and it stands in it: that dug away first. Its pillar's cell counted as built
    /// (it is solid) and it waited 50 s to rise, then suffocated under the next one. True when it used the tick.
    pub(super) async fn dig_free(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let Some(c) = buried_in(&self.world, self.pose.xyz) else {
            return Ok(false);
        };
        let r = self.drive_break(tx_wire, c).await?;
        if self.tick_num % 20 == 0 {
            crate::ledger::emit(
                json!({"event":"dig_free","worker":self.name,"cell":[c.0,c.1,c.2],"pos":self.pose.xyz,"result":format!("{r:?}")}),
            );
        }
        Ok(matches!(r, DigResult::Breaking | DigResult::Done))
    }

    /// Lava has run onto the bot: drop everything and step to the nearest cell clear of it. True while it burns.
    pub(super) async fn leave_lava(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let [x, y, z] = self.pose.xyz;
        // (over the cell it jumped from it is not out yet: that is when the block goes under it)
        let from = self.grounded_block_pos();
        let hop = !self.stepper.on_ground
            && y < f64::from(from.1) + 1.4
            && self.world.is_lava(from.0, from.1, from.2);
        if !hop && !movement::in_lava(&self.world, x, y, z) {
            return Ok(false);
        }
        let lid = (from.0, from.1 + 2, from.2);
        if let Some(old) = self.pending_break.take_if(|b| b.pos != lid) {
            self.maybe_abort_break(tx_wire, old.pos).await?;
        }
        if self.lava_exit.is_none_or(|(_, t)| self.tick_num >= t) || !self.stepper.has_path() {
            // (from where it jumped: a block up in the jump, there was a way that it had no more once it landed)
            let here = from;
            let world = &self.world;
            let near_lava = |c: (i32, i32, i32)| {
                (-1..=1).any(|dx| {
                    (-1..=1).any(|dz| (0..=1).any(|dy| world.is_lava(c.0 + dx, c.1 + dy, c.2 + dz)))
                })
            };
            let path = movement::find_path(
                world,
                here,
                |x, y, z| (x, y, z) != here && !near_lava((x, y, z)),
                |_, _, _| 0,
                2000,
            );
            if self.tick_num % 10 == 0 || path.is_some() {
                crate::ledger::emit(
                    json!({"event":"leave_lava","worker":self.name,"pos":self.pose.xyz,"health":self.health,"path":self.stepper.waypoints.iter().take(3).collect::<Vec<_>>(),"doing":self.active_lease.as_ref().map(|l| l.job.doing()),
                    "to":path.as_ref().and_then(|p| p.last()).map(|c| [c.0,c.1,c.2])}),
                );
            }
            let found = path.is_some();
            if let Some(p) = path {
                self.stepper.set_path(p);
                self.path_target = None;
            }
            if !found {
                self.plug_lava(tx_wire).await?;
                // (again at once, not after a second: it burns)
                self.lava_exit = None;
                return Ok(true);
            }
            self.lava_exit = Some((here, self.tick_num + 20));
        }
        Ok(true)
    }

    pub(super) fn eye_cell(&self) -> (i32, i32, i32) {
        let p = self.pose.xyz;
        (
            p[0].floor() as i32,
            (p[1] + 1.62).floor() as i32,
            p[2].floor() as i32,
        )
    }

    /// The head in a block (gravel that came down, a block somebody placed): dig it out. True when it used the tick.
    pub(super) async fn buried_guard(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let mut e = self.eye_cell();
        let f = self.pose.block_pos();
        if self.world.is_solid(f.0, f.1, f.2) && self.world.is_falling(f.0, f.1, f.2) {
            // (up to the knees in gravel no step leads out either)
            e = f;
        }
        if !self.world.is_solid(e.0, e.1, e.2) || self.world.is_kept(e.0, e.1, e.2) {
            return Ok(false);
        }
        Ok(matches!(
            self.drive_break(tx_wire, e).await?,
            DigResult::Breaking | DigResult::Done
        ))
    }

    /// No cell clear of the lava to walk to (at the bottom of a shaft it ran into): up on blocks placed under it, or with
    /// no room to jump the cells beside it blocked off. It called for a way out every tick and stood in the lava for good.
    pub(super) async fn plug_lava(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let here = self.grounded_block_pos();
        let room = !self.world.is_solid(here.0, here.1 + 2, here.2);
        let beside =
            [(1, 0), (0, 1), (-1, 0), (0, -1)].map(|(dx, dz)| (here.0 + dx, here.1, here.2 + dz));
        let cell = if room {
            Some(here)
        } else {
            beside.into_iter().find(|c| {
                self.world.is_lava(c.0, c.1, c.2)
                    && self.world.find_place_support(c.0, c.1, c.2).is_some()
            })
        };
        let Some(c) = cell else {
            // walled in with a block over the head (its own bridge): that one away, for room to jump
            let _ = self
                .drive_break(tx_wire, (here.0, here.1 + 2, here.2))
                .await?;
            return Ok(());
        };
        let r = self.try_place_block(tx_wire, c, None).await?;
        if matches!(r, PlaceOutcome::Placed) {
            // (not in own_placed: taking it down would let the lava back)
            self.world.own_placed.remove(&c);
        }
        if self.tick_num % 20 == 0 || matches!(r, PlaceOutcome::Placed) {
            crate::ledger::emit(
                json!({"event":"plug_lava","worker":self.name,"cell":[c.0,c.1,c.2],"result":format!("{r:?}"),
                "pos":self.pose.xyz}),
            );
        }
        Ok(())
    }

    /// Under water: swim up, and short of air mine the block over the head. True when it used the tick.
    pub(super) async fn drown_guard(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        if self.leave_lava(tx_wire).await? {
            return Ok(true);
        }
        if self.dig_free(tx_wire).await? {
            return Ok(true);
        }
        let feet = self.pose.block_pos();
        // A route that dives (under an ice sheet there is no other) is swum while the air lasts. Swimming up
        // at once, the bot bobbed over the first waypoint under water until the time ran out (terrain_nav).
        // (a server that is behind tells of the air late and holds the bot where it is: up sooner, by twice what it lags.
        // With 16 servers on one machine bots 40 deep lost up to 13 hearts of 20)
        let late = self
            .lead
            .oldest()
            .map_or(0, |t| self.tick_num.saturating_sub(t).min(60) as i32)
            * 2;
        // (with the way up known the bot stays down for as long as that allows: in a pool 24 deep it had the 150 left as it
        // got to the bottom, and came up without a block placed)
        let known = self.tick_num < self.air_need.0 + 12;
        let least = if known {
            self.air_need.1.min(150) as i32
        } else {
            150
        };
        if self.air_supply < (least + late).min(230) {
            self.surfacing = true;
        } else if self.air_supply >= 240 {
            self.surfacing = false;
        }
        // Head under water: know the way to air, and turn back while the air lasts for it (about 10 ticks a block,
        // or one at most in strides: with 10 for those too, a bot 24 deep in a shaft turned back as soon as it was down).
        // Straight up is rock in a flooded cave, and digging through it takes 25 times as long under water.
        if self.stepper.in_water && self.world.is_water(feet.0, feet.1 + 1, feet.2) {
            if self.tick_num % 10 == 0 && !self.surfacing {
                if let Some(way) = movement::path_to_air(&self.world, feet) {
                    // (a block straight up takes 5 ticks, one sideways 9)
                    let need = if self.stepper.stride >= 2.0 {
                        way.len() as i64 * 2
                    } else {
                        up_time(feet, &way)
                    };
                    self.air_need = (self.tick_num, need + 50);
                    if i64::from(self.air_supply) < need + 50 + i64::from(late) {
                        self.surfacing = true;
                    }
                }
            }
            if self.surfacing {
                if !self.to_air || !self.stepper.has_path() {
                    self.to_air = false;
                    if let Some(way) =
                        movement::path_to_air(&self.world, feet).filter(|w| !w.is_empty())
                    {
                        if let Some(pb) = self.pending_break.take() {
                            self.maybe_abort_break(tx_wire, pb.pos).await?;
                        }
                        self.stepper.set_path(way);
                        self.path_target = None;
                        self.to_air = true;
                    }
                }
                if self.to_air {
                    self.stepper.swim_up = false;
                    return Ok(true);
                }
            }
        } else {
            self.to_air = false;
        }
        let diving = !self.surfacing
            && self
                .stepper
                .waypoints
                .front()
                .is_some_and(|w| self.world.is_water(w.0, w.1 + 1, w.2));
        if self.stepper.in_water
            && !diving
            && (self.air_supply < 240 || self.world.is_water(feet.0, feet.1 + 1, feet.2))
        {
            self.stepper.swim_up = true;
            if self.air_supply < 210 {
                let eye_lid = (feet.0, feet.1 + 1, feet.2);
                let head_lid = (feet.0, (self.pose.xyz[1] + 2.05).floor() as i32, feet.2);
                let blocker = if self.world.is_solid(eye_lid.0, eye_lid.1, eye_lid.2)
                    && !self.world.is_unbreakable(eye_lid.0, eye_lid.1, eye_lid.2)
                {
                    Some(eye_lid)
                } else if self.world.is_solid(head_lid.0, head_lid.1, head_lid.2)
                    && !self
                        .world
                        .is_unbreakable(head_lid.0, head_lid.1, head_lid.2)
                {
                    Some(head_lid)
                } else {
                    None
                };
                if let Some(bpos) = blocker {
                    let _ = self.drive_break(tx_wire, bpos).await?;
                    return Ok(true);
                }
            }
        } else {
            self.stepper.swim_up = false;
        }
        Ok(false)
    }

    /// Drown guard, eating and defence, for lease work and for a bot waiting for work. Returns true when
    /// it used the tick.
    pub(super) async fn survive(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        // drowning: 6 bots drowned in the 64-bot trench where it crosses water (only suite steps had this)
        if self.drown_guard(tx_wire).await?
            || (self.active_suite.is_none() && self.buried_guard(tx_wire).await?)
        {
            self.act = Some("escape");
            return Ok(true);
        }
        // eating: lease work never ate, so health stopped coming back once food fell under 18 and night
        // mobs wore the bots down (23 deaths in the 64-bot trench, zombies, pillagers, spiders)
        if self.lease_eat_until > 0 {
            // (the server's word that the bite began may take seconds: at 5 server ticks a second bots let go
            // after 8 of their own ticks, over and over, and starved with bread in hand)
            let not_started = self.bite_refused(self.lease_eat_start);
            self.lease_eat_until = self.bite_until(self.lease_eat_until);
            if self.food > self.lease_eat_start
                || self.tick_num >= self.lease_eat_until
                || not_started
            {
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
                } else if self.food > self.lease_eat_start {
                    self.eat_fail = 0;
                }
                self.lease_eat_cd = self.tick_num + if self.eat_fail >= 2 { 600 } else { 4 };
                if self.eat_fail >= 2 {
                    self.eat_fail = 0;
                }
                self.lease_eat_until = 0;
            } else {
                self.act = Some("eat");
                return Ok(true);
            }
        }
        // low on health under an archer it cannot hit: walk away from it (out of its range or sight), and from what is
        // slower than the bot. Once away it eats: 9 of 20 bots fought on among zombies to their last heart
        let passing = self.passing();
        // (swimming too: hit by a trident, six bots one after another stopped in the water to eat, in its range, and the next
        // one killed them. S1 End Portal)
        let on_way = self.far_to_go();
        if self.health < 8.0 && self.active_suite.is_none() && !passing {
            let threat = self
                .hurt_by
                .filter(|(_, t)| self.tick_num < t + 100)
                .and_then(|(id, _)| self.entities.by_id.get(&id).cloned());
            if let Some(m) = threat {
                let (dx, dz) = (self.pose.xyz[0] - m.xyz[0], self.pose.xyz[2] - m.xyz[2]);
                let d = dx.hypot(dz).max(0.1);
                let slow = matches!(m.name, "zombie" | "husk" | "zombie_villager" | "drowned");
                let eye = [self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]];
                let away = if slow {
                    self.entities.nearest_hostile(self.pose.xyz, 6.0).is_none()
                } else {
                    !clear_shot(&self.world, [m.xyz[0], m.xyz[1] + 1.5, m.xyz[2]], eye)
                };
                if (slow || d > 3.0)
                    && d < 20.0
                    && !(away && self.food < 20)
                    && self.tick_num >= self.stand_until
                {
                    if self.tick_num >= self.flee_until {
                        self.flee_until = self.tick_num + 100;
                        self.fight = None;
                        self.release_bow(tx_wire).await?;
                        crate::ledger::emit(
                            json!({"event":"flee","worker":self.name,"mob":m.name,"dist":d,"health":self.health}),
                        );
                    }
                    let away = (
                        (self.pose.xyz[0] + dx / d * 12.0).floor() as i32,
                        self.pose.xyz[1].floor() as i32,
                        (self.pose.xyz[2] + dz / d * 12.0).floor() as i32,
                    );
                    let goal = nearest_standable(&self.world, away);
                    if self.leads_into_cave(goal)
                        || !self.walk_toward_exact(goal) && !self.stepper.has_path()
                    {
                        // nowhere to go that way: stand and fight, for some seconds (looked at again on every tick it put
                        // the bow away on every tick, and the bot was shot ten times without an answer)
                        self.flee_until = 0;
                        self.stand_until = self.tick_num + 100;
                    } else {
                        self.act = Some("flee");
                        return Ok(true);
                    }
                }
            }
        }
        let hungry = self.food < 14 || (self.health < 16.0 && self.food < 20);
        let hurting = self.health < 10.0 && self.food < 20;
        // (between two suite cases it only waits: a bite begun there ran on into the next case, whose first item in
        // that slot the server then counted one down)
        if (hungry || hurting)
            && !self.suite_bot
            && self.tick_num >= self.lease_eat_cd
            // (nor where it can be shot at, on a long way: it runs on and eats out of range)
            && self.entities.nearest_hostile(self.pose.xyz, if on_way && self.food > 6 { 20.0 } else if hurting { 4.0 } else { 8.0 }).is_none()
            && self.start_eating(tx_wire).await?
        {
            self.act = Some("eat");
            return Ok(true);
        }
        // (a suite bot that had arrived ran at a drowned in the second before the server measured where it stands)
        if self.active_suite.is_none()
            && self.active_lease.is_none()
            && self.tick_num < self.suite_rest_until
        {
            return Ok(false);
        }
        // a zombie or pillager at night killed working bots: hit back what comes close. Archers shoot from
        // afar (7 of 64 trench bots were shot by a pillager patrol, more by skeletons on the trench rim): fight
        // the mob already fought, then the one that hurt the bot, then an archer that can see it
        let now = self.tick_num;
        self.mob_skip.retain(|_, until| *until > now);
        let me = self.pose.xyz;
        // where every bot of this Engine stands, for who shoots at an archer and for a clear line of fire
        let others: Vec<[f64; 3]> = match bot_positions().lock() {
            Ok(mut m) => {
                m.insert(self.name.clone(), me);
                m.iter()
                    .filter(|(n, _)| **n != self.name)
                    .map(|(_, p)| *p)
                    .collect()
            }
            Err(_) => Vec::new(),
        };
        let eye = [me[0], me[1] + 1.62, me[2]];
        let d3 = |e: &TrackedEntity| {
            ((e.xyz[0] - me[0]).powi(2) + (e.xyz[1] - me[1]).powi(2) + (e.xyz[2] - me[2]).powi(2))
                .sqrt()
        };
        let skip = &self.mob_skip;
        // (no dive after a drowned with a trident: seven bots died that way in one lake, they swim on)
        let swims = self.stepper.in_water;
        // (filling water, a bot hits what comes to it and swims after nothing: a third of the time went into that)
        let at_sea = self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.kind == "FILL_WATER");
        // (an enderman does nothing to who leaves it alone)
        let hurt_by = self
            .hurt_by
            .filter(|(_, t)| now < t + 300)
            .map(|(id, _)| id);
        // (one given up on that has come after all: a zombie the bot had not got at for 5 s beat it to death at work)
        let here = |e: &TrackedEntity| {
            d3(e) <= 2.5
                || self
                    .hurt_by
                    .is_some_and(|(id, t)| id == e.id && now < t + 60)
        };
        let walled = now < self.walled_until;
        let fightable = |e: &&TrackedEntity| {
            // (a zombie's horse does nothing either: its rider does)
            e.is_hostile
                && !matches!(e.name, "creeper" | "zombie_horse" | "skeleton_horse")
                && (e.name != "enderman" || hurt_by == Some(e.id))
                && (!skip.contains_key(&e.id) || here(e))
                && !(swims && e.xyz[1] < me[1] - 3.0 && d3(e) > 4.0)
                && !(at_sea
                    && matches!(e.name, "drowned" | "guardian" | "elder_guardian")
                    && d3(e) > 3.2)
                && !(passing && d3(e) > AT_HAND)
                && (!walled
                    || here(e)
                    || clear_shot(&self.world, eye, [e.xyz[0], e.xyz[1] + 1.0, e.xyz[2]]))
        };
        // (of all in reach: with a creeper or one to skip nearest, the zombie behind it hit the bot unanswered)
        let near = self
            .entities
            .hostiles_near(me, 4.0)
            .into_iter()
            .filter(fightable)
            // (the one at hand to its end: in a crowd the nearest was another one every few ticks, and none ever fell)
            .min_by(|a, b| {
                let d = |e: &TrackedEntity| {
                    if self.fight.is_some_and(|f| f.0 == e.id) && d3(e) <= 3.0 {
                        -1.0
                    } else {
                        d3(e)
                    }
                };
                d(a).total_cmp(&d(b))
            })
            .cloned();
        let current = || {
            self.fight
                .and_then(|(id, ..)| self.entities.by_id.get(&id))
                .filter(fightable)
                .filter(|e| d3(e) <= 32.0)
                .cloned()
        };
        let attacker = || {
            self.hurt_by
                .filter(|(_, t)| now < t + 300)
                .and_then(|(id, _)| self.entities.by_id.get(&id))
                .filter(fightable)
                .filter(|e| d3(e) <= 32.0)
                .cloned()
        };
        let archer = || {
            self.entities
                .by_id
                .values()
                .filter(fightable)
                // (a witch first: one that was left alone threw from 10 blocks off, and 11 of 32 bots that died in the
                // tunnel cases were down to a few hearts from her poison)
                .filter(|e| {
                    matches!(
                        e.name,
                        "pillager" | "skeleton" | "stray" | "bogged" | "witch"
                    )
                })
                .map(|e| ((e.xyz[0] - me[0]).hypot(e.xyz[2] - me[2]), e))
                .filter(|(d, e)| {
                    *d <= 16.0
                        && (e.xyz[1] - me[1]).abs() <= 8.0
                        // the two nearest bots take it on: all 16 shooting at one skeleton spent a third
                        // of their time drawing bows
                        && others
                            .iter()
                            .filter(|p| (p[0] - e.xyz[0]).hypot(p[2] - e.xyz[2]) < *d)
                            .count()
                            < 2
                        && clear_shot(&self.world, [e.xyz[0], e.xyz[1] + 1.5, e.xyz[2]], eye)
                })
                .min_by(|a, b| {
                    (a.1.name != "witch")
                        .cmp(&(b.1.name != "witch"))
                        .then(a.0.total_cmp(&b.0))
                })
                .map(|(_, e)| e.clone())
        };
        // a creeper first, whatever else is there: 10 of 14 deaths at night were blasts, with the bot at another mob
        // (three hits with a step back after each: its fuse takes 1.5 s and stops when the bot is away)
        // (and one at hand until it is well away: at 5 blocks the bot turned to the next mob and back twice a second, and
        // the creeper went off 3 blocks behind it: 7 of 9 blasts)
        let at_one = self
            .fight
            .and_then(|f| self.entities.by_id.get(&f.0))
            .is_some_and(|e| e.name == "creeper")
            || now < self.creeper_until;
        // (with nothing in its way the bot is faster than one behind it. One beside or before it went off as it ran by: five of
        // 16 died on their first way to the S1 Airport)
        let way = self.stepper.waypoints.iter().take(4).next_back().copied();
        let creeper = self
            .entities
            .hostiles_near(me, if at_one { 8.0 } else { 5.0 })
            .into_iter()
            // (close by also behind a corner: there it was not seen, and went off 1 block away while the bot hit a zombie)
            // (one given up on only when it is close by: down in a cave two blocks lower it was gone for again every 5 s)
            .filter(|e| {
                e.name == "creeper"
                    // (one it is keeping away from it does so to the end: its way off it led away from it too, and it turned back to
                    // its old way every few ticks, 3 blocks from it, until it went off)
                    && !(passing && !at_one && !ahead(me, way, e.xyz))
                    && creeper_counts(d3(e), e.xyz[1] - me[1], skip.contains_key(&e.id), || clear_shot(&self.world, [e.xyz[0], e.xyz[1] + 1.0, e.xyz[2]], eye))
            })
            .min_by(|a, b| d3(a).total_cmp(&d3(b)))
            .cloned();
        let bang = creeper.clone();
        let witch = || {
            let at_one = current().filter(|e| e.name == "witch");
            at_one.or_else(|| archer().filter(|e| e.name == "witch"))
        };
        let pick = creeper
            .or(near)
            .or_else(witch)
            .or_else(current)
            .or_else(attacker)
            .or_else(archer);
        // a blast 3 blocks off takes about 13 health in iron: with less, away from it (it is slower), for 10 s at most
        if let Some(c) = bang.filter(|_| self.health < 15.0 && self.active_suite.is_none()) {
            if now >= self.creeper_until + 200 {
                self.creeper_until = now + 200;
            }
            let (dx, dz) = (me[0] - c.xyz[0], me[2] - c.xyz[2]);
            let d = dx.hypot(dz).max(0.1);
            let to = (
                (me[0] + dx / d * 8.0).floor() as i32,
                me[1].floor() as i32,
                (me[2] + dz / d * 8.0).floor() as i32,
            );
            let goal = nearest_standable(&self.world, to);
            if now < self.creeper_until && !self.leads_into_cave(goal) {
                self.release_bow(tx_wire).await?;
                if self.walk_toward_exact(goal) || self.stepper.has_path() {
                    self.fight = None;
                    self.act = Some("flee");
                    return Ok(true);
                }
            }
        }
        if let Some(mob) = pick {
            self.act = Some("fight");
            self.step_defend_mob(tx_wire, mob).await?;
            return Ok(true);
        }
        self.fight = None;
        // out from under a roof before anything else: the next step to a chest or a bed led back under it
        if self.climb_out.is_some() {
            let here = self.grounded_block_pos();
            if self
                .step_climb_out(tx_wire, here, [here.0, here.1, here.2])
                .await?
            {
                self.act = Some("walk");
                if let Some(t) = self.trip.as_mut().filter(|t| t.chest_since > 0) {
                    t.chest_since += 1;
                }
                return Ok(true);
            }
        }
        self.release_bow(tx_wire).await?;
        Ok(false)
    }

    /// The server has answered the use half a second ago and the bot is not eating. Counted from the answer: on a
    /// server 30 s behind, two bites given up after 8 of the bot's own ticks each put eating off for 30 s, and a bot
    /// starved with food in hand (eat_work).
    pub(super) fn bite_refused(&self, start_food: i32) -> bool {
        self.eat_acked.is_some_and(|t| self.tick_num >= t + 10)
            && self.living_flags & 1 == 0
            && self.food <= start_food
    }

    /// When a bite ends at the latest: LEASE_EAT_TICKS after the server's answer.
    pub(super) fn bite_until(&self, until: u64) -> u64 {
        self.eat_acked
            .map_or(until, |t| until.min(t + LEASE_EAT_TICKS))
    }

    pub(super) async fn start_eating(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let Some((choice, offhand)) = self.inv.find_food(self.health) else {
            return Ok(false);
        };
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx_wire, pb.pos).await?;
        }
        self.close_container_if_open(tx_wire).await?;
        self.release_bow(tx_wire).await?;
        self.stepper.clear_path();
        if !offhand {
            self.select_slot_choice(tx_wire, choice).await?;
        }
        self.block_seq += 1;
        let hand = if offhand { 1 } else { 0 };
        tx_wire
            .send(
                SB_USE_ITEM,
                &encode_use_item(
                    hand,
                    self.block_seq,
                    self.pose.angles[0],
                    self.pose.angles[1],
                ),
            )
            .await?;
        if let Some(s) = &mut self.active_suite {
            s.eating_start_food = self.food;
            s.eating_until_tick = self.tick_num + ACTION_ACK_TICKS;
        } else {
            self.lease_eat_start = self.food;
            self.lease_eat_until = self.tick_num + ACTION_ACK_TICKS;
        }
        self.eat_seq = self.block_seq;
        self.eat_acked = None;
        crate::ledger::emit(
            json!({"event":"eat","worker":self.name,"food":self.food,"fails":self.eat_fail,"choice":format!("{choice:?}"),"offhand":offhand,
                "caseId":self.active_suite.as_ref().map(|s| s.case_id.clone())}),
        );
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_creeper_on_the_way_counts_and_one_behind_does_not() {
        let me = [0.5, 64.0, 0.5];
        assert!(ahead(me, Some((3, 64, 0)), [5.0, 64.0, 1.0]));
        assert!(ahead(me, Some((3, 64, 0)), [0.5, 64.0, 3.0]), "beside it");
        assert!(!ahead(me, Some((3, 64, 0)), [-3.0, 64.0, 1.0]));
        assert!(ahead(me, None, [-3.0, 64.0, 1.0]));
    }

    #[test]
    fn a_creeper_behind_the_wall_is_left_once_given_up_on() {
        assert!(
            creeper_counts(3.2, 1.3, false, || false),
            "round the corner"
        );
        assert!(!creeper_counts(3.2, 1.3, true, || false), "behind rock");
        assert!(
            creeper_counts(3.2, 1.3, true, || true),
            "it has come after all"
        );
        assert!(
            !creeper_counts(4.5, 0.0, true, || true) && creeper_counts(4.5, 0.0, false, || true)
        );
    }
}
