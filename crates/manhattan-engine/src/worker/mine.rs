//! Strip mines (docs/FLEET.md, "Strip mines"): the way in and out slab by slab, digging a branch block by block from
//! its face, and taking the ore that comes to light. A bot knows the ore in the rock around it, as every client does:
//! it takes only what it can see from where it stands.

use super::jobs::sees;
use super::tunnel::{dist, off};
use super::*;
use crate::fleet::TunnelGrant;

type Cell = (i32, i32, i32);

/// How far from its section a vein is followed.
const VEIN: i32 = 3;
/// So long on one leg of the way: another way is tried, then the section is handed back.
const LEG_HELP: u64 = 300;
const LEG_LOST: u64 = 900;
/// So many ticks in a row with nothing dug or placed: the general digging step has a try, or a branch ends there.
const IDLE: u64 = 300;
/// So many ticks in one section with nothing dug, for water or a cave: the branch ends there.
const STUCK: u64 = 900;
/// So many plugs set in one cell that did not stay (a squid swims in it, or the water has washed it out).
const REFUSED: u32 = 3;

const SIDES: [Cell; 6] = [
    (0, 1, 0),
    (1, 0, 0),
    (-1, 0, 0),
    (0, 0, 1),
    (0, 0, -1),
    (0, -1, 0),
];

#[derive(Debug, Default)]
pub(super) struct Mine {
    ores: Vec<String>,
    /// The section itself, without the ore added to it.
    pub(super) own: Vec<Box3>,
    /// From the entrance to the section.
    route: Vec<Cell>,
    /// Ore it has seen and taken on.
    found: HashSet<Cell>,
    /// Ticks in a row with nothing dug or placed.
    idle: u64,
    /// Ticks without a block dug, in all.
    stuck: u64,
    plugs: HashMap<Cell, u32>,
    /// Times the bot died at it.
    died: u32,
    /// Times it came to it, 5 s or more apart, and the last one.
    came: u32,
    came_at: u64,
}

impl Mine {
    pub(super) fn new(g: &TunnelGrant) -> Self {
        Self {
            ores: g
                .ores
                .iter()
                .map(|o| o.trim().trim_start_matches("minecraft:").to_owned())
                .collect(),
            own: g.boxes.iter().map(|b| Box3::from_bounds(*b)).collect(),
            route: g.route.iter().map(|c| (c[0], c[1], c[2])).collect(),
            ..Self::default()
        }
    }
}

/// A branch, one wide: the bot turns back in it where it does not get on. (Every bot needs the shaft and the corridors.)
fn narrow(own: &[Box3]) -> bool {
    own.iter().all(|b| b.x == b.east || b.z == b.south)
}

/// On the height of one of these boxes: 2 up or down at most, the next level is 4 off.
pub(super) fn level(boxes: &[Box3], c: Cell, within: i32) -> bool {
    boxes
        .iter()
        .any(|b| (c.1 - b.y).abs() <= 2 && off(std::slice::from_ref(b), c) <= within)
}

/// Ore that another level walks on, or that is all there is between this floor and what is open below. (Two levels took
/// the vein between them, and nobody got along the upper corridor any more.)
fn carries(world: &World, own: &[Box3], c: Cell) -> bool {
    let open = |y: i32| !world.is_solid(c.0, y, c.2);
    let f = floor(own, c);
    if c.1 < f {
        open(c.1 - 1)
    } else {
        c.1 > f + 1 && open(c.1 + 1) && open(c.1 + 2)
    }
}

fn beside(c: Cell, d: Cell) -> Cell {
    (c.0 + d.0, c.1 + d.1, c.2 + d.2)
}

/// The floor of the section beside this cell.
fn floor(own: &[Box3], c: Cell) -> i32 {
    own.iter()
        .min_by_key(|b| {
            (b.x - c.0).max(c.0 - b.east).max(0) + (b.z - c.2).max(c.2 - b.south).max(0)
        })
        .map_or(i32::MIN, |b| b.y)
}

/// Whether an eye there sees a face of this block: what a player could aim at.
fn visible(world: &World, eye: [f64; 3], c: Cell) -> bool {
    let mid = [
        f64::from(c.0) + 0.5,
        f64::from(c.1) + 0.5,
        f64::from(c.2) + 0.5,
    ];
    SIDES.into_iter().any(|d| {
        let step = [f64::from(d.0), f64::from(d.1), f64::from(d.2)];
        // (a face turned away, or one with rock on it)
        if (0..3).map(|k| (eye[k] - mid[k]) * step[k]).sum::<f64>() <= 0.5 {
            return false;
        }
        let n = beside(c, d);
        if !world
            .info(n.0, n.1, n.2)
            .is_some_and(|b| b.is_air() || b.is_fluid())
        {
            return false;
        }
        [
            (0.0, 0.0),
            (0.35, 0.35),
            (-0.35, 0.35),
            (0.35, -0.35),
            (-0.35, -0.35),
        ]
        .into_iter()
        .any(|(u, v)| {
            let mut p = [0, 1, 2].map(|k| mid[k] + step[k] * 0.52);
            let mut free = (0..3).filter(|k| step[*k] == 0.0);
            p[free.next().unwrap()] += u;
            p[free.next().unwrap()] += v;
            sees(world, eye, p)
        })
    })
}

/// When the leg to `goal` began, and whether it is a new one. A fight or a breath of air on the way stops its clock.
/// (It set the clock back, and a bot that had to come up for air every 15 s was never late.)
fn leg_began(leg: (Cell, u64), goal: Cell, now: u64, paused: u64) -> (u64, bool) {
    if leg.0 != goal || leg.1 == 0 || paused > 1200 {
        (now, true)
    } else {
        (leg.1 + paused, false)
    }
}

/// How many cells of the way `have` lie on the way `want`, counted from the entrance.
fn shared(have: &[Cell], want: &[Cell]) -> usize {
    have.iter().zip(want).take_while(|(a, b)| a == b).count()
}

impl WorkerState {
    fn eye(&self) -> [f64; 3] {
        [self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]]
    }

    /// It got to no section from here. The second time in one place it is shut in, and asks for no other for ten minutes.
    /// (Between two plugs under a lake one took section after section, four minutes each, also the last one of the job,
    /// for which 255 waited.) Meanwhile it tries to bring out what it carries.
    pub(super) fn stranded_at(&mut self, feet: Cell) {
        self.stranded = match self.stranded {
            Some((at, n)) if dist(at, feet) < 24.0 => Some((at, n + 1)),
            _ => Some((feet, 1)),
        };
        if let Some((at, n)) = self.stranded.filter(|s| s.1 >= 2) {
            crate::ledger::emit(
                json!({"event":"stranded","worker":self.name,"pos":self.pose.xyz,"at":at,"times":n}),
            );
            self.rest_until = self.tick_num + 12_000;
            self.mine_haul = true;
        }
    }

    /// The bot died where it is: at its branch, or on the way there.
    pub(super) fn mine_died(&mut self) {
        let at = self.pose.block_pos();
        if let Some(m) = self
            .active_lease
            .as_mut()
            .and_then(|l| l.tunnel.as_mut())
            .and_then(|t| t.mine.as_mut())
        {
            if off(&m.own, at) <= 16 {
                m.died += 1;
            }
        }
        // (it comes back up in the open and goes in by the entrance: on the way it had, two bots dived for it into the
        // pond over the mine for half an hour)
        self.mine_way.clear();
    }

    /// A branch it died at twice is left. (Beside a spawner's room one bot came back sixteen times.)
    pub(super) async fn mine_deadly(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let deadly = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .and_then(|t| t.mine.as_ref())
            .is_some_and(|m| m.died >= 2 && narrow(&m.own));
        if deadly {
            self.tunnel_give_up(tx, "branch left: mobs killed the bot there twice")
                .await?;
        }
        Ok(deadly)
    }

    /// Ore of the wanted kinds that it sees now, beside the open part of its section or behind ore already taken.
    fn uncover_ore(&mut self) {
        let eye = self.eye();
        let Some(m) = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .and_then(|t| t.mine.as_ref())
        else {
            return;
        };
        if m.ores.is_empty() {
            return;
        }
        let mut new: Vec<Cell> = Vec::new();
        let own = m.own.iter().flat_map(|b| {
            let (x0, x1) = (
                (eye[0] as i32 - 7).max(b.x),
                (eye[0] as i32 + 7).min(b.east),
            );
            let (z0, z1) = (
                (eye[2] as i32 - 7).max(b.z),
                (eye[2] as i32 + 7).min(b.south),
            );
            (x0..=x1).flat_map(move |x| {
                (z0..=z1).flat_map(move |z| (b.y..=b.top).map(move |y| (x, y, z)))
            })
        });
        for at in own.chain(m.found.iter().copied()) {
            if self.world.is_solid(at.0, at.1, at.2) {
                continue;
            }
            for d in SIDES {
                let c = beside(at, d);
                // (one deep in the floor at most: out of a hole of two nobody walks, and 11 bots stood in theirs)
                let pit = c.1 < floor(&m.own, c) - 1;
                if m.found.contains(&c)
                    || new.contains(&c)
                    || off(&m.own, c) == 0
                    || off(&m.own, c) > VEIN
                    || pit
                    || carries(&self.world, &m.own, c)
                {
                    continue;
                }
                let ore = self
                    .world
                    .block_name(c.0, c.1, c.2)
                    .is_some_and(|n| m.ores.iter().any(|o| o == n));
                if ore
                    && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
                    && dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= 7.0
                    && visible(&self.world, eye, c)
                {
                    new.push(c);
                }
            }
        }
        if new.is_empty() {
            return;
        }
        crate::ledger::emit(
            json!({"event":"ore_seen","worker":self.name,"cells":new,"pos":self.pose.xyz}),
        );
        self.take_on(
            new.iter()
                .map(|c| Box3::from_bounds([c.0, c.1, c.2, c.0, c.1, c.2]))
                .collect(),
        );
        self.tunnel().mine.as_mut().unwrap().found.extend(new);
    }

    /// Blocks beside its section that it digs as well.
    fn take_on(&mut self, boxes: Vec<Box3>) {
        if let Some(d) = &mut self.world.dig_only {
            d.extend(boxes.iter().copied());
        }
        let l = self.active_lease.as_mut().unwrap();
        l.assignment.allowed.extend(boxes.iter().copied());
        l.boxes.extend(boxes);
    }

    /// Digs a section of a strip mine: the nearest block it can see and reach, or a step on to where it can. False: no
    /// such section, nothing left, or nothing that works (the general step plugs water, reports, and so on).
    pub(super) async fn step_mine(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let now = self.tick_num;
        let Some(l) = self.active_lease.as_ref() else {
            return Ok(false);
        };
        if l.tunnel.as_ref().is_none_or(|t| t.mine.is_none()) || now_ms() >= l.assignment.expires_ms
        {
            return Ok(false);
        }
        if self.pending_break.is_none() || now % 4 == 0 {
            self.uncover_ore();
        }
        // here again and again: it falls out through a hole in the floor (every 21 s for 8 minutes). That one first
        let came = self.tunnel().mine.as_ref().unwrap().came;
        if came >= 15 {
            self.tunnel_give_up(
                tx,
                "no way on foot to the tunnel section: out of it again and again",
            )
            .await?;
            return Ok(true);
        }
        if came >= 3 && self.pending_break.is_none() && self.mine_floor(tx).await? {
            return Ok(true);
        }
        let eye = self.eye();
        let l = self.active_lease.as_ref().unwrap();
        let m = l.tunnel.as_ref().unwrap().mine.as_ref().unwrap();
        if m.stuck > STUCK {
            self.tunnel_give_up(tx, "branch left: water or a cave in the way")
                .await?;
            return Ok(true);
        }
        let m = self.tunnel().mine.as_mut().unwrap();
        m.stuck += 1;
        m.idle += 1;
        let l = self.active_lease.as_ref().unwrap();
        let m = l.tunnel.as_ref().unwrap().mine.as_ref().unwrap();
        if m.idle > IDLE {
            if m.idle == IDLE + 1 {
                crate::ledger::emit(
                    json!({"event":"mine_idle","worker":self.name,"pos":self.pose.xyz,"section":l.chunk_key}),
                );
            }
            if narrow(&m.own) {
                self.tunnel_give_up(tx, "branch left: no way on").await?;
                return Ok(true);
            }
            return Ok(false);
        }
        let todo: Vec<Cell> = clear_candidates(&self.world, &l.boxes, &[], None, &l.skipped, false)
            .into_iter()
            .map(|c| (c.0, c.1, c.2))
            .filter(|c| {
                SIDES.into_iter().any(|d| {
                    let n = beside(*c, d);
                    !self.world.is_solid(n.0, n.1, n.2)
                })
            })
            .collect();
        if todo.is_empty() {
            let rest = m
                .own
                .iter()
                .flat_map(|b| {
                    (b.x..=b.east).flat_map(move |x| {
                        (b.z..=b.south).flat_map(move |z| (b.y..=b.top).map(move |y| (x, y, z)))
                    })
                })
                .any(|c| {
                    self.world.is_solid(c.0, c.1, c.2)
                        && !l.skipped.contains(&c)
                        && !self.world.is_kept(c.0, c.1, c.2)
                        && !self
                            .world
                            .info(c.0, c.1, c.2)
                            .is_some_and(|b| b.is_unbreakable())
                });
            return if rest {
                self.mine_stuck(tx).await
            } else {
                Ok(false)
            };
        }
        let far = |c: &Cell| dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2);
        let keep = self
            .pending_break
            .as_ref()
            .map(|p| p.pos)
            .filter(|c| todo.contains(c) && far(c) <= 5.0);
        let target = keep.or_else(|| {
            let mut near: Vec<Cell> = todo
                .iter()
                .copied()
                .filter(|c| far(c) <= dig_reach())
                .collect();
            near.sort_by(|a, b| far(a).total_cmp(&far(b)).then(b.1.cmp(&a.1)));
            near.into_iter().find(|c| visible(&self.world, eye, *c))
        });
        if let Some(c) = target {
            match self.drive_break(tx, c).await? {
                DigResult::Breaking | DigResult::Done => {
                    self.mine_haul = true;
                    let m = self.tunnel().mine.as_mut().unwrap();
                    m.idle = 0;
                    m.stuck = m.stuck.saturating_sub(1);
                    let l = self.active_lease.as_mut().unwrap();
                    l.progress_tick = now;
                    l.held_skip_tick = now;
                    self.chase = None;
                    self.target_since = None;
                    return Ok(true);
                }
                DigResult::Unbreakable => {
                    self.active_lease.as_mut().unwrap().skipped.insert(c);
                    return Ok(true);
                }
                // (a step of its own into the branch; the general step would dig what the bot does not see)
                DigResult::OutOfReach => {}
                _ => return self.mine_stuck(tx).await,
            }
        }
        if self.stepper.has_path() {
            return Ok(true);
        }
        if now % 5 != 0 {
            return Ok(true);
        }
        // on to the nearest place it sees one of them from
        let area: Vec<Box3> = self
            .active_lease
            .as_ref()
            .unwrap()
            .tunnel
            .as_ref()
            .unwrap()
            .area()
            .iter()
            .chain(&self.active_lease.as_ref().unwrap().boxes)
            .copied()
            .collect();
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let goal = |x: i32, y: i32, z: i32| {
            let e = [f64::from(x) + 0.5, f64::from(y) + 1.62, f64::from(z) + 0.5];
            off(&area, (x, y, z)) == 0
                && todo.iter().any(|c| {
                    dist_to_block(e[0], e[1], e[2], c.0, c.1, c.2) <= dig_reach() - 0.3
                        && visible(&self.world, e, *c)
                })
        };
        // on the edge of a stair it sees less than from the middle of its cell
        let edge = (eye[0] - f64::from(start.0) - 0.5)
            .abs()
            .max((eye[2] - f64::from(start.2) - 0.5).abs())
            > 0.2
            || self.pose.block_pos().1 != start.1;
        let path = if edge && goal(start.0, start.1, start.2) {
            Some(vec![start])
        } else {
            movement::find_path(
                &self.world,
                start,
                |x, y, z| (x, y, z) != start && goal(x, y, z),
                |_, _, _| 0,
                2_500,
            )
        };
        match path {
            Some(p) if p.last().is_some_and(|c| goal(c.0, c.1, c.2)) => {
                self.stepper.set_path(p);
                self.path_target = None;
                Ok(true)
            }
            _ => {
                // ore round a corner, out of sight from anywhere it can stand: a player leaves it too
                let l = self.active_lease.as_mut().unwrap();
                let own = &l.tunnel.as_ref().unwrap().mine.as_ref().unwrap().own;
                let ore: Vec<Cell> = todo.iter().copied().filter(|c| off(own, *c) > 0).collect();
                let left = ore.len();
                l.skipped.extend(ore);
                if left > 0 {
                    crate::ledger::emit(
                        json!({"event":"ore_left","worker":self.name,"count":left,"pos":self.pose.xyz}),
                    );
                }
                if left > 0 || self.mine_stuck(tx).await? {
                    return Ok(true);
                }
                if now % 40 == 0 {
                    crate::ledger::emit(
                        json!({"event":"mine_no_view","worker":self.name,"pos":self.pose.xyz,"start":start,"todo":todo.len(),"first":todo[0]}),
                    );
                }
                Ok(true)
            }
        }
    }

    /// A block of its strip mine within reach that it does not see from here.
    pub(super) fn mine_unseen(&self, c: Cell) -> bool {
        let eye = self.eye();
        self.active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .is_some_and(|t| t.mine.is_some())
            && dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= dig_reach()
            && !visible(&self.world, eye, c)
    }

    /// Something is in the way of the digging: water, a gap in the floor, or a plug left in the part before. False: the
    /// general step may try. (Not in a branch: it looked for a way round, 77 cells through the next one.)
    async fn mine_stuck(&mut self, tx: &mut WireWriter) -> Result<bool> {
        if self.mine_wet(tx).await? || self.mine_floor(tx).await? || self.mine_plug() {
            return Ok(true);
        }
        Ok(narrow(&self.tunnel().mine.as_ref().unwrap().own))
    }

    /// Blocks that stand in the dug part right before the section, dry ones: a bot closed water there that is gone now.
    fn mine_plug(&mut self) -> bool {
        let l = self.active_lease.as_ref().unwrap();
        let t = l.tunnel.as_ref().unwrap();
        let own = &t.mine.as_ref().unwrap().own;
        let mut new: Vec<Box3> = Vec::new();
        for b in t.area() {
            for o in own {
                for x in (o.x - VEIN).max(b.x)..=(o.east + VEIN).min(b.east) {
                    for z in (o.z - VEIN).max(b.z)..=(o.south + VEIN).min(b.south) {
                        for y in (o.y - VEIN).max(b.y)..=(o.top + VEIN).min(b.top) {
                            let c = Box3::from_bounds([x, y, z, x, y, z]);
                            if self.world.is_solid(x, y, z)
                                && off(&l.boxes, (x, y, z)) > 0
                                && !self.world.touches_fluid_side_or_top(x, y, z)
                                && !new.contains(&c)
                            {
                                new.push(c);
                            }
                        }
                    }
                }
            }
        }
        if new.is_empty() {
            return false;
        }
        crate::ledger::emit(
            json!({"event":"mine_plug","worker":self.name,"pos":self.pose.xyz,"cells":new.iter().map(|b| [b.x,b.y,b.z]).collect::<Vec<_>>()}),
        );
        self.take_on(new);
        true
    }

    /// Water or lava behind the face: up to it and close it, then the digging goes on.
    async fn mine_wet(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let now = self.tick_num;
        let eye = self.eye();
        let far = |c: &Cell| dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2);
        let l = self.active_lease.as_ref().unwrap();
        let t = l.tunnel.as_ref().unwrap();
        let wet = t
            .mine
            .as_ref()
            .unwrap()
            .own
            .iter()
            .flat_map(|b| {
                (b.x..=b.east).flat_map(move |x| {
                    (b.z..=b.south).flat_map(move |z| (b.y..=b.top).map(move |y| (x, y, z)))
                })
            })
            .filter(|c| {
                self.world.is_solid(c.0, c.1, c.2)
                    && self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
            })
            .min_by(|a, b| far(a).total_cmp(&far(b)));
        let Some(w) = wet else { return Ok(false) };
        if self.stepper.has_path() {
            return Ok(true);
        }
        if far(&w) > 2.5 {
            if now % 5 != 0 {
                return Ok(true);
            }
            let area: Vec<Box3> = t.area().iter().chain(&l.boxes).copied().collect();
            let by = |x: i32, y: i32, z: i32| {
                off(&area, (x, y, z)) == 0
                    && dist_to_block(
                        f64::from(x) + 0.5,
                        f64::from(y) + 1.62,
                        f64::from(z) + 0.5,
                        w.0,
                        w.1,
                        w.2,
                    ) <= 2.2
            };
            let start = nearest_standable(&self.world, self.pose.block_pos());
            if let Some(p) = movement::find_path(&self.world, start, by, |_, _, _| 0, 2_500)
                .filter(|p| p.last().is_some_and(|c| by(c.0, c.1, c.2)))
            {
                self.stepper.set_path(p);
                self.path_target = None;
                return Ok(true);
            }
            return Ok(false); // (a gap in the floor on the way, first)
        }
        let cell = pick_lease_plug_cell(
            &self.world,
            &l.boxes,
            &l.plug_given_up,
            &self.pose,
            None,
            true,
            false,
        );
        let ready = now >= self.place_cooldown_until;
        if self.step_lease_plug(tx, true).await? {
            if let Some(c) = cell.filter(|_| ready) {
                let n = self
                    .tunnel()
                    .mine
                    .as_mut()
                    .unwrap()
                    .plugs
                    .entry(c)
                    .or_default();
                *n += 1;
                if *n > REFUSED {
                    self.active_lease.as_mut().unwrap().plug_given_up.insert(c);
                }
            }
            self.tunnel().mine.as_mut().unwrap().idle = 0;
            return Ok(true);
        }
        if now % 40 == 0 {
            crate::ledger::emit(
                json!({"event":"mine_wet","worker":self.name,"pos":self.pose.xyz,"at":w}),
            );
        }
        Ok(false)
    }

    /// A cave crosses the branch: its floor goes on over it, block by block from the last one that is there.
    async fn mine_floor(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let own = self.tunnel().mine.as_ref().unwrap().own.clone();
        self.lay_floor(tx, &own).await
    }

    async fn lay_floor(&mut self, tx: &mut WireWriter, own: &[Box3]) -> Result<bool> {
        let eye = self.eye();
        let stands = |c: Cell| movement::is_standable(&self.world, c.0, c.1, c.2);
        let gap = own
            .iter()
            .flat_map(|b| {
                (b.x..=b.east).flat_map(move |x| (b.z..=b.south).map(move |z| (x, b.y, z)))
            })
            .filter(|c| {
                let open = |y: i32| self.world.info(c.0, y, c.2).is_some_and(|b| b.is_air());
                open(c.1)
                    && open(c.1 + 1)
                    && open(c.1 - 1)
                    && [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1)]
                        .into_iter()
                        .any(|d| stands(beside(*c, d)))
            })
            .map(|c| (dist_to_block(eye[0], eye[1], eye[2], c.0, c.1 - 1, c.2), c))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let Some((far, c)) = gap else {
            return Ok(false);
        };
        if far > 3.5 {
            let start = nearest_standable(&self.world, self.pose.block_pos());
            let by = |x: i32, y: i32, z: i32| y == c.1 && (x - c.0).abs() + (z - c.2).abs() == 1;
            if let Some(p) = movement::find_path(&self.world, start, by, |_, _, _| 0, 2_500)
                .filter(|p| p.last().is_some_and(|c| by(c.0, c.1, c.2)))
            {
                self.stepper.set_path(p);
                self.path_target = None;
                return Ok(true);
            }
        }
        let placed = self
            .try_place_block(tx, (c.0, c.1 - 1, c.2), Some("cobblestone"))
            .await?;
        if matches!(placed, PlaceOutcome::Placed) {
            // (it stays: the way in for the bots after it)
            self.world.own_placed.remove(&(c.0, c.1 - 1, c.2));
            crate::ledger::emit(
                json!({"event":"mine_floor","worker":self.name,"cell":[c.0,c.1-1,c.2],"pos":self.pose.xyz}),
            );
            let now = self.tick_num;
            if let Some(l) = self.active_lease.as_mut() {
                l.progress_tick = now;
                // (ore was here: its place is still to dig, and the floor was laid and dug again 340 times)
                l.skipped.insert((c.0, c.1 - 1, c.2));
                if let Some(m) = l.tunnel.as_mut().and_then(|t| t.mine.as_mut()) {
                    m.idle = 0;
                }
            }
        }
        if self.tick_num % 40 < 5
            && !matches!(placed, PlaceOutcome::Placed | PlaceOutcome::Cooldown)
        {
            crate::ledger::emit(
                json!({"event":"mine_gap","worker":self.name,"cell":[c.0,c.1-1,c.2],"pos":self.pose.xyz,"why":format!("{placed:?}")}),
            );
        }
        Ok(matches!(
            placed,
            PlaceOutcome::Placed | PlaceOutcome::Cooldown
        ))
    }

    /// At its section, which begins a few blocks before the way ends: the way back has all of its cells all the same.
    /// (Without the last ones a bot at the far end of its branch knew no way out of it.)
    pub(super) fn mine_arrived(&mut self) {
        let now = self.tick_num;
        if let Some(m) = &mut self.tunnel().mine {
            if m.came == 0 || now >= m.came_at + 100 {
                m.came += 1;
                m.came_at = now;
            }
            self.mine_way = m.route.clone();
        }
    }

    /// To the section: back to where the ways part, then on, one cell of the way after the other. (Level lies over level:
    /// a search for the whole way ran into every branch near the goal first.)
    pub(super) async fn mine_in(&mut self, tx: &mut WireWriter, feet: Cell) -> Result<()> {
        let route = self.tunnel().mine.as_ref().unwrap().route.clone();
        if self.mine_way.last().is_some_and(|c| dist(*c, feet) > 72.0) {
            self.mine_way.clear(); // it died, or fell somewhere else
        }
        if self.mine_way.is_empty() {
            let at = route
                .iter()
                .enumerate()
                .min_by(|a, b| dist(*a.1, feet).total_cmp(&dist(*b.1, feet)))
                .unwrap();
            let within = off(self.tunnel().area(), feet) == 0;
            if dist(*at.1, feet) < 2.5 || within && dist(*at.1, feet) < 34.0 {
                self.mine_way = route[..=at.0].to_vec();
            } else {
                return self.tunnel_travel(tx, feet).await;
            }
        }
        let same = shared(&self.mine_way, &route);
        if same == 0 {
            self.mine_out(tx).await?;
            return Ok(());
        }
        let now = self.tick_num;
        self.active_lease.as_mut().unwrap().progress_tick = now;
        let back = self.mine_way.len() > same;
        let goal = if back {
            self.mine_way[self.mine_way.len() - 2]
        } else {
            *route.get(same).unwrap_or(&route[route.len() - 1])
        };
        if dist(goal, feet) < 1.8 {
            if back {
                self.mine_way.pop();
            } else if same < route.len() {
                self.mine_way.push(goal);
            }
            self.mine_leg = (goal, 0);
            self.stepper.clear_path();
            return Ok(());
        }
        if self.mine_leg(tx, goal, feet).await? {
            self.mine_way.clear();
            return self
                .tunnel_give_up(tx, "no way on foot through the mine")
                .await;
        }
        Ok(())
    }

    /// Out of the mine before anything else. True while on the way.
    pub(super) async fn mine_out(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let feet = self.pose.block_pos();
        let Some(&last) = self.mine_way.last() else {
            return Ok(false);
        };
        if dist(last, feet) > 72.0 {
            self.mine_way.clear();
            return Ok(false);
        }
        let n = self.mine_way.len();
        let goal = self.mine_way[n.saturating_sub(2)];
        if dist(goal, feet) < 1.8 {
            self.mine_way.pop();
            if n == 1 {
                self.stepper.clear_path();
                self.path_target = None;
            }
            self.mine_leg = (goal, 0);
            return Ok(true);
        }
        if self.mine_leg(tx, goal, feet).await? {
            self.mine_way.clear(); // (the general travel step takes over)
        }
        Ok(true)
    }

    /// One tick toward a cell of the way. True: it does not get there.
    async fn mine_leg(&mut self, tx: &mut WireWriter, goal: Cell, feet: Cell) -> Result<bool> {
        let now = self.tick_num;
        // (also when it did something else meanwhile: a bot that had waited was lost on its first step)
        let paused = now.saturating_sub(self.mine_leg_at + 1);
        self.mine_leg_at = now;
        let (began, new) = leg_began(self.mine_leg, goal, now, paused);
        self.mine_leg = (goal, began);
        if new || paused >= 20 {
            self.stepper.clear_path();
            self.path_target = None;
            self.chase = None;
        }
        let took = now - self.mine_leg.1;
        if took > LEG_LOST {
            crate::ledger::emit(
                json!({"event":"mine_lost","worker":self.name,"pos":self.pose.xyz,"goal":goal,"way":self.mine_way.len()}),
            );
            self.mine_leg.1 = 0;
            return Ok(true);
        }
        if self.stepper.has_path() {
            return Ok(false);
        }
        if took % 5 == 0 {
            let start = nearest_standable(&self.world, feet);
            let path = movement::find_path(
                &self.world,
                start,
                |x, y, z| (x, z) == (goal.0, goal.2) && (y - goal.1).abs() <= 1,
                // (right over the goal is far from it: half a way ends on its level, at the hole)
                |x, y, z| ((x - goal.0).abs() + 6 * (y - goal.1).abs() + (z - goal.2).abs()) * 10,
                6_000,
            );
            let there = path
                .as_ref()
                .and_then(|p| p.last())
                .is_some_and(|c| (c.0, c.2) == (goal.0, goal.2) && (c.1 - goal.1).abs() <= 1);
            // a hole across the way: its floor goes in again. (Half a way led to the level over the goal and no further.)
            if !there && took < LEG_LOST / 2 {
                let y = if level(
                    &[Box3::from_bounds([
                        goal.0, goal.1, goal.2, goal.0, goal.1, goal.2,
                    ])],
                    feet,
                    64,
                ) {
                    goal.1
                } else {
                    i32::MIN
                };
                let own: Vec<Box3> = self
                    .active_lease
                    .as_ref()
                    .and_then(|l| l.tunnel.as_ref())
                    .map_or(Vec::new(), |t| {
                        t.area()
                            .iter()
                            .filter(|b| b.y == y && off(std::slice::from_ref(b), feet) <= 24)
                            .copied()
                            .collect()
                    });
                if !own.is_empty() && (self.lay_floor(tx, &own).await? || self.stepper.has_path()) {
                    return Ok(false);
                }
            }
            if let Some(p) = path.filter(|p| !p.is_empty()) {
                self.stepper.set_path(p);
                self.path_target = Some(goal);
                return Ok(false);
            }
        }
        if took > LEG_HELP {
            self.unstick_toward(tx, [goal.0, goal.1, goal.2], true, true)
                .await?;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leg_with_breaks_is_late_in_the_end() {
        let goal = (5, 40, 5);
        assert_eq!(leg_began(((0, 0, 0), 7), goal, 100, 0), (100, true));
        // 300 ticks on the way, 40 up for air, over and over
        let (mut now, mut began, mut last) = (100, 100, 100);
        for _ in 0..4 {
            now += 300;
            last = now;
            now += 40;
            let (b, new) = leg_began((goal, began), goal, now, now - last);
            assert!(!new);
            began = b;
        }
        assert_eq!(now - began, 1200);
        assert!(now - began > LEG_LOST);
        assert!(
            leg_began((goal, began), goal, last + 5000, 4960).1,
            "back from a trip"
        );
    }

    #[test]
    fn ways_share_what_they_begin_with() {
        let a = [(0, 0, 0), (1, 0, 0), (2, 0, 0)];
        assert_eq!(shared(&a, &[(0, 0, 0), (1, 0, 0), (1, 0, 5)]), 2);
        assert_eq!(shared(&a, &a), 3);
        assert_eq!(shared(&[], &a), 0);
        assert_eq!(shared(&a, &[(9, 0, 0)]), 0);
    }

    /// Rock from y -60 up, x 0..15, z 0..15, with a branch along x at z 4, dug up to x 6.
    fn branch() -> (World, u32) {
        let mut world = super::super::tests::world_with_floor();
        let stone = crate::registry::find_block_by_name("stone")
            .unwrap()
            .start_id as u32;
        let ore = crate::registry::find_block_by_name("copper_ore")
            .unwrap()
            .start_id as u32;
        for x in 0..16 {
            for z in 0..16 {
                for y in -60..-54 {
                    let dug = z == 4 && x <= 6 && (-59..=-58).contains(&y);
                    world.set_block(x, y, z, if dug { 0 } else { stone });
                }
            }
        }
        (world, ore)
    }

    const EYE: [f64; 3] = [4.5, -59.0 + 1.62, 4.5];

    #[test]
    fn sees_ore_in_the_wall_but_none_behind_it() {
        let (mut world, ore) = branch();
        for c in [
            (5, -58, 5),
            (5, -58, 6),
            (5, -60, 4),
            (7, -58, 4),
            (8, -58, 4),
        ] {
            world.set_block(c.0, c.1, c.2, ore);
        }
        assert!(visible(&world, EYE, (5, -58, 5)), "in the wall");
        assert!(visible(&world, EYE, (5, -60, 4)), "in the floor");
        assert!(visible(&world, EYE, (7, -58, 4)), "at the end");
        assert!(!visible(&world, EYE, (5, -58, 6)), "one behind the wall");
        assert!(!visible(&world, EYE, (8, -58, 4)), "one behind the end");
        // once the one before it is taken, the next is in sight
        world.set_block(5, -58, 5, 0);
        assert!(visible(&world, [5.5, EYE[1], 4.5], (5, -58, 6)));
    }

    #[test]
    fn does_not_see_round_a_corner() {
        let (mut world, ore) = branch();
        // a side branch at x 6 going to z 9: from x 1 its far wall is out of sight, from the crossing it is not
        for z in 5..=9 {
            for y in -59..=-58 {
                world.set_block(6, y, z, 0);
            }
        }
        world.set_block(5, -58, 8, ore);
        assert!(!visible(&world, [1.5, EYE[1], 4.5], (5, -58, 8)));
        // (a step before it: along the wall the ray keeps some room to it)
        assert!(visible(&world, [6.5, EYE[1], 7.5], (5, -58, 8)));
    }

    #[test]
    fn leaves_ore_that_carries_another_level() {
        let (mut world, ore) = branch();
        let own = [Box3 {
            x: 0,
            y: -59,
            z: 4,
            east: 6,
            top: -58,
            south: 4,
        }];
        world.set_block(5, -57, 4, ore);
        world.set_block(3, -60, 4, ore);
        assert!(!carries(&world, &own, (5, -57, 4)), "rock over it");
        assert!(!carries(&world, &own, (3, -60, 4)), "rock under it");
        // a passage of the level over it, and one under the floor
        world.set_block(5, -56, 4, 0);
        world.set_block(5, -55, 4, 0);
        world.set_block(3, -61, 4, 0);
        assert!(carries(&world, &own, (5, -57, 4)));
        assert!(carries(&world, &own, (3, -60, 4)));
        // (in the wall nothing stands on it)
        world.set_block(5, -58, 5, ore);
        assert!(!carries(&world, &own, (5, -58, 5)));
    }

    #[test]
    fn a_level_ends_two_blocks_up() {
        let own = [Box3 {
            x: 0,
            y: 56,
            z: 0,
            east: 8,
            top: 57,
            south: 2,
        }];
        assert!(level(&own, (3, 56, 5), 6) && level(&own, (3, 58, 5), 6));
        assert!(!level(&own, (3, 60, 1), 6), "in the corridor over it");
        assert!(!level(&own, (3, 56, 12), 6));
    }

    #[test]
    fn the_floor_is_that_of_the_nearest_piece() {
        let own = [
            Box3 {
                x: 0,
                y: 10,
                z: 0,
                east: 2,
                top: 12,
                south: 0,
            },
            Box3 {
                x: 3,
                y: 8,
                z: 0,
                east: 5,
                top: 10,
                south: 0,
            },
        ];
        assert_eq!(floor(&own, (1, 9, 1)), 10);
        assert_eq!(floor(&own, (5, 7, 1)), 8);
    }
}
