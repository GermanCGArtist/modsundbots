//! The base: trips to its chests, the respawn point and the night's sleep.

use super::*;

/// With so many of the job's blocks a bot does not go on to a chest farther off for more.
const LADEN: u32 = 640;
/// Stacks taken out of a chest with the clicks of one tick.
const STACKS_AT_ONCE: usize = 9;

/// Dump chests a bot found without room, per server, and until when that counts.
static FULL: std::sync::LazyLock<std::sync::Mutex<HashMap<(String, [i32; 3]), i64>>> =
    std::sync::LazyLock::new(Default::default);

/// Puts the dump chest to try next at `idx`: the nearest that is not known to be full, one on the bot's own floor before
/// one on another. (In a tower of 3,360 chests 100 bots opened the same full ones by the door, one after another and
/// floor up, floor down, until their five minutes were over.)
fn nearest_with_room(chests: &mut [[i32; 3]], idx: usize, me: [f64; 3], name: &str, server: &str) {
    if chests.len() < 32 {
        return; // (a few: in the order they are in)
    }
    let now = now_ms();
    let full = FULL
        .lock()
        .map(|f| {
            f.iter()
                .filter(|((s, _), t)| s == server && **t > now)
                .map(|((_, c), _)| *c)
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    // (not all of them to the same one: each bot has its own idea of which is a little nearer)
    let bot = name
        .bytes()
        .fold(7i32, |h, b| h.wrapping_mul(31).wrapping_add(i32::from(b)));
    let cost = |c: &[i32; 3]| {
        let d = |i: usize| (f64::from(c[i]) + 0.5 - me[i]).abs();
        let own = (c[0].wrapping_mul(7) ^ c[1].wrapping_mul(13) ^ c[2].wrapping_mul(29) ^ bot)
            .rem_euclid(6);
        d(0) + d(2) + 6.0 * (d(1) - 2.0).max(0.0) + f64::from(own)
    };
    let best = (idx..chests.len()).min_by(|a, b| {
        let (a, b) = (&chests[*a], &chests[*b]);
        full.contains(a)
            .cmp(&full.contains(b))
            .then(cost(a).total_cmp(&cost(b)))
    });
    if let Some(b) = best {
        chests.swap(idx, b);
    }
}

impl WorkerState {
    /// What the bot should take on a base trip: the project's `want` kinds below their count (with `fill`)
    /// or low (without: no tool of the kind, food or a keep block under a quarter), then `keep` blocks.
    pub(super) fn trip_kinds(&self, base: &BasePlan, fill: bool, keep_only: bool) -> Vec<String> {
        let now = self.tick_num;
        let mut out = Vec::new();
        let low = |k: &str, have: u32, n: u32| {
            if fill {
                have < n
            } else if crate::inventory::tool_category(k).is_some() {
                have == 0
            } else {
                have < (n / 4).max(1)
            }
        };
        let only = self.trip.as_ref().and_then(|t| t.only);
        let restock = base.restock || only == Some(TripPart::Restock);
        if fill && only.is_none() {
            out.extend(
                self.job_need
                    .iter()
                    .filter(|(k, n)| self.inv.count_kind(k) < *n)
                    .map(|(k, _)| k.clone()),
            );
        }
        if restock && !keep_only {
            for (k, n) in &base.want {
                if !fill && self.trip_unmet_until.get(k).is_some_and(|t| *t > now) {
                    continue;
                }
                if low(k, self.inv.count_kind(k), *n) {
                    out.push(k.clone());
                }
            }
        }
        if restock && (keep_only || !fill) {
            for (k, n) in &base.keep {
                if !fill && self.trip_unmet_until.get(k).is_some_and(|t| *t > now) {
                    continue;
                }
                if low(k, self.inv.count_kind(k), *n) {
                    out.push(k.clone());
                }
            }
        }
        out
    }

    /// What a trip leaves in the bot's hands: the project's counts, and all of what the job under way needs.
    pub(super) fn trip_keep(&self, base: &BasePlan) -> Vec<(String, u32)> {
        let need = self.job_need.iter().map(|(k, _)| (k.clone(), u32::MAX));
        base.keep
            .iter()
            .chain(&base.want)
            .cloned()
            .chain(need)
            .collect()
    }

    pub(super) fn trip_dump_due(&self, base: &BasePlan, fill: bool) -> bool {
        let keep = self.trip_keep(base);
        (base.dump_on
            || self
                .trip
                .as_ref()
                .is_some_and(|t| t.only == Some(TripPart::Dump)))
            && !(base.dump.0.is_empty() && base.dump.1.is_empty())
            && (fill
                || self
                    .trip_unmet_until
                    .get("dump")
                    .is_none_or(|t| *t <= self.tick_num))
            && (fill || !dump_is_full(base))
            && self.inv.has_trip_dumpable(&keep)
            && (fill || self.inv.free_player_slots() <= base.dump_free_below)
    }

    /// Why the bot should go to the base now, if it should. `urgent`: only what stops the work (no pickaxe,
    /// a full inventory, no food while hungry), worth handing a section back for.
    pub(super) fn trip_reason(&self, urgent: bool) -> Option<String> {
        let base = self.base.as_ref()?.1.clone();
        if urgent {
            // (a full inventory does not stop the digging, the drops stay on the ground: it waits for the
            // section's end)
            let kinds = self.trip_kinds(&base, false, false);
            let pick = kinds
                .iter()
                .find(|k| crate::inventory::tool_category(k) == Some("pickaxe"));
            if let Some(k) = pick.filter(|_| base.has_tools()) {
                return Some(format!("no {k}"));
            }
            if kinds.iter().any(|k| k == "food") && self.food < 14 && base.has_tools() {
                return Some("no food".into());
            }
            // a shovel or an axe when the section takes longer without it than the way there and back: a bot that had
            // lost its shovel dug a section of dirt by hand for 6 minutes, a minute from a chest with shovels
            if let Some(k) = kinds.iter().find(|k| {
                matches!(
                    crate::inventory::tool_category(k),
                    Some("shovel" | "axe" | "sword")
                ) && self.tool_pays(&base, k)
            }) {
                return Some(format!("no {k}"));
            }
            return None;
        }
        if self.trip_dump_due(&base, false) {
            return Some("dump".into());
        }
        let kinds = self.trip_kinds(&base, false, false);
        let have_src = kinds.iter().any(|k| {
            if base.keep.iter().any(|(kk, _)| kk == k) {
                base.has_scaffold() || base.has_tools()
            } else {
                base.has_tools()
            }
        });
        (!kinds.is_empty() && have_src).then(|| format!("restock {}", kinds.join(",")))
    }

    /// Whether fetching this tool costs less time than digging the rest of the section without it.
    pub(super) fn tool_pays(&self, base: &BasePlan, kind: &str) -> bool {
        let (Some(lease), Some(tool)) = (
            self.active_lease.as_ref(),
            registry::find_item_by_name(kind),
        ) else {
            return false;
        };
        if !base.has_tools() || !lease.boxes.iter().all(|b| self.world.is_box_loaded(b)) {
            return false;
        }
        let me = self.pose.xyz;
        let mid = |b: &Box3| [(b.x + b.east) / 2, b.y, (b.z + b.south) / 2];
        let far = base
            .tools
            .0
            .iter()
            .copied()
            .chain(base.tools.1.iter().map(mid))
            .map(|c| (f64::from(c[0]) - me[0]).hypot(f64::from(c[2]) - me[2]))
            .fold(f64::MAX, f64::min);
        // ticks saved per block, by its state
        let mut gain: HashMap<u32, u64> = HashMap::new();
        let mut saved = 0u64;
        for b in &lease.boxes {
            for (x, y, z) in (b.y..=b.top).flat_map(|y| {
                (b.z..=b.south).flat_map(move |z| (b.x..=b.east).map(move |x| (x, y, z)))
            }) {
                let Some(state) = self.world.get_block(x, y, z) else {
                    continue;
                };
                saved += *gain.entry(state).or_insert_with(|| {
                    let info = registry::block_info(state);
                    // (what the tool is no good for saves nothing below; a sword counts for cobwebs, 20 s each by hand)
                    if info.is_unbreakable() {
                        return 0;
                    }
                    let without = self.inv.best_tool_for(state, true, false).1;
                    without.saturating_sub(registry::break_ticks(
                        state,
                        Some(tool.id),
                        0,
                        None,
                        None,
                        true,
                        false,
                    ))
                });
            }
        }
        trip_pays(saved, far)
    }

    /// Whether the bot is on a planned way there, which may lead away from the target first: round the base's wall a bot
    /// at normal speed took over 5 s to get closer, dropped its way as 'no closer' and climbed back up the wall, again
    /// and again. Not for longer than 20 s, and not when the way ends short of the target.
    pub(super) fn keeps_its_way(&mut self, at: (i32, i32, i32), stalled: u64) -> bool {
        let climbing = self.stepper.has_path() && self.path_target.is_none();
        !climbing && stalled <= 400 && self.walk_toward(at)
    }

    /// Ticks without getting closer before it climbs or digs its way out: 5 s, then 1 s from step to step. Each carved
    /// step got it closer and began the 5 s again: 5.5 s a step, over a minute out of a pit 12 deep.
    pub(super) fn climb_wait(&self) -> u64 {
        if self.tick_num < self.climb_until {
            20
        } else {
            100
        }
    }

    /// Walks to a place at the base (chests, a bed) and climbs or digs out when that gets no closer for 5 s, as travel to
    /// a section does. Only walking, a bot at the bottom of its own pit stood there until the step timed out.
    pub(super) async fn walk_or_climb(
        &mut self,
        tx_wire: &mut WireWriter,
        at: (i32, i32, i32),
        to_bed: bool,
    ) -> Result<()> {
        let d = (f64::from(at.0) + 0.5 - self.pose.xyz[0])
            .hypot(f64::from(at.2) + 0.5 - self.pose.xyz[2]);
        let stalled = self.stall_ticks((at.0, at.1 + 12288, at.2), d);
        self.expire_fallback_path();
        if stalled > 0 && stalled % 200 == 0 {
            let p = self.pose.block_pos();
            // from the feet's floor up, each layer: its own cell, then +x, +z, -x, -z
            let round: Vec<String> = (-1..=3)
                .map(|dy| {
                    [(0, 0), (1, 0), (0, 1), (-1, 0), (0, -1)]
                        .map(|(dx, dz)| {
                            self.world
                                .block_name(p.0 + dx, p.1 + dy, p.2 + dz)
                                .unwrap_or("?")
                        })
                        .join(" ")
                })
                .collect();
            crate::ledger::emit(
                json!({"event":"walk_wait","round":round,"dig":self.pending_break.as_ref().map(|b| b.pos),"air":self.air_supply,"water":self.stepper.in_water,"worker":self.name,"to":[at.0,at.1,at.2],"pos":self.pose.xyz,"stalled":stalled,
                "path":self.stepper.waypoints.len(),"next":self.stepper.waypoints.front(),"bed":to_bed}),
            );
        }
        // (a bed is not worth a hole in the base: near it the bot only walks, and it never digs through a build for one)
        if stalled <= self.climb_wait() || (to_bed && d <= 16.0) || self.keeps_its_way(at, stalled)
        {
            self.walk_toward(at);
            return Ok(());
        }
        self.climb_until = self.tick_num + 60;
        if !(self.stepper.has_path() && self.path_target.is_none()) {
            self.stepper.clear_path();
            self.path_target = None;
            self.world.let_out = !to_bed && stalled > 160;
            // to a base out of sight up to the ground beside it first (aimed at the chest's height, it dug down and on
            // through a tunnel; with no pillar it stayed in a notch of the pit's rim: S1 End Portal)
            let sight = self.world.chunks.contains_key(&(at.0 >> 4, at.2 >> 4));
            let y = if sight {
                at.1
            } else {
                let me = self.grounded_block_pos();
                [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)]
                    .into_iter()
                    .map(|(dx, dz)| over_ground(&self.world, (me.0 + dx, me.1, me.2 + dz), at))
                    .max()
                    .unwrap_or(at.1)
            };
            self.unstick_toward(tx_wire, [at.0, y, at.2], d <= 6.0 || !sight, true)
                .await?;
        }
        if stalled > 400 {
            // try the planner again from wherever that got it
            self.chase = None;
        }
        Ok(())
    }

    /// Near the bed, nowhere to walk and no closer for 10 s: up in a loft or down in a hole under the floor. The work goes on
    /// without the bed, and travel finds the way out. (A bot in a creeper's hole under the base looked up at the bed for 3
    /// minutes.)
    pub(super) fn no_way_to_bed(&self) -> bool {
        !self.stepper.has_path()
            && self
                .chase
                .is_some_and(|c| c.1 <= 16.0 && self.tick_num > c.2 + 200)
    }

    /// To where the server lets a bot use the bed. True once it is there, or as near as it gets and in reach.
    async fn go_to_bed(&mut self, tx_wire: &mut WireWriter, bed: [i32; 3]) -> Result<bool> {
        let (me, cell) = (self.pose.xyz, (bed[0], bed[1], bed[2]));
        if at_bed(me, bed) {
            return Ok(true);
        }
        let d = eye_to_bed(me, bed);
        if d <= 8.0 {
            if self.walk_beside(cell) {
                return Ok(false);
            }
            if d <= 3.9 {
                return Ok(true);
            }
        }
        self.walk_or_climb(tx_wire, cell, true).await?;
        Ok(false)
    }

    /// Right-click a base bed once, by day or night, to make it the respawn point (the server sets it before
    /// it checks the time). True while the bot is on its way or clicking. Gives up after 40 s.
    pub(super) async fn step_spawn_bed(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let now = self.tick_num;
        let st = *self.spawn_bed.get_or_insert(SpawnBed {
            clicks: 0,
            last_click: 0,
            since: now,
            done: false,
        });
        if st.done {
            return Ok(false);
        }
        let Some(base) = self.base.as_ref().map(|b| b.1.clone()) else {
            return Ok(false);
        };
        let finish = |me: &mut Self, why: &str| {
            if let Some(s) = &mut me.spawn_bed {
                s.done = true;
            }
            crate::ledger::emit(json!({"event":"spawn_bed","worker":me.name,"why":why}));
        };
        if base.beds.is_empty() || now >= st.since + 1600 {
            finish(
                self,
                if base.beds.is_empty() {
                    "no bed in the project"
                } else {
                    "timeout"
                },
            );
            return Ok(false);
        }
        // the bed blocks that exist in the world (the pool lists spots, some of them empty)
        let me = self.pose.xyz;
        let mut beds: Vec<[i32; 3]> = Vec::new();
        for b in &base.beds {
            for dy in [0, -1, 1] {
                if self
                    .world
                    .block_name(b[0], b[1] + dy, b[2])
                    .is_some_and(|n| n.ends_with("_bed"))
                {
                    beds.push([b[0], b[1] + dy, b[2]]);
                    break;
                }
            }
        }
        if beds.is_empty() {
            // not loaded yet (walk to the first spot) or none there
            // (the first spot is empty and the beds stand one chunk further: from its start point a bot saw the one and not the
            // other, gave up beds and walked into the night, six times in one. S1 End Portal)
            let Some(b) = base
                .beds
                .iter()
                .copied()
                .find(|b| !self.world.chunks.contains_key(&(b[0] >> 4, b[2] >> 4)))
            else {
                finish(self, "no bed block at the project's bed spots");
                return Ok(false);
            };
            self.walk_or_climb(tx_wire, (b[0], b[1], b[2]), true)
                .await?;
            return Ok(true);
        }
        // from the eye to the bed's centre, as the walk's goal and the server's reach measure it
        let d = |c: &[i32; 3]| {
            (f64::from(c[0]) + 0.5 - me[0]).powi(2)
                + (f64::from(c[1]) + 0.3 - (me[1] + 1.62)).powi(2)
                + (f64::from(c[2]) + 0.5 - me[2]).powi(2)
        };
        beds.sort_by(|a, b| d(a).partial_cmp(&d(b)).unwrap_or(std::cmp::Ordering::Equal));
        let bed = beds[0];
        if !self.go_to_bed(tx_wire, bed).await? {
            if self.no_way_to_bed() {
                finish(self, "no way there");
            }
            return Ok(true);
        }
        self.stepper.clear_path();
        if st.clicks >= 3 {
            finish(self, "clicked");
            return Ok(false);
        }
        if st.last_click == 0 || now >= st.last_click + 20 {
            let (yaw, pitch) = look_at(
                me[0],
                me[1] + 1.62,
                me[2],
                f64::from(bed[0]) + 0.5,
                f64::from(bed[1]) + 0.5,
                f64::from(bed[2]) + 0.5,
            );
            self.pose.angles = [yaw, pitch];
            self.block_seq += 1;
            tx_wire
                .send(
                    SB_USE_ITEM_ON,
                    &encode_use_item_on(
                        0,
                        bed[0],
                        bed[1],
                        bed[2],
                        Direction::Up,
                        [0.5, 0.5, 0.5],
                        false,
                        false,
                        self.block_seq,
                    ),
                )
                .await?;
            if let Some(s) = &mut self.spawn_bed {
                s.clicks += 1;
                s.last_click = now;
            }
            crate::ledger::emit(
                json!({"event":"spawn_bed","worker":self.name,"click":st.clicks + 1,"bed":bed}),
            );
        }
        Ok(true)
    }

    /// The time of day in ticks (0 sunrise, 12000 sunset), None before the first time packet.
    pub(super) fn time_of_day(&self) -> Option<i64> {
        self.clock
            .map(|(t, at)| (t + self.tick_num.saturating_sub(at) as i64).rem_euclid(24000))
    }

    /// At night go to a base bed and lie in it: the server skips the night when a player sleeps (the world's
    /// sleeping percentage here is 0), and the night's skeletons, zombies and creepers killed a bot every two
    /// minutes of a 2-bot trench run. True while the bot is on its way, clicking or lying.
    pub(super) async fn step_sleep(&mut self, tx_wire: &mut WireWriter) -> Result<bool> {
        let Some(tod) = self.time_of_day() else {
            return Ok(false);
        };
        let night = (12700..23300).contains(&tod);
        if !night {
            self.sleep_until = 0;
            return Ok(false);
        }
        let Some((base, sleep_on)) = self.base.as_ref().map(|b| (b.1.clone(), b.1.sleep)) else {
            return Ok(false);
        };
        if !sleep_on || base.beds.is_empty() {
            return Ok(false);
        }
        let night_no = (self.clock.map_or(0, |(t, _)| t)) / 24000;
        if self.sleep_tries.1 != night_no {
            self.sleep_tries = (0, night_no);
            self.sleep_beds = (Vec::new(), None);
        }
        if self.tick_num < self.sleep_until {
            self.stepper.clear_path();
            return Ok(true);
        }
        // three minutes of walking and trying a night is enough: the bot works on (all four bots of a
        // 4-bot run stood at the base for nine minutes, 3.6 blocks from the beds)
        if self.sleep_since.0 != night_no {
            self.sleep_since = (night_no, self.tick_num);
        }
        if self.tick_num >= self.sleep_since.1 + 3600 {
            return Ok(false);
        }
        // eight beds tried tonight with no luck (monsters near, all taken): the night is worked through
        if self.sleep_tries.0 >= 8 {
            return Ok(false);
        }
        let me = self.pose.xyz;
        let mut beds: Vec<[i32; 3]> = Vec::new();
        for b in &base.beds {
            for dy in [0, -1, 1] {
                if self
                    .world
                    .block_name(b[0], b[1] + dy, b[2])
                    .is_some_and(|n| n.ends_with("_bed"))
                {
                    beds.push([b[0], b[1] + dy, b[2]]);
                    break;
                }
            }
        }
        if beds.is_empty() {
            return Ok(false);
        }
        // from the eye to the bed's centre, as the walk's goal and the server's reach measure it
        let d = |c: &[i32; 3]| {
            (f64::from(c[0]) + 0.5 - me[0]).powi(2)
                + (f64::from(c[1]) + 0.3 - (me[1] + 1.62)).powi(2)
                + (f64::from(c[2]) + 0.5 - me[2]).powi(2)
        };
        beds.sort_by(|a, b| d(a).partial_cmp(&d(b)).unwrap_or(std::cmp::Ordering::Equal));
        // each failed try moves on to the next bed, and it stays with that one until it has tried it (the second
        // nearest changed with every step: a bot paced between two beds for two minutes)
        if beds.iter().all(|b| self.sleep_beds.0.contains(b)) {
            self.sleep_beds.0.clear();
        }
        let bed = next_bed(&beds, &self.sleep_beds.0, self.sleep_beds.1);
        self.sleep_beds.1 = Some(bed);
        if !at_bed(me, bed) {
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx_wire, pb.pos).await?;
            }
        }
        if !self.go_to_bed(tx_wire, bed).await? {
            if self.no_way_to_bed() {
                self.sleep_tries.0 = 8;
                crate::ledger::emit(
                    json!({"event":"sleep","worker":self.name,"bed":bed,"why":"no way there","pos":self.pose.xyz}),
                );
            }
            return Ok(true);
        }
        self.stepper.clear_path();
        let (yaw, pitch) = look_at(
            me[0],
            me[1] + 1.62,
            me[2],
            f64::from(bed[0]) + 0.5,
            f64::from(bed[1]) + 0.5,
            f64::from(bed[2]) + 0.5,
        );
        self.pose.angles = [yaw, pitch];
        self.block_seq += 1;
        tx_wire
            .send(
                SB_USE_ITEM_ON,
                &encode_use_item_on(
                    0,
                    bed[0],
                    bed[1],
                    bed[2],
                    Direction::Up,
                    [0.5, 0.5, 0.5],
                    false,
                    false,
                    self.block_seq,
                ),
            )
            .await?;
        self.sleep_tries.0 += 1;
        self.sleep_beds.0.push(bed);
        self.sleep_beds.1 = None;
        self.sleep_until = self.tick_num + 60;
        crate::ledger::emit(
            json!({"event":"sleep","worker":self.name,"bed":bed,"try":self.sleep_tries.0,"tod":tod}),
        );
        Ok(true)
    }

    pub(super) fn start_trip(&mut self, reason: String) {
        self.world.roof = None;
        crate::ledger::emit(
            json!({"event":"trip_start","worker":self.name,"reason":reason,"free":self.inv.free_player_slots(),"food":self.food}),
        );
        self.stepper.clear_path();
        self.path_target = None;
        let limit = trip_limit(self.base_far());
        // (they set off for the S1 End Portal with a pickaxe and 128 dirt, and half of them walked the 1,100 blocks back for
        // more while the rest waited)
        if self.job_need.is_empty() {
            self.job_need = self.first_load();
        }
        self.trip = Some(Trip {
            started: self.tick_num,
            limit,
            reason,
            ..Trip::default()
        });
    }

    /// Blocks to the nearest chest with tools or blocks, as the crow flies; 0 without one.
    pub(super) fn base_far(&self) -> f64 {
        self.base_far_from(self.pose.xyz)
    }

    /// Blocks for the water of a section far from the chests, on any trip there: it is a long way back for them.
    /// (Between two sections as for the last one: they walked 5 minutes for 128 dirt. S1 End Portal)
    pub(super) fn first_load(&self) -> Vec<(String, u32)> {
        let Some(l) = self.active_lease.as_ref() else {
            return self.last_load.clone();
        };
        if l.kind != "FILL_WATER" {
            return Vec::new();
        }
        let Some(b) = l.boxes.first() else {
            return Vec::new();
        };
        if self.base_far_from([f64::from(b.x), f64::from(b.y), f64::from(b.z)]) <= LOAD_FAR {
            return Vec::new();
        }
        match l.block.as_ref().filter(|b| !b.trim().is_empty()) {
            Some(b) => vec![(
                b.strip_prefix("minecraft:").unwrap_or(b).to_owned(),
                FIRST_LOAD,
            )],
            None => Vec::new(),
        }
    }

    fn base_far_from(&self, me: [f64; 3]) -> f64 {
        let Some((_, base)) = self.base.as_ref() else {
            return 0.0;
        };
        let far = |x: i32, z: i32| (f64::from(x) - me[0]).hypot(f64::from(z) - me[2]);
        let near = [&base.tools, &base.scaffold].into_iter().flat_map(|s| {
            s.0.iter().map(|c| far(c[0], c[2])).chain(
                s.1.iter()
                    .map(|b| far((b.x + b.east) / 2, (b.z + b.south) / 2)),
            )
        });
        near.min_by(f64::total_cmp).unwrap_or(0.0)
    }

    /// The chests are too far off to go back to for a few blocks.
    pub(super) fn far_off(&self) -> bool {
        self.base_far() > FAR_BASE
    }

    /// Of a block the job needs `left` more of: that many, or a full load when the chests are far off.
    pub(super) fn load_of(&self, left: usize) -> u32 {
        full_load(self.base_far(), left, self.inv.free_player_slots() as usize)
    }

    pub(super) async fn end_trip(&mut self, tx_wire: &mut WireWriter, why: &str) -> Result<()> {
        // (leave to dig out through a build was for the way: the section held meanwhile goes on without it)
        self.world.let_out = false;
        self.close_container_if_open(tx_wire).await?;
        let Some(trip) = self.trip.take() else {
            return Ok(());
        };
        let base = self.base.as_ref().map(|b| b.1.clone());
        // what it carries now of each wanted and kept kind (the clicks include ones another bot beat it to)
        let have: Vec<(String, u32)> = base
            .iter()
            .flat_map(|b| b.want.iter().chain(b.keep.iter()))
            .map(|(k, _)| (k.clone(), self.inv.count_kind(k)))
            .collect();
        let mut unmet = Vec::new();
        if let Some(base) = base {
            // the dump chests are full: no dump trip for 10 minutes
            // (or as good as full: 50 s of clicks freed two slots, or five, and the bot went again and again)
            let stuffed = trip.dumped > 0
                && self.inv.free_player_slots() <= 8
                && self.inv.has_trip_dumpable(&self.trip_keep(&base));
            if stuffed || self.trip_dump_due(&base, false) {
                self.trip_unmet_until
                    .insert("dump".to_owned(), self.tick_num + 12_000);
                // (from far off for all bots of this Engine, and for longer: 29 of 31 trips over the 1,100 blocks from the S1 End
                // Portal, 5 minutes one way, ended at full chests, and each bot found that out for itself every 10 minutes)
                let far = self
                    .active_lease
                    .as_ref()
                    .and_then(|l| l.boxes.first())
                    .is_some_and(|b| {
                        self.base_far_from([f64::from(b.x), f64::from(b.y), f64::from(b.z)])
                            > FAR_BASE
                    });
                // (a bot between two sections does not know how far they are, and told no one: the 45 minutes ran out, and the
                // last two bots left the last section with 43 blocks to go, each up a new tower of 64)
                note_full(dump_key(&base), far && stuffed);
                unmet.push("dump".to_owned());
            }
            // the next look a minute later, then 2, 4, 8, 10: 47 of 64 bots came to a chest that was still being
            // filled, and dug stone by hand for the 10 minutes until the next look
            let short = self.trip_kinds(&base, false, false);
            let (until, now) = (&self.trip_unmet_until, self.tick_num);
            self.trip_unmet_wait
                .retain(|k, _| short.contains(k) || until.get(k).is_some_and(|t| *t > now));
            for k in short {
                let wait = self
                    .trip_unmet_wait
                    .get(&k)
                    .map_or(1200, |w| (w * 2).min(12_000));
                self.trip_unmet_wait.insert(k.clone(), wait);
                self.trip_unmet_until.insert(
                    k.clone(),
                    self.tick_num + next_look(&k, wait, self.tick_num - trip.started),
                );
                unmet.push(k);
            }
        }
        crate::ledger::emit(
            json!({"event":"trip_end","worker":self.name,"why":why,"reason":trip.reason,"secs":(self.tick_num - trip.started) / 20,
                   "clicks":trip.took,"dumped":trip.dumped,"unmet":unmet,"free":self.inv.free_player_slots(),"have":have}),
        );
        if !unmet.is_empty() {
            self.emit(BotEvent::Log(format!(
                "Base trip ({why}): still short of {}",
                unmet.join(", ")
            )));
        }
        self.stepper.clear_path();
        self.path_target = None;
        Ok(())
    }

    /// The containers (chest, trapped chest, barrel, shulker box) of one source: its chests and every
    /// container inside its areas, nearest first. None while an area is not loaded yet.
    pub(super) fn trip_containers(
        &self,
        src: &(Vec<[i32; 3]>, Vec<Box3>),
    ) -> Option<Vec<[i32; 3]>> {
        let mut out: Vec<[i32; 3]> = src.0.clone();
        for b in &src.1 {
            if !self.world.is_box_loaded(b) {
                return None;
            }
            for x in b.x..=b.east {
                for y in b.y..=b.top {
                    for z in b.z..=b.south {
                        let is_container = self.world.block_name(x, y, z).is_some_and(|n| {
                            matches!(n, "chest" | "trapped_chest" | "barrel")
                                || n.ends_with("shulker_box")
                        });
                        if is_container && !out.contains(&[x, y, z]) {
                            out.push([x, y, z]);
                        }
                    }
                }
            }
        }
        // the ones under a solid block last: they do not open, and each costs 20 s to find out
        let covered = |c: &[i32; 3]| {
            self.world.is_solid(c[0], c[1] + 1, c[2])
                && self
                    .world
                    .block_name(c[0], c[1], c[2])
                    .is_some_and(|n| n.ends_with("chest"))
                && !self
                    .world
                    .block_name(c[0], c[1] + 1, c[2])
                    .is_some_and(|n| n.ends_with("chest"))
        };
        let me = self.pose.xyz;
        out.sort_by(|a, b| {
            let d = |c: &[i32; 3]| {
                (f64::from(c[0]) - me[0]).powi(2)
                    + (f64::from(c[1]) - me[1]).powi(2)
                    + (f64::from(c[2]) - me[2]).powi(2)
            };
            covered(a)
                .cmp(&covered(b))
                .then(d(a).partial_cmp(&d(b)).unwrap_or(std::cmp::Ordering::Equal))
        });
        Some(out)
    }

    /// One tick of a base trip: dump into the dump chests, take tools and food from the tool chests and
    /// supply areas (the best tier there is), then keep blocks from the scaffold chests.
    pub(super) async fn step_trip(&mut self, tx_wire: &mut WireWriter) -> Result<()> {
        let Some(base) = self.base.as_ref().map(|b| b.1.clone()) else {
            self.trip = None;
            return Ok(());
        };
        let now = self.tick_num;
        let (stage, started, limit) = {
            let t = self.trip.as_ref().unwrap();
            (t.stage, t.started, t.limit)
        };
        if self.mine_out(tx_wire).await? {
            // (the way up does not count)
            let t = self.trip.as_mut().unwrap();
            t.started += 1;
            t.chest_since = 0;
            return Ok(());
        }
        if now >= started + limit {
            return self.end_trip(tx_wire, "timeout").await;
        }
        // the job is over and it is still down in the pit: a pillar up would stay there for good
        if !self.server_has_active_jobs
            && self.seen_active_job
            && self.active_lease.is_none()
            && self.active_suite.is_none()
            && now % 5 == 0
            && self.shut_in()
        {
            return self.end_trip(tx_wire, "job over").await;
        }
        if self.step_way_out(tx_wire).await? {
            self.trip.as_mut().unwrap().chest_since = 0;
            return Ok(());
        }
        if stage > 0
            && self
                .trip
                .as_ref()
                .is_some_and(|t| t.only == Some(TripPart::Dump))
        {
            return self.end_trip(tx_wire, "done").await;
        }
        let keep = self.trip_keep(&base);
        // what this stage still has to do, and from where
        let (kinds, src): (Vec<String>, (Vec<[i32; 3]>, Vec<Box3>)) = match stage {
            0 => {
                if !self.trip_dump_due(&base, true) {
                    (Vec::new(), (Vec::new(), Vec::new()))
                } else {
                    (vec!["dump".to_owned()], base.dump.clone())
                }
            }
            1 => (self.trip_kinds(&base, true, false), base.tools.clone()),
            2 => {
                let mut src = base.scaffold.clone();
                src.0.extend(base.tools.0.iter().copied());
                src.1.extend(base.tools.1.iter().copied());
                (self.trip_kinds(&base, true, true), src)
            }
            _ => return self.end_trip(tx_wire, "done").await,
        };
        let next_stage = |t: &mut Trip| {
            t.stage += 1;
            t.chests = None;
            t.idx = 0;
            t.chest_since = 0;
        };
        if kinds.is_empty() || (src.0.is_empty() && src.1.is_empty()) {
            self.close_container_if_open(tx_wire).await?;
            next_stage(self.trip.as_mut().unwrap());
            return Ok(());
        }
        if self.trip.as_ref().unwrap().chests.is_none() {
            match self.trip_containers(&src) {
                Some(c) => self.trip.as_mut().unwrap().chests = Some(c),
                None => {
                    // walk to the area until it is loaded
                    let b = src
                        .1
                        .iter()
                        .find(|b| !self.world.is_box_loaded(b))
                        .copied()
                        .unwrap_or(src.1[0]);
                    let at = ((b.x + b.east) / 2, b.top + 1, (b.z + b.south) / 2);
                    self.walk_or_climb(tx_wire, at, false).await?;
                    return Ok(());
                }
            }
        }
        let server = self
            .home
            .rsplit_once('/')
            .map_or_else(String::new, |h| h.0.to_owned());
        let (chest, since) = {
            let t = self.trip.as_mut().unwrap();
            let chests = t.chests.as_ref().unwrap();
            if t.idx >= chests.len() {
                next_stage(t);
                return self.close_container_if_open(tx_wire).await;
            }
            if t.chest_since == 0 {
                t.chest_since = now;
                t.chest_near = f64::MAX;
                if stage == 0 {
                    nearest_with_room(
                        t.chests.as_mut().unwrap(),
                        t.idx,
                        self.pose.xyz,
                        &self.name,
                        &server,
                    );
                }
            }
            let chests = t.chests.as_ref().unwrap();
            (chests[t.idx], t.chest_since)
        };
        let next_chest = |t: &mut Trip| {
            t.idx += 1;
            t.chest_since = 0;
            t.same_slot = (-1, 0);
        };
        // (as long as it gets nearer the time does not run: 90 blocks down a tower, one bot turned back halfway each time)
        let d: f64 = [0, 1, 2]
            .iter()
            .map(|i| (f64::from(chest[*i]) + 0.5 - self.pose.xyz[*i]).abs())
            .sum();
        let t = self.trip.as_mut().unwrap();
        let since = if d < t.chest_near - 1.0 {
            let first = t.chest_near == f64::MAX;
            t.chest_near = d;
            if !first && now > since + 40 && d > 6.0 {
                t.chest_since = now - 40;
            }
            t.chest_since
        } else {
            since
        };
        // a chest it cannot get to or open in 20 s is passed over
        if now >= since + 400 {
            self.close_container_if_open(tx_wire).await?;
            self.lease_chest_open_tick = 0;
            next_chest(self.trip.as_mut().unwrap());
            return Ok(());
        }
        // (the time for a chest starts when the bot is down where the chests are)
        let schem = self.world.built.is_some() && self.active_lease.is_some();
        let off = (chest[0] as f64 + 0.5 - self.pose.xyz[0])
            .hypot(chest[2] as f64 + 0.5 - self.pose.xyz[2])
            > 3.0;
        if schem
            && off
            && now > since + 40
            && self
                .way_home(tx_wire, (chest[0], chest[1], chest[2]))
                .await?
        {
            self.trip.as_mut().unwrap().chest_since += 1;
            return Ok(());
        }
        if !self.ensure_chest_open(tx_wire, chest).await? {
            let d = [0, 1, 2].map(|i| {
                f64::from(chest[i]) + 0.5 - self.pose.xyz[i] - if i == 1 { 1.62 } else { 0.0 }
            });
            // (or right over it: in a hole under the floor it waited 20 s at each of the chests above its head)
            let far = d[0].hypot(d[2]) > 3.0 || d[0].hypot(d[1]).hypot(d[2]) > 3.9;
            if now > since + 100 && far && !self.stepper.has_path() {
                // no way there on foot (down in the pit it was digging or filling, or the build closed round it)
                if let Some(plan) = self
                    .world
                    .built
                    .clone()
                    .filter(|_| self.active_lease.is_some())
                {
                    if self.walled_in(tx_wire, &plan).await? {
                        return Ok(());
                    }
                }
                self.world.let_out = now > since + 160;
                self.unstick_toward(tx_wire, chest, true, false).await?;
            }
            return Ok(());
        }
        if now < self.trip.as_ref().unwrap().click_cd {
            return Ok(());
        }
        if self.server_quiet() {
            // (a click without an answer counts toward 'no room in this chest')
            self.trip.as_mut().unwrap().chest_since += 1;
            return Ok(());
        }
        let carried = self.inv.count_player_items();
        if let Some((before, at)) = self.trip.as_ref().unwrap().carried_at_click {
            if carried == before && now < at + 10 {
                return Ok(());
            }
            self.trip.as_mut().unwrap().carried_at_click = None;
        }
        if stage > 0 && kinds.iter().any(|k| k.ends_with("_bucket")) {
            if let Some((cid, sid, slot)) = self.inv.empty_bucket_back(&keep) {
                let t = self.trip.as_mut().unwrap();
                t.same_slot = if t.same_slot.0 == slot {
                    (slot, t.same_slot.1 + 1)
                } else {
                    (slot, 1)
                };
                if t.same_slot.1 < 5 {
                    t.click_cd = now + 3;
                    t.carried_at_click = Some((carried, now));
                    return tx_wire
                        .send(
                            SB_CONTAINER_CLICK,
                            &encode_container_quick_move(cid as i32, sid, slot),
                        )
                        .await;
                }
            }
        }
        let pick = if stage == 0 {
            self.inv.trip_dump_slot(&keep)
        } else {
            self.inv.best_container_take(&kinds)
        };
        let Some((cid, sid, slot, name)) = pick else {
            if stage == 0 && self.inv.has_trip_dumpable(&keep) {
                if let Ok(mut full) = FULL.lock() {
                    full.insert((server.clone(), chest), now_ms() + 600_000);
                }
            }
            self.close_container_if_open(tx_wire).await?;
            self.lease_chest_open_tick = 0;
            // most of a load of the job's blocks, and the next chest is far off: to work with it. (Filling a sea, half of
            // the way to the chests was for the last stack or two.)
            let laden = stage > 0
                && kinds.iter().all(|k| {
                    self.job_need.iter().any(|n| n.0 == *k) && self.inv.count_kind(k) >= LADEN
                });
            let me = self.pose.xyz;
            let t = self.trip.as_mut().unwrap();
            next_chest(t);
            let near = t
                .chests
                .as_ref()
                .and_then(|c| c.get(t.idx))
                .is_some_and(|c| (f64::from(c[0]) - me[0]).hypot(f64::from(c[2]) - me[2]) <= 12.0);
            if laden && !near {
                next_stage(t);
            }
            return Ok(());
        };
        let t = self.trip.as_mut().unwrap();
        // the same slot clicked 5 times did not move (no room): next chest
        t.same_slot = if t.same_slot.0 == slot {
            (slot, t.same_slot.1 + 1)
        } else {
            (slot, 1)
        };
        if t.same_slot.1 >= 5 {
            next_chest(t);
            self.lease_chest_open_tick = 0;
            return self.close_container_if_open(tx_wire).await;
        }
        t.click_cd = now + 3;
        t.carried_at_click = Some((carried, now));
        if std::env::var_os("MANHATTAN_TRIP_TRACE").is_some() || stage > 0 {
            let counts: Vec<(String, u32)> = kinds
                .iter()
                .map(|k| (k.clone(), self.inv.count_kind(k)))
                .collect();
            crate::ledger::emit(
                json!({"event":"trip_click","worker":self.name,"stage":stage,"item":name,"slot":slot,"chest":chest,
                       "counts":counts,"carried":carried,"state":sid}),
            );
        }
        if stage == 0 {
            t.dumped += 1;
        } else {
            t.took.push(name.to_owned());
        }
        // full, and the dump chests took nothing: junk goes into the chest in the tool's place
        let mut swap = (stage > 0)
            .then(|| self.inv.trip_swap_slot(&keep))
            .flatten();
        if stage > 0 && name.ends_with("_bucket") {
            match self.inv.empty_bucket_to_swap() {
                Some(Ok(hb)) => swap = Some(hb),
                Some(Err(from)) if self.inv.free_player_slots() == 0 => {
                    // into the hotbar first
                    return tx_wire
                        .send(
                            SB_CONTAINER_CLICK,
                            &encode_container_swap(cid as i32, sid, from, 8),
                        )
                        .await;
                }
                _ => {}
            }
        }
        // (full of what its section takes no more of: four trips on end brought no bucket)
        if schem && stage > 0 && swap.is_none() && self.inv.free_player_slots() <= 1 {
            let none = HashSet::new();
            let wants = self.active_lease.as_ref().map_or(&none, |l| l.job.wants());
            let kept = |n: &str| {
                wants.contains(n)
                    || keep
                        .iter()
                        .any(|(k, _)| k.strip_prefix("minecraft:").unwrap_or(k) == n)
            };
            match self.inv.spare_to_swap(kept) {
                Some(Ok(hb)) => swap = Some(hb),
                Some(Err(from)) if self.inv.free_player_slots() == 0 => {
                    return tx_wire
                        .send(
                            SB_CONTAINER_CLICK,
                            &encode_container_swap(cid as i32, sid, from, 8),
                        )
                        .await;
                }
                _ => {}
            }
        }
        let click = match swap {
            Some(hb) => encode_container_swap(cid as i32, sid, slot, hb),
            None => encode_container_quick_move(cid as i32, sid, slot),
        };
        tx_wire.send(SB_CONTAINER_CLICK, &click).await?;
        // whole stacks of what the job places, several in one go (one every 3 ticks, a full load took 5 s)
        if fast() && stage > 0 && swap.is_none() {
            let kind = name.to_owned();
            let want = self
                .job_need
                .iter()
                .find(|n| n.0 == kind)
                .map_or(0, |n| n.1);
            let mut have = self.inv.count_kind(&kind) + 64;
            let mut room = self.inv.free_player_slots().saturating_sub(1);
            self.inv.asked_for(slot);
            for _ in 1..STACKS_AT_ONCE {
                if have + 64 > want || room == 0 {
                    break;
                }
                let Some((cid, sid, slot, more)) =
                    self.inv.best_container_take(std::slice::from_ref(&kind))
                else {
                    break;
                };
                if more != kind {
                    break;
                }
                tx_wire
                    .send(
                        SB_CONTAINER_CLICK,
                        &encode_container_quick_move(cid as i32, sid, slot),
                    )
                    .await?;
                self.inv.asked_for(slot);
                have += 64;
                room -= 1;
            }
        }
        Ok(())
    }

    /// With many bots: lets the path to a chest end in this bot's own cell of those within reach of it. All paths ended in
    /// the same one, and of 64 bots there up to 8 were crushed (the server hurts players with 24 others in their box).
    pub(super) fn spread_at(&mut self, chest: (i32, i32, i32)) {
        let Some(&end) = self.stepper.waypoints.back() else {
            return;
        };
        if many_bots() {
            let more = way_to_own_place(
                &self.world,
                end,
                chest,
                self.name.bytes().fold(0usize, |h, b| {
                    h.wrapping_mul(31).wrapping_add(usize::from(b))
                }),
            );
            self.stepper.waypoints.extend(more);
        }
    }

    pub(super) async fn ensure_chest_open(
        &mut self,
        tx_wire: &mut WireWriter,
        cpos: [i32; 3],
    ) -> Result<bool> {
        let ex = self.pose.xyz[0];
        let ey = self.pose.xyz[1] + 1.62;
        let ez = self.pose.xyz[2];
        let cx = f64::from(cpos[0]) + 0.5;
        let cy = f64::from(cpos[1]) + 0.5;
        let cz = f64::from(cpos[2]) + 0.5;
        let d2 = (cx - ex).powi(2) + (cy - ey).powi(2) + (cz - ez).powi(2);
        if d2 > 3.9 * 3.9 {
            self.close_container_if_open(tx_wire).await?;
            let chest = (cpos[0], cpos[1], cpos[2]);
            let under_way = self.stepper.has_path() && self.path_target == Some(chest);
            self.walk_toward(chest);
            if !under_way {
                self.spread_at(chest);
            }
            return Ok(false);
        }
        if many_bots()
            && self.stepper.has_path()
            && self.path_target == Some((cpos[0], cpos[1], cpos[2]))
        {
            // on to its own place at the chest
            return Ok(false);
        }
        self.stepper.clear_path();
        if self.inv.open_container_id().is_some() {
            // open, but read it only once its contents are in
            return Ok(self.inv.open_container_loaded());
        }
        let last_open = self
            .active_suite
            .as_ref()
            .map_or(self.lease_chest_open_tick, |s| s.chest_open_sent_tick);
        if last_open == 0 || self.tick_num >= last_open + 15 {
            let (yaw, pitch) = look_at(ex, ey, ez, cx, cy + 0.3, cz);
            self.pose.angles = [yaw, pitch];
            self.block_seq += 1;
            tx_wire
                .send(
                    SB_USE_ITEM_ON,
                    &encode_use_item_on(
                        0,
                        cpos[0],
                        cpos[1],
                        cpos[2],
                        Direction::Up,
                        [0.5, 1.0, 0.5],
                        false,
                        false,
                        self.block_seq,
                    ),
                )
                .await?;
            tx_wire.send(SB_PUNCH, &[]).await?;
            if let Some(s) = &mut self.active_suite {
                s.chest_open_sent_tick = self.tick_num;
            } else {
                self.lease_chest_open_tick = self.tick_num;
            }
        }
        Ok(false)
    }
}

/// Chests farther off than this are not gone back to for a few blocks.
const FAR_BASE: f64 = 150.0;
/// For water farther off than this they set off with `FIRST_LOAD`. (Most sections of the S1 Airport are 80 to 150 off.)
const LOAD_FAR: f64 = 50.0;
/// Blocks taken along to water that far off: more than a bot's share of the S1 jobs' seas, and room for drops.
const FIRST_LOAD: u32 = 640;

/// Ticks until a bot looks again for what a trip of `took` ticks did not find. (The chests of the S1 End Portal are 5 minutes
/// off: a bot without a pickaxe was hardly back at its section when it set off again, dug nothing, and held it for 44 minutes.)
/// Without a tool it can dig by hand meanwhile; without blocks to place it can do nothing, and looks again soon.
fn next_look(kind: &str, wait: u64, took: u64) -> u64 {
    if crate::inventory::tool_category(kind).is_some() {
        wait.max(took * 4)
    } else {
        wait
    }
}

/// Ticks a trip may take: 5 minutes, and for the way there half as long again as at a normal walk. (The chests of the S1
/// End Portal are 1,100 blocks off: at the speed of a normal client a bot turned back 29 s before it was there.)
fn trip_limit(far: f64) -> u64 {
    6000 + (far * 7.0) as u64
}

/// How long far bots leave dump chests alone that one of them found full. Their drops stay on the ground meanwhile, as they
/// do for a bot with full pockets and no dump chest.
const FULL_DUMP: Duration = Duration::from_secs(45 * 60);

/// The dump chests found full, and until when.
fn full_dumps() -> &'static std::sync::Mutex<HashMap<String, Instant>> {
    static FULL: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Instant>>> =
        std::sync::OnceLock::new();
    FULL.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn dump_key(base: &BasePlan) -> String {
    format!("{} {:?}", super::server_here(), base.dump)
}

/// These dump chests were found full. `first`: also when no bot had said so before.
fn note_full(key: String, first: bool) {
    if let Ok(mut m) = full_dumps().lock() {
        if first || m.contains_key(&key) {
            m.insert(key, Instant::now() + FULL_DUMP);
        }
    }
}

fn dump_is_full(base: &BasePlan) -> bool {
    full_dumps()
        .lock()
        .is_ok_and(|m| !m.is_empty() && m.get(&dump_key(base)).is_some_and(|t| *t > Instant::now()))
}

/// Blocks to fetch. From chests more than `FAR_BASE` off as many as there is room for, with four slots left over: the
/// sections after this one need them too.
fn full_load(far: f64, left: usize, slots: usize) -> u32 {
    let most = slots.saturating_sub(4).max(1) * 64;
    let want = if far > FAR_BASE {
        most
    } else {
        left.min(slots.max(1) * 64)
    };
    u32::try_from(want).unwrap_or(u32::MAX).max(1)
}

fn eye_to_bed(me: [f64; 3], bed: [i32; 3]) -> f64 {
    (f64::from(bed[0]) + 0.5 - me[0])
        .hypot(f64::from(bed[1]) + 0.3 - (me[1] + 1.62))
        .hypot(f64::from(bed[2]) + 0.5 - me[2])
}

/// Near enough for the server: 3 blocks to each side and 2 up or down, less than the arm reaches. (Clicked from 3.9 away a bed
/// was "too far away" and set nothing: 12 of 16 bots had no respawn point, came back at the start point after a death and met the
/// same skeletons again. S1 End Portal)
fn at_bed(me: [f64; 3], bed: [i32; 3]) -> bool {
    (f64::from(bed[0]) + 0.5 - me[0]).abs() <= 2.9
        && (f64::from(bed[2]) + 0.5 - me[2]).abs() <= 2.9
        && (f64::from(bed[1]) - me[1]).abs() <= 1.9
        && eye_to_bed(me, bed) <= 3.9
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bed_is_used_from_where_the_server_takes_it() {
        let bed = [3462, 69, 1060];
        assert!(at_bed([3464.5, 69.0, 1062.5], bed) && at_bed([3463.5, 68.0, 1060.5], bed));
        // in reach of the arm, but the server says too far away: no respawn point, no sleep
        assert!(
            eye_to_bed([3466.0, 69.0, 1060.5], bed) < 3.9 && !at_bed([3466.0, 69.0, 1060.5], bed)
        );
        assert!(!at_bed([3462.5, 72.0, 1061.5], bed));
    }

    #[test]
    fn a_dump_known_as_full_is_noted_again_by_any_bot() {
        let until = |k: &str| full_dumps().lock().unwrap().get(k).copied();
        note_full("test near".into(), false);
        assert!(until("test near").is_none());
        note_full("test far".into(), true);
        let was = until("test far").unwrap();
        std::thread::sleep(Duration::from_millis(5));
        note_full("test far".into(), false);
        assert!(until("test far").unwrap() > was);
    }

    #[test]
    fn a_far_base_gets_more_time_and_a_full_load() {
        assert_eq!(trip_limit(0.0), 6000);
        // no pickaxe there: beside the chests it looks again after a minute, 5.5 minutes off it has time to dig in between
        assert_eq!(
            (
                next_look("diamond_pickaxe", 1200, 100),
                next_look("diamond_pickaxe", 1200, 6600)
            ),
            (1200, 26_400)
        );
        assert_eq!(next_look("dirt", 1200, 6600), 1200);
        // 1,100 blocks at 0.2 a tick are 5,500 ticks
        assert!(trip_limit(1100.0) >= 6000 + 5500);
        assert_eq!(full_load(50.0, 100, 28), 100);
        assert_eq!(full_load(50.0, 5000, 28), 28 * 64);
        assert_eq!(full_load(1100.0, 100, 28), 24 * 64);
        assert_eq!(full_load(1100.0, 100, 0), 64);
    }

    #[test]
    fn dumps_on_its_own_floor_and_not_into_a_full_chest() {
        let mut chests: Vec<[i32; 3]> = (0..60)
            .map(|i| [900 + i % 20, 70 + 4 * (i / 20), 900])
            .collect();
        let me = [901.5, 74.0, 901.5];
        nearest_with_room(&mut chests, 0, me, "T001", "here");
        let first = chests[0];
        assert_eq!(first[1], 74, "{first:?}");
        FULL.lock()
            .unwrap()
            .extend((900..920).map(|x| (("here".to_owned(), [x, 74, 900]), now_ms() + 60_000)));
        nearest_with_room(&mut chests, 1, me, "T001", "here");
        assert_ne!(chests[1][1], 74, "{:?}", chests[1]);
        assert_eq!(chests.iter().collect::<HashSet<_>>().len(), 60);
    }
}
