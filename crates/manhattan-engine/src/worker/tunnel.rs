//! Sections of a tunnel (docs/FLEET.md, "Tunnels"): in through an opening on foot, dig nothing but the section and the
//! open part, then close the holes into caves and set the torches.

use super::*;
use crate::fleet::TunnelGrant;

/// No closer for this long: another way in, or the section goes back.
const GIVE_UP: u64 = 1800;
/// Out of the tunnel again after this many tries: there is no way through it.
const MOST_TURNS: u32 = 4;
/// So far from its section a bot that has arrived may go before it counts as travelling again.
const LEASH: i32 = 24;
/// Out of a cave a walk of so many cells is better than a pillar.
const SHORT_WAY: usize = 24;
/// Clicks for one hole. The server refuses a block where a mob stands, and each click looks like a success until then.
const SEAL_TRIES: u32 = 12;
/// Dug cells this close to an opening are as good as the opening.
const BY_OPENING: i32 = 8;
/// A bot that has a route is not given up on before this many ticks.
const LONGEST_WAY: u64 = 6000;
/// Ticks on one torch or hole at most.
const CELL_TICKS: u64 = 400;

type Cell = (i32, i32, i32);

/// The tunnel part of a lease.
#[derive(Debug, Default)]
pub(super) struct TunnelWork {
    #[allow(dead_code)]
    pub(super) finish: bool,
    /// The dug part and the section itself.
    area: Vec<Box3>,
    /// Openings the section can be reached from, each with the cell to go to in the tunnel.
    ways: Vec<(Cell, Cell)>,
    exits: Vec<Cell>,
    way: usize,
    /// Out of the dead end the last section was in.
    out: bool,
    /// The hole it stands under, to go up to it on a pillar.
    under: Option<Cell>,
    /// No way to a hole: when to look again.
    seal_look: u64,
    /// Out of a hole: up a pillar in this column to this height, and since when.
    climb: Option<(Cell, i32, u64)>,
    /// On a route out of a cave, chosen by tunnel_in.
    homing: bool,
    /// Through the opening (or in the tunnel from the start): on to the section. None: not looked yet.
    through: Option<bool>,
    pub(super) arrived: bool,
    /// The plug in the opening being taken out.
    pub(super) door: Option<Cell>,
    seal: Vec<Cell>,
    torches: Vec<Cell>,
    /// The torch or hole at hand and since when.
    at: Option<(Cell, u64)>,
    pub(super) no_torch: u32,
    /// Holes left open for want of blocks.
    pub(super) no_blocks: u32,
    turns: u32,
    /// On its way in from a cave beside the tunnel since this tick.
    home: Option<u64>,
    /// Even the wide search found no cell nearer: from the end of a long tunnel the way leads out of it and round the hill.
    far: bool,
    tries: std::collections::HashMap<Cell, u32>,
    pub(super) mine: Option<mine::Mine>,
}

impl TunnelWork {
    /// A block beside the tunnel under rock: what a bot built in a cave stays there. (Back down for it, it was shut in.)
    pub(super) fn in_a_cave(&self, world: &World, c: Cell) -> bool {
        off(&self.area, c) > 0 && (1..=64).any(|d| world.is_solid(c.0, c.1 + d, c.2))
    }

    /// Near enough to the section to go there. (After a block 25 off a bot was called back, saw it again and went, for 15
    /// minutes.)
    pub(super) fn in_range(&self, boxes: &[Box3], c: Cell) -> bool {
        off(boxes, c) <= LEASH - 6
    }

    pub(super) fn new(g: &TunnelGrant) -> Self {
        let cell = |c: &[i32; 3]| (c[0], c[1], c[2]);
        Self {
            finish: g.finish,
            area: g
                .open
                .iter()
                .chain(&g.boxes)
                .map(|b| Box3::from_bounds(*b))
                .collect(),
            ways: g
                .ways
                .iter()
                .map(|w| ((w[0], w[1], w[2]), (w[3], w[4], w[5])))
                .collect(),
            exits: g.exits.iter().map(cell).collect(),
            way: usize::MAX,
            seal: g.seal.iter().map(cell).collect(),
            torches: g.torches.iter().map(cell).collect(),
            mine: (!g.route.is_empty()).then(|| mine::Mine::new(g)),
            ..Self::default()
        }
    }

    pub(super) fn area(&self) -> &[Box3] {
        &self.area
    }
}

/// The lowest and highest cell to stand in, by column, in the boxes and up to 5 beside them. (2 under the floor will do:
/// a bot jumps or builds itself up from there.)
fn roof(boxes: &[Box3]) -> crate::fasthash::FxHashMap<(i32, i32), (i32, i32)> {
    let mut top = crate::fasthash::FxHashMap::default();
    for wide in [5, 0] {
        let mut now: crate::fasthash::FxHashMap<(i32, i32), (i32, i32)> =
            crate::fasthash::FxHashMap::default();
        for b in boxes {
            for x in b.x - wide..=b.east + wide {
                for z in b.z - wide..=b.south + wide {
                    now.entry((x, z))
                        .and_modify(|t| *t = (t.0.min(b.y - 2), t.1.max(b.top)))
                        .or_insert((b.y - 2, b.top));
                }
            }
        }
        // (over the tunnel itself its own height counts, not that of the next part up a slope)
        top.extend(now);
    }
    top
}

/// The next opening to try after this one: not one beside it.
fn next_way(ways: &[(Cell, Cell)], tried: usize) -> usize {
    (tried + 1..ways.len())
        .find(|i| dist(ways[*i].0, ways[tried].0) > 32.0)
        .unwrap_or(ways.len())
}

/// Whether a bot goes on to the section, or to the opening first. It holds what it once decided: by where it stood, a
/// bot at the mouth of the tunnel's other end changed its goal with every step in and out, and never got away.
fn goes_on(through: Option<bool>, indoors: bool, at_opening: bool, no_route: bool) -> bool {
    at_opening || through.unwrap_or(indoors) && !no_route
}

/// The block to take out of a plugged opening next, from the top: cobblestone where a bot has to walk.
fn door(world: &World, at: Cell, feet_y: i32) -> Option<Cell> {
    // (a bot could stand there when the tunnel was planned: whatever fills it now is a plug)
    let filled = |c: Cell| {
        world.block_name(c.0, c.1, c.2) == Some("cobblestone")
            || c.1 <= at.1 + 1
                && world.is_solid(c.0, c.1, c.2)
                && !world.is_unbreakable(c.0, c.1, c.2)
    };
    let plug = |c: Cell| filled(c) && world.touches_fluid(c.0, c.1, c.2);
    let up = (at.1 + 1).max((feet_y + 1).min(at.1 + 3));
    let col = (at.1..=up).rev().map(|y| (at.0, y, at.2));
    col.clone()
        .any(plug)
        .then(|| col.into_iter().find(|c| filled(*c)))
        .flatten()
        .filter(|c| !lava_by(world, *c))
}

/// In water, or on the edge of it. (On the ledge beside the water a bot had "arrived", and that ended its walk in each time.)
fn at_water(world: &World, feet: Cell) -> bool {
    (-1..=1).any(|x| {
        (-1..=1).any(|z| (-2..=1).any(|y| world.is_fluid(feet.0 + x, feet.1 + y, feet.2 + z)))
    })
}

/// From the water outside to the nearest open cell of the tunnel; None when the bot is not at water, or nothing is dug.
fn step_in(world: &World, area: &[Box3], feet: Cell) -> Option<Cell> {
    if off(area, feet) == 0 || !at_water(world, feet) {
        return None;
    }
    let open = |c: Cell| !world.is_solid(c.0, c.1, c.2);
    let near = (-3..=3).flat_map(|x| {
        (-3..=3).flat_map(move |y| (-3..=3).map(move |z| (feet.0 + x, feet.1 + y, feet.2 + z)))
    });
    near.filter(|c| {
        off(area, *c) == 0 && open(*c) && open((c.0, c.1 + 1, c.2)) && !open((c.0, c.1 - 1, c.2))
    })
    .min_by(|a, b| dist(*a, feet).total_cmp(&dist(*b, feet)))
}

/// Cobblestone in the dug tunnel right beside the bot, on the side of the goal: at head height first.
fn clutter(world: &World, area: &[Box3], feet: Cell, goal: Cell) -> Option<Cell> {
    if off(area, feet) > 0 {
        return None;
    }
    let to = |dx: i32, dz: i32| (feet.0 + dx - goal.0).abs() + (feet.2 + dz - goal.2).abs();
    let nearer = [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .filter(|(dx, dz)| to(*dx, *dz) < to(0, 0));
    nearer
        .flat_map(|(dx, dz)| [1, 0].map(move |dy| (feet.0 + dx, feet.1 + dy, feet.2 + dz)))
        .find(|c| {
            off(area, *c) == 0
                && world.block_name(c.0, c.1, c.2) == Some("cobblestone")
                && !lava_by(world, *c)
        })
}

pub(super) fn lava_by(world: &World, c: Cell) -> bool {
    [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
        .iter()
        .any(|d| world.is_lava(c.0 + d.0, c.1 + d.1, c.2 + d.2))
}

fn into_cave(world: &World, area: &[Box3], from: Cell, to: Cell) -> bool {
    off(area, from) == 0
        && off(area, to) > 0
        && (2..=64).any(|d| world.is_solid(to.0, to.1 + d, to.2))
}

/// The lowest cell to fill so that a torch stands: its floor, or what that rests on.
fn under_torch(world: &World, cell: Cell) -> Option<Cell> {
    (1..=6)
        .map(|d| (cell.0, cell.1 - d, cell.2))
        .take_while(|c| !world.is_solid(c.0, c.1, c.2))
        .find(|c| world.find_place_support(c.0, c.1, c.2).is_some())
}

/// Whether a bot with its feet in this cell can click that block, with a little to spare.
fn clicks_from(c: Cell, block: Cell) -> bool {
    dist_to_block(
        f64::from(c.0) + 0.5,
        f64::from(c.1) + 1.62,
        f64::from(c.2) + 0.5,
        block.0,
        block.1,
        block.2,
    ) <= super::dig_reach() - 0.3
}

/// So near to the dug tunnel a bot counts as in it.
const IN_REACH: i32 = 5;

/// The opening to leave by when the dug part a bot is in does not lead to `to`. From the end of a long tunnel its mouth
/// is out of sight, and no search finds the way round to the other end.
fn exit_for(area: &[Box3], exits: &[Cell], feet: Cell, to: Cell) -> Option<Cell> {
    // (it may stand in a slab another bot has dug and not reported yet)
    let mut part: Vec<Box3> = close_to(area, feet, IN_REACH);
    part = area
        .iter()
        .copied()
        .filter(|b| part.iter().any(|p| b.covers(p.x, p.y, p.z)))
        .collect();
    let mut i = 0;
    while i < part.len() {
        let p = part[i];
        for b in area {
            let touch = b.x <= p.east + 1
                && b.east >= p.x - 1
                && b.y <= p.top + 1
                && b.top >= p.y - 1
                && b.z <= p.south + 1
                && b.south >= p.z - 1;
            if touch && !part.iter().any(|q| q.bounds() == b.bounds()) {
                part.push(*b);
            }
        }
        i += 1;
    }
    if part.is_empty() || off(&part, to) <= 2 {
        return None;
    }
    exits
        .iter()
        .copied()
        .filter(|e| off(&part, *e) <= 2)
        .min_by(|a, b| (dist(*a, feet) + dist(*a, to)).total_cmp(&(dist(*b, feet) + dist(*b, to))))
}

/// Where to go to get out of the dug part a bot is in: Some(None) when that part leads to `to` itself. None: it is out.
fn way_out(area: &[Box3], exits: &[Cell], feet: Cell, to: Cell) -> Option<Option<Cell>> {
    match exit_for(area, exits, feet, to) {
        Some(e) if dist(e, feet) >= 2.5 && off(&close_to(area, e, 3), feet) > 0 => Some(Some(e)),
        Some(_) => None,
        // (out for good: on the hill over the tunnel it was in it at one step and out at the next, and two bots went
        // to and fro between the exit and the opening for 15 minutes)
        None if off(area, feet) > IN_REACH => None,
        None => Some(None),
    }
}

/// Out of a hole nobody walks out of (a cave a bot fell into): the column to go up in on a pillar, and how high. The
/// cell beside its top has to lead nearer to the goal than any in the hole. More cells than a hole has: somewhere one
/// walks on from (None), or with `cave` a big cave, of which the cells nearest to the bot are looked at.
fn climb_spot(world: &World, start: Cell, goal: Cell, cave: bool) -> Option<(Cell, i32)> {
    const HOLE: usize = 3000;
    let stand = |c: Cell| movement::is_standable(world, c.0, c.1, c.2);
    let h = |c: Cell| (c.0 - goal.0).abs() + (c.1 - goal.1).abs() + (c.2 - goal.2).abs();
    let mut seen: std::collections::HashSet<Cell> = [start].into();
    let mut hole = vec![start];
    let mut i = 0;
    while i < hole.len() {
        let c = hole[i];
        i += 1;
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for dy in [1, 0, -1, -2, -3] {
                let n = (c.0 + dx, c.1 + dy, c.2 + dz);
                let clear = if dy > 0 {
                    !world.is_solid(c.0, c.1 + 2, c.2)
                } else {
                    (n.1..=c.1 + 1).all(|y| !world.is_solid(n.0, y, n.2))
                };
                if clear && stand(n) && seen.insert(n) {
                    hole.push(n);
                }
            }
        }
        if hole.len() > HOLE {
            if cave {
                break;
            }
            return None;
        }
    }
    let best = hole.iter().map(|c| h(*c)).min()?;
    let mut spots: Vec<(i32, Cell, i32, Cell)> = Vec::new();
    for &c in &hole {
        for up in 2..=24 {
            if world.is_solid(c.0, c.1 + up + 1, c.2)
                || world.is_solid(c.0, c.1 + up, c.2)
                || world.is_solid(c.0, c.1 + 2, c.2)
            {
                break;
            }
            for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let n = (c.0 + dx, c.1 + up, c.2 + dz);
                if stand(n) && !seen.contains(&n) {
                    spots.push((
                        2 * up + (c.0 - start.0).abs() + (c.2 - start.2).abs(),
                        c,
                        c.1 + up,
                        n,
                    ));
                }
            }
        }
    }
    spots.sort_unstable();
    spots.into_iter().take(12).find_map(|(_, c, top, n)| {
        let near = |x: i32, y: i32, z: i32| h((x, y, z)) < best;
        let path = movement::find_path(world, n, near, |x, y, z| h((x, y, z)) * 10, 20_000)?;
        let end = path.last().copied().unwrap_or(n);
        (h(end) < best).then_some((c, top))
    })
}

/// The parts of the boxes within `r` of a cell. (Of the whole dug tunnel, the end a bot had just left was as good as the
/// opening at the other one: halfway round the hill it turned back.)
fn close_to(boxes: &[Box3], c: Cell, r: i32) -> Vec<Box3> {
    boxes
        .iter()
        .map(|b| Box3 {
            x: b.x.max(c.0 - r),
            y: b.y.max(c.1 - r),
            z: b.z.max(c.2 - r),
            east: b.east.min(c.0 + r),
            top: b.top.min(c.1 + r),
            south: b.south.min(c.2 + r),
        })
        .filter(|b| b.x <= b.east && b.y <= b.top && b.z <= b.south)
        .collect()
}

/// In one of the boxes, or just beside one (not over it: that is the hill).
pub(super) fn inside(boxes: &[Box3], c: Cell) -> bool {
    boxes.iter().any(|b| {
        (b.x - 2..=b.east + 2).contains(&c.0)
            && (b.y - 2..=b.top).contains(&c.1)
            && (b.z - 2..=b.south + 2).contains(&c.2)
    })
}

pub(super) fn off(boxes: &[Box3], c: Cell) -> i32 {
    boxes
        .iter()
        .map(|b| {
            let d = |v: i32, lo: i32, hi: i32| (lo - v).max(v - hi).max(0);
            d(c.0, b.x, b.east)
                .max(d(c.1, b.y, b.top))
                .max(d(c.2, b.z, b.south))
        })
        .min()
        .unwrap_or(i32::MAX)
}

pub(super) fn dist(a: Cell, b: Cell) -> f64 {
    let d = |p: i32, q: i32| f64::from(p - q).powi(2);
    (d(a.0, b.0) + d(a.1, b.1) + d(a.2, b.2)).sqrt()
}

fn is_torch(world: &World, c: Cell) -> bool {
    world
        .block_name(c.0, c.1, c.2)
        .is_some_and(|n| n.ends_with("torch"))
}

impl WorkerState {
    pub(super) fn tunnel(&mut self) -> &mut TunnelWork {
        self.active_lease
            .as_mut()
            .and_then(|l| l.tunnel.as_mut())
            .expect("a tunnel section")
    }

    /// One tick of the way to a tunnel section and of closing its holes. False: dig (or there is no tunnel).
    pub(super) async fn step_tunnel(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let feet = self.pose.block_pos();
        let Some(lease) = self.active_lease.as_ref() else {
            return Ok(false);
        };
        let Some(t) = lease.tunnel.as_ref() else {
            self.world.roof = None;
            // other work after a tunnel: the limit holds until the bot is out of it (through its opening, not its roof)
            if let Some((area, since)) = &self.left_tunnel {
                if !inside(area, feet) || self.tick_num > since + 2400 {
                    self.left_tunnel = None;
                    self.world.dig_only = None;
                }
            }
            return Ok(false);
        };
        if now_ms() >= lease.assignment.expires_ms {
            return Ok(false); // (the digging step handles it)
        }
        // on its way out of a cave: to the end, wherever that leads
        if t.homing {
            let now = self.tick_num;
            if self.stepper.has_path() && t.home.is_some_and(|s| now < s + LONGEST_WAY) {
                self.active_lease.as_mut().unwrap().progress_tick = now;
                return Ok(true);
            }
            self.tunnel().homing = false;
        }
        if self.tunnel_door(tx, feet).await? {
            return Ok(true);
        }
        let Some(lease) = self.active_lease.as_ref() else {
            return Ok(false);
        };
        let Some(t) = lease.tunnel.as_ref() else {
            return Ok(false);
        };
        let near = off(&lease.boxes, feet);
        let loaded = lease.boxes.iter().all(|b| self.world.is_box_loaded(b));
        // (beside the shaft on the grass is not in the mine)
        let there = if t.mine.is_some() {
            let out = off(&t.area, feet);
            // (nor is the corridor over it: a bot dug the lower one through the floor; nor the branch beside it, 4 blocks
            // off through the rock: one stood there for minutes)
            // (afloat in water that runs down the stairs it is one higher: it came and went twice a second)
            let swims = self.stepper.in_water
                && mine::level(&lease.boxes, (feet.0, feet.1 - 1, feet.2), LEASH);
            loaded
                && if t.arrived {
                    (swims || mine::level(&lease.boxes, feet, LEASH)) && out <= 3
                } else {
                    mine::level(&lease.boxes, feet, 1) && out == 0
                        || t.ways.iter().any(|w| dist(w.1, feet) < 1.8)
                }
        } else {
            loaded
                && !(t.arrived && self.world.off_tunnel(feet.0, feet.1, feet.2))
                && if t.arrived {
                    // (more than where it arrives: the way in may be at the far side of a wide tunnel, and a bot there
                    // went on "arriving" and "travelling" in turn for minutes)
                    // (nor is one gone that walks round to a ledge of it, which may lead further off for a moment)
                    near <= LEASH || near <= 64 && self.stepper.has_path()
                } else {
                    (near <= 6 && inside(&t.area, feet))
                        || t.ways.iter().any(|w| dist(w.1, feet) < 1.8)
                }
        };
        // (at an opening under water it is there once it is in: from outside it plugged the door it had just opened)
        let there = there && (t.arrived || step_in(&self.world, &t.area, feet).is_none());
        if !there {
            self.tunnel().arrived = false;
            self.world.roof = None;
            if self.tunnel().mine.is_some() {
                self.mine_in(tx, feet).await?;
            } else {
                self.tunnel_travel(tx, feet).await?;
            }
            return Ok(true);
        }
        if !t.arrived {
            self.tunnel().arrived = true;
            self.mine_arrived();
            crate::ledger::emit(json!({"event":"tunnel_at","worker":self.name,"pos":feet}));
            let now = self.tick_num;
            let l = self.active_lease.as_mut().unwrap();
            l.progress_tick = now;
            self.chase = None;
            self.stepper.clear_path();
            self.path_target = None;
        }
        if self.world.roof.is_none() && self.tunnel().mine.is_none() {
            self.world.roof = Some(roof(
                &self
                    .active_lease
                    .as_ref()
                    .unwrap()
                    .tunnel
                    .as_ref()
                    .unwrap()
                    .area,
            ));
        }
        if !self.tunnel().seal.is_empty() {
            if self.tunnel_in(tx).await? {
                return Ok(true);
            }
            // (closed from the cave side it was the bot's grave)
            let t = self
                .active_lease
                .as_ref()
                .and_then(|l| l.tunnel.as_ref())
                .unwrap();
            if t.home.is_some_and(|s| self.tick_num > s + 1000)
                && off(&t.area, self.pose.block_pos()) > 0
            {
                self.tunnel_give_up(tx, "in a cave beside the tunnel, no way in")
                    .await?;
                return Ok(true);
            }
        }
        self.tunnel_seal(tx).await
    }

    /// Out of a cave beside the tunnel into it, before the cave is closed and when a section is done. (One bot closed its
    /// way back from the wrong side, another waited where it had dug from until the floor over it was shut.)
    pub(super) async fn tunnel_in(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let feet = self.pose.block_pos();
        let now = self.tick_num;
        let Some(t) = self.active_lease.as_ref().and_then(|l| l.tunnel.as_ref()) else {
            return Ok(false);
        };
        let since = t.home.unwrap_or(now);
        if off(&t.area, feet) == 0
            || !(2..=64).any(|d| self.world.is_solid(feet.0, feet.1 + d, feet.2))
            || now > since + 1000
        {
            return Ok(false);
        }
        let climbing = t.climb.is_some();
        let area = t.area.clone();
        let mut way_round = None;
        self.tunnel().home = Some(since);
        self.active_lease.as_mut().unwrap().progress_tick = now;
        if !climbing && (self.stepper.has_path() || (now - since) % 20 != 0) {
            return Ok(true);
        }
        if !climbing {
            self.path_target = None;
            let start = nearest_standable(&self.world, feet);
            let to = |x: i32, y: i32, z: i32| off(&area, (x, y, z));
            // (the heights to work at do not hold in a cave: its floor may lie deeper)
            let roof = self.world.roof.take();
            let path = movement::find_path(
                &self.world,
                start,
                |x, y, z| to(x, y, z) == 0,
                |x, y, z| to(x, y, z) * 10,
                8_000,
            );
            self.world.roof = roof;
            if (now - since) % 200 == 0 {
                crate::ledger::emit(
                    json!({"event":"tunnel_in","worker":self.name,"pos":self.pose.xyz,"since":since,
                    "path":path.as_ref().map(|p| p.iter().map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>()),"blocks":self.inv.has_placeable_block(None)}),
                );
            }
            way_round = path.filter(|p| p.last().is_some_and(|c| off(&area, *c) == 0));
            if way_round.as_ref().is_some_and(|p| p.len() <= SHORT_WAY) {
                self.stepper.set_path(way_round.unwrap());
                self.tunnel().homing = true;
                return Ok(true);
            }
        }
        // (a cave under the floor: up on a pillar)
        let goal = area.iter().map(|b| {
            (
                feet.0.clamp(b.x, b.east),
                feet.1.clamp(b.y, b.top),
                feet.2.clamp(b.z, b.south),
            )
        });
        let Some(goal) = goal.min_by(|a, b| dist(*a, feet).total_cmp(&dist(*b, feet))) else {
            return Ok(false);
        };
        self.tunnel_climb(tx, feet, goal, 101, true).await?;
        if self.tunnel().climb.is_none() {
            if let Some(p) = way_round {
                self.stepper.set_path(p);
                self.tunnel().homing = true;
            } else if !climbing && now > since + 200 {
                // (nothing leads in, another bot has closed the opening: it waited here for minutes)
                self.tunnel().home = Some(now.saturating_sub(1001));
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// In the water outside a tunnel, at its opening. (A bot there plugged the cell it stood in, opened it as a door and
    /// plugged it again, to the end of the job.)
    pub(super) fn in_wet_opening(&self) -> bool {
        let Some(t) = self.active_lease.as_ref().and_then(|l| l.tunnel.as_ref()) else {
            return false;
        };
        let feet = self.pose.block_pos();
        off(&t.area, feet) > 0 && at_water(&self.world, feet)
    }

    /// From inside a tunnel to a place beside it under rock. (A bot went after a mob into a side cave; another closed the
    /// cave behind it, and it stood there for the rest of the job.)
    pub(super) fn leads_into_cave(&self, to: Cell) -> bool {
        let lease = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .map(|t| &t.area);
        lease
            .or(self.left_tunnel.as_ref().map(|l| &l.0))
            .is_some_and(|a| into_cave(&self.world, a, self.pose.block_pos(), to))
    }

    /// Water ran in at the opening and a bot inside plugged it, the way in with it: this one opens a door in the plug.
    async fn tunnel_door(&mut self, tx: &mut WireWriter, feet: Cell) -> Result<bool> {
        let t = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .unwrap();
        if off(&t.area, feet) == 0 {
            return Ok(false);
        }
        let Some(c) = t
            .ways
            .iter()
            .map(|w| w.0)
            .filter(|w| dist(*w, feet) < 4.5)
            .find_map(|w| door(&self.world, w, feet.1))
        else {
            return Ok(false);
        };
        // (an own block may be taken out)
        self.world.own_placed.insert(c);
        self.tunnel().door = Some(c);
        Ok(matches!(
            self.drive_break(tx, c).await?,
            DigResult::Breaking | DigResult::Done
        ))
    }

    /// In through an opening, on foot: outside the tunnel to the nearest one, inside on to the section.
    pub(super) async fn tunnel_travel(&mut self, tx: &mut WireWriter, feet: Cell) -> Result<()> {
        let now = self.tick_num;
        let short = self.walk_short;
        let t = self.tunnel();
        if t.ways.is_empty() {
            return self
                .tunnel_give_up(tx, "no opening of the tunnel to go in by")
                .await;
        }
        let indoors = t.through.unwrap_or_else(|| inside(&t.area, feet));
        if t.way >= t.ways.len() {
            let to = |w: &(Cell, Cell)| {
                if indoors {
                    dist(w.1, feet)
                } else {
                    dist(w.0, feet)
                }
            };
            t.way = (0..t.ways.len())
                .min_by(|a, b| to(&t.ways[*a]).total_cmp(&to(&t.ways[*b])))
                .unwrap_or(0);
        }
        let way = t.ways[t.way];
        // (within the opening, it goes on to the section whether or not that is inside the boxes)
        // (or where the walk to it may end: in the dug tunnel close by)
        let at_opening =
            dist(way.0, feet) < 2.5 || off(&close_to(&t.area, way.0, BY_OPENING), feet) == 0;
        // (a route that ends where the world is not loaded yet is one: it goes on from there)
        let through = goes_on(
            t.through,
            indoors,
            at_opening,
            short == Some(way.1) && t.far,
        );
        if t.through == Some(true) && !through {
            t.turns += 1;
            // (no way through to it after all: out by its own end first. The first try through had marked it as out, and
            // it stood at its face for minutes, looking for a route from there to the far end of the hill)
            if indoors {
                t.out = false;
            }
        }
        t.through = Some(through);
        // (in and out again without arriving, over and over: each of the two walks looked like progress)
        if t.turns >= MOST_TURNS {
            return self
                .tunnel_give_up(
                    tx,
                    "no way on foot to the tunnel section: turned back too often",
                )
                .await;
        }
        let mut goal = if through { way.1 } else { way.0 };
        if through {
            t.out = true;
        } else if !t.out {
            match way_out(&t.area, &t.exits, feet, way.0) {
                Some(e) => goal = e.unwrap_or(goal),
                None => t.out = true,
            }
        }
        if through {
            // (it floats above the floor of the opening and cannot dive to it: one step in is enough)
            let t = self
                .active_lease
                .as_ref()
                .and_then(|l| l.tunnel.as_ref())
                .unwrap();
            goal = step_in(&self.world, &t.area, feet).unwrap_or(goal);
        }
        let d = dist(goal, feet);
        // on a route: it may lead away for a long time first, out at one end, round the hill and in at the other (that
        // counted as stuck, and the bots in the road tunnel dropped it on every tick). One that falls short counts too:
        // it ends nearer than it began, and so far off the world beyond is not loaded yet.
        let on_route = self.stepper.has_path() && self.path_target == Some(goal);
        let gave_up = {
            let l = self.active_lease.as_mut().unwrap();
            l.progress_tick = now;
            // (from the shaft of one mine to the next it is not that far, but bots bobbed in a flooded one for so long)
            let longest = if l.tunnel.as_ref().is_some_and(|t| t.mine.is_some()) {
                LONGEST_WAY / 2
            } else {
                LONGEST_WAY
            };
            if on_route && now < l.started_tick + longest {
                l.travel_best.1 = now;
            }
            // the goal changes at the opening: the count starts again
            if d < l.travel_best.0 - 4.0
                || (self.path_target != Some(goal) && d > l.travel_best.0 + 8.0)
            {
                l.travel_best = (d, now);
            }
            now > l.travel_best.1 + GIVE_UP
        };
        if gave_up {
            let l = self.active_lease.as_mut().unwrap();
            l.travel_best = (f64::MAX, now);
            let t = l.tunnel.as_mut().unwrap();
            // (an end in the open is an opening every 4 blocks: 90 s for each of them made 18 minutes)
            t.way = next_way(&t.ways, t.way);
            t.through = None;
            if t.way >= t.ways.len() {
                return self
                    .tunnel_give_up(
                        tx,
                        &format!("no way on foot to the tunnel section: {d:.0} blocks short"),
                    )
                    .await;
            }
            return Ok(());
        }
        if self.tick_num % 100 == 0 {
            crate::ledger::emit(
                json!({"event":"tunnel_travel","worker":self.name,"pos":self.pose.xyz,"goal":goal,"inside":indoors,
                    "has_path":self.stepper.has_path(),"cells":self.stepper.waypoints.len(),"short":self.walk_short==Some(goal),
                    "next":self.stepper.waypoints.iter().take(4).map(|w| [w.0,w.1,w.2]).collect::<Vec<_>>(),
                    "last":self.stepper.waypoints.back().map(|w| [w.0,w.1,w.2]),"blocked":self.stepper.short,
                    "wp_ticks":self.stepper.wp_ticks}),
            );
        }
        if on_route {
            self.chase = None;
        }
        let stalled = self.stall_ticks((goal.0, goal.1 + 8192, goal.2), d);
        self.expire_fallback_path();
        if self.tunnel_climb(tx, feet, goal, stalled, false).await? {
            return Ok(());
        }
        // shut in under rock beside the tunnel: up into it where its floor is open, else the section is for another bot
        if stalled > 200
            && !indoors
            && !on_route
            && (2..=64).any(|d| self.world.is_solid(feet.0, feet.1 + d, feet.2))
        {
            let area = self.tunnel().area.clone();
            let near = area.iter().map(|b| {
                (
                    feet.0.clamp(b.x, b.east),
                    feet.1.clamp(b.y, b.top),
                    feet.2.clamp(b.z, b.south),
                )
            });
            if let Some(n) = near.min_by(|a, b| dist(*a, feet).total_cmp(&dist(*b, feet))) {
                if self.tunnel_climb(tx, feet, n, stalled, true).await? {
                    return Ok(());
                }
            }
            if stalled > 600 && self.walk_short == Some(goal) {
                return self
                    .tunnel_give_up(tx, "no way on foot to the tunnel section: shut in a cave")
                    .await;
            }
        }
        // a plug against water that stands across the dug tunnel: out of the way
        if stalled > 60 && !on_route && !self.stepper.has_path() {
            let t = self
                .active_lease
                .as_ref()
                .and_then(|l| l.tunnel.as_ref())
                .unwrap();
            if let Some(c) = clutter(&self.world, &t.area, feet, goal) {
                self.world.own_placed.insert(c);
                self.tunnel().door = Some(c);
                if matches!(
                    self.drive_break(tx, c).await?,
                    DigResult::Breaking | DigResult::Done
                ) {
                    return Ok(());
                }
            }
        }
        if stalled > 200 && !on_route && !(self.stepper.has_path() && self.path_target.is_none()) {
            // in a hole: up on a pillar, or down from one. Rock is not dug (World::dig_only).
            self.stepper.clear_path();
            self.path_target = None;
            // (in the tunnel also over a gap in its floor, a cave that crosses it)
            let bridge = inside(&self.tunnel().area, feet);
            self.unstick_toward(tx, [goal.0, goal.1, goal.2], true, bridge)
                .await?;
            if stalled > 500 {
                self.chase = None;
            }
            return Ok(());
        }
        // or whatever cell on the way is as good: at the section's face, or (from outside) in the open tunnel. The
        // place itself may be gone, dug away from under it.
        let l = self.active_lease.as_ref().unwrap();
        let good: Vec<Box3> = if goal == way.1 {
            l.boxes
                .iter()
                .map(|b| Box3 {
                    x: b.x - 1,
                    z: b.z - 1,
                    east: b.east + 1,
                    south: b.south + 1,
                    ..*b
                })
                .collect()
        } else {
            close_to(&l.tunnel.as_ref().unwrap().area, goal, BY_OPENING)
        };
        self.tunnel_walk(goal, &good);
        Ok(())
    }

    /// Out of a hole. True while at it.
    async fn tunnel_climb(
        &mut self,
        tx: &mut WireWriter,
        feet: Cell,
        goal: Cell,
        stalled: u64,
        cave: bool,
    ) -> Result<bool> {
        let now = self.tick_num;
        if self.tunnel().climb.is_none()
            && stalled > 100
            && stalled % 100 == 1
            && !self.stepper.has_path()
            && self.inv.has_placeable_block(None)
        {
            let spot = climb_spot(
                &self.world,
                nearest_standable(&self.world, feet),
                goal,
                cave,
            );
            self.tunnel().climb = spot.map(|(c, top)| (c, top, now));
            if spot.is_some() {
                crate::ledger::emit(
                    json!({"event":"tunnel_climb","worker":self.name,"pos":feet,"goal":goal,"spot":spot}),
                );
            }
        }
        let Some((c, top, since)) = self.tunnel().climb else {
            return Ok(false);
        };
        if feet.1 >= top && self.stepper.on_ground || now > since + 800 {
            self.tunnel().climb = None;
            self.stepper.clear_path();
            self.path_target = None;
            self.chase = None;
            return Ok(false);
        }
        if (feet.0, feet.2) == (c.0, c.2) {
            self.stepper.clear_path();
            let cell = self.pillar_target_cell(c.0, c.2);
            self.try_place_block(tx, cell, None).await?;
            // (it stays below the tunnel: the clean-up at the end of the section took it down under the bot's feet, and
            // the bot was back in the cave)
            if off(&self.tunnel().area, cell) > 0 {
                self.world.own_placed.remove(&cell);
            }
        } else if !self.stepper.has_path() {
            let start = nearest_standable(&self.world, feet);
            let roof = self.world.roof.take();
            let path = movement::find_path(
                &self.world,
                start,
                |x, _, z| (x, z) == (c.0, c.2),
                |x, y, z| ((x - c.0).abs() + (y - c.1).abs() + (z - c.2).abs()) * 10,
                20_000,
            );
            self.world.roof = roof;
            match path {
                Some(p) if !p.is_empty() => self.stepper.set_path(p),
                _ => self.tunnel().climb = None,
            }
        }
        self.path_target = None;
        Ok(true)
    }

    /// Walks to exactly this cell, or into one of the `good` boxes; after a search that fell short, the next one looks much further (round the hill).
    fn tunnel_walk(&mut self, goal: Cell, good: &[Box3]) {
        if self.path_target == Some(goal)
            && (self.stepper.has_path() || self.tick_num < self.repath_cooldown_until)
        {
            return;
        }
        self.path_target = Some(goal);
        let start = nearest_standable(&self.world, self.pose.block_pos());
        let wide = self.walk_short == Some(goal);
        let far = wide && self.tunnel().far;
        let budget = if far {
            DETOUR_NODES
        } else if wide {
            WIDE_NODES
        } else {
            path_budget(start, goal, 35_000)
        };
        let path = movement::find_path(
            &self.world,
            start,
            |x, y, z| {
                (x, z) == (goal.0, goal.2) && (y - goal.1).abs() <= 1 || off(good, (x, y, z)) == 0
            },
            |x, y, z| ((x - goal.0).abs() + (y - goal.1).abs() + (z - goal.2).abs()) * 10,
            budget,
        );
        let full = path
            .as_ref()
            .and_then(|p| p.last())
            .is_some_and(|c| (c.0, c.2) == (goal.0, goal.2) || off(good, *c) == 0);
        self.walk_short = (!full).then_some(goal);
        let path = path.filter(|p| !p.is_empty());
        self.tunnel().far = wide && !full && path.is_none();
        if let Some(p) = path {
            self.stepper.set_path(p);
        }
        if !full {
            self.repath_cooldown_until = self.tick_num
                + if far {
                    200
                } else if wide {
                    40
                } else {
                    6
                };
        }
    }

    pub(super) async fn tunnel_give_up(&mut self, tx: &mut WireWriter, why: &str) -> Result<()> {
        crate::ledger::emit(
            json!({"event":"lease_unreached","worker":self.name,"why":why,"pos":self.pose.xyz}),
        );
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx, pb.pos).await?;
        }
        self.chase = None;
        let feet = self.pose.block_pos();
        if why.starts_with("no way on foot") && self.tunnel().mine.is_some() {
            self.stranded_at(feet);
        }
        let lease = self.active_lease.take().unwrap();
        self.report_lease(
            tx,
            lease,
            "DEFERRED".to_owned(),
            format!("{why} (bot at {}, {}, {})", feet.0, feet.1, feet.2),
        )
        .await
    }

    /// The nearest of `cells` (by where the eye is), keeping to the one at hand.
    fn tunnel_next(&self, cells: &[Cell], at: Option<Cell>) -> Option<Cell> {
        if let Some(c) = at.filter(|c| cells.contains(c)) {
            return Some(c);
        }
        let p = self.pose.xyz;
        cells.iter().copied().min_by(|a, b| {
            let d = |c: &Cell| dist_to_block(p[0], p[1] + 1.62, p[2], c.0, c.1, c.2);
            d(a).total_cmp(&d(b))
        })
    }

    /// To a hole out of reach on the tunnel's own floor: where it can be clicked, or else beside the column under it, for
    /// a pillar. True while walking. (The chase wants to be within 3.7 of a block. The floor is farther than that from a
    /// roof 5 high, the floor of a cave beside it was not: the bot went round through the cave to close the hole from
    /// outside, was fetched back in and went again, until the section failed.)
    fn seal_walk(&mut self, cell: Cell) -> bool {
        let feet = self.pose.block_pos();
        let now = self.tick_num;
        let t = self
            .active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .unwrap();
        if off(&t.area, feet) > 0 || now < t.seal_look {
            return false;
        }
        if self.stepper.has_path() && self.path_target == Some(cell) {
            return true;
        }
        let beside = |x: i32, z: i32| (x - cell.0).abs() <= 1 && (z - cell.2).abs() <= 1;
        if t.under == Some(cell) && beside(feet.0, feet.2) {
            return false;
        }
        let Some((sup, _)) = self.world.find_place_support(cell.0, cell.1, cell.2) else {
            return false;
        };
        let start = nearest_standable(&self.world, feet);
        let area = &t.area;
        let clicks =
            |x: i32, y: i32, z: i32| off(area, (x, y, z)) == 0 && clicks_from((x, y, z), sup);
        let under = |x: i32, y: i32, z: i32| off(area, (x, y, z)) == 0 && beside(x, z);
        let far =
            |x: i32, _: i32, z: i32| ((x - cell.0).abs() + (z - cell.2).abs() - 6).max(0) * 10;
        let to_click = movement::find_path(&self.world, start, clicks, far, 8_000)
            .filter(|p| p.last().is_some_and(|c| clicks(c.0, c.1, c.2)));
        let way = to_click.or_else(|| {
            movement::find_path(&self.world, start, under, far, 8_000)
                .filter(|p| p.last().is_none_or(|c| under(c.0, c.1, c.2)))
        });
        let t = self.tunnel();
        match way {
            Some(p) if !p.is_empty() => {
                t.under = None;
                self.stepper.set_path(p);
                self.path_target = Some(cell);
                true
            }
            Some(_) => {
                t.under = Some(cell);
                false
            }
            None => {
                t.seal_look = now + 40;
                false
            }
        }
    }

    /// Whether the bot stands under this hole to go up to it: no walk to a better place (see `seal_walk`).
    pub(super) fn under_hole(&self, cell: Cell) -> bool {
        self.active_lease
            .as_ref()
            .and_then(|l| l.tunnel.as_ref())
            .is_some_and(|t| t.under == Some(cell))
    }

    /// True while a hole is being closed.
    async fn tunnel_seal(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let (at, open) = {
            let t = self
                .active_lease
                .as_ref()
                .and_then(|l| l.tunnel.as_ref())
                .unwrap();
            if t.seal.is_empty() {
                return Ok(false);
            }
            let w = &self.world;
            let open: Vec<Cell> = t
                .seal
                .iter()
                .copied()
                .filter(|c| !w.is_solid(c.0, c.1, c.2))
                .collect();
            (t.at, open)
        };
        // from the rim inwards: a cell with nothing beside it has to wait
        let ready: Vec<Cell> = open
            .iter()
            .copied()
            .filter(|c| self.world.find_place_support(c.0, c.1, c.2).is_some())
            .collect();
        // (the floor before the walls: with few blocks at hand the way on matters most)
        let under = self
            .active_lease
            .as_ref()
            .unwrap()
            .boxes
            .iter()
            .map(|b| b.y)
            .min()
            .unwrap_or(i32::MIN);
        let floor: Vec<Cell> = ready.iter().copied().filter(|c| c.1 < under).collect();
        let ready = if floor.is_empty() { ready } else { floor };
        let Some(cell) = self.tunnel_next(&ready, at.map(|a| a.0)) else {
            if self.pending_places.is_empty() {
                let left = open.len();
                self.tunnel().seal.clear();
                self.tunnel().at = None;
                self.chase = None;
                crate::ledger::emit(
                    json!({"event":"tunnel_sealed","worker":self.name,"left":left}),
                );
                return Ok(false);
            }
            return Ok(true);
        };
        let now = self.tick_num;
        let since = at.filter(|a| a.0 == cell).map_or(now, |a| a.1);
        self.tunnel().at = Some((cell, since));
        let mut drop_it = now > since + 3 * CELL_TICKS;
        if !drop_it && stands_in(self.pose.xyz, cell) {
            // out of the hole it is about to close, into the tunnel
            if self.stepper.has_path() {
                return Ok(true);
            }
            let boxes = &self.active_lease.as_ref().unwrap().boxes;
            let path = movement::find_path(
                &self.world,
                nearest_standable(&self.world, self.pose.block_pos()),
                |x, y, z| off(boxes, (x, y, z)) == 0 && (x, z) != (cell.0, cell.2),
                |x, y, z| off(boxes, (x, y, z)) * 10,
                4_000,
            );
            if let Some(p) = path.filter(|p| !p.is_empty()) {
                self.stepper.set_path(p);
                self.path_target = None;
                return Ok(true);
            }
        }
        match self.try_place_block(tx, cell, Some("cobblestone")).await? {
            PlaceOutcome::Placed => {
                // (it stays: not one of the pillars that are taken down)
                self.world.own_placed.remove(&cell);
                self.active_lease.as_mut().unwrap().progress_tick = now;
                let t = self.tunnel();
                t.at = None;
                let n = t.tries.entry(cell).or_default();
                *n += 1;
                drop_it = *n >= SEAL_TRIES;
                self.chase = None;
            }
            PlaceOutcome::TooFar => {
                if !self.seal_walk(cell) {
                    drop_it |= self.chase_out_of_reach(tx, cell).await?;
                }
            }
            PlaceOutcome::NoSupport => drop_it = true,
            PlaceOutcome::NoBlocks => {
                if !self.fetch_drop_for_blocks() && now > since + 40 {
                    let base = self.base.as_ref().map(|b| b.1.clone());
                    let asked = self
                        .trip_unmet_until
                        .get("cobblestone")
                        .is_some_and(|t| *t > now);
                    // (not out of a strip mine: up, five minutes from chest to chest and down again for one hole, three times.
                    // Whoever needs a floor there lays it)
                    let mine = self.tunnel().mine.is_some();
                    if base.is_some_and(|b| b.has_tools() && b.restock) && !asked && !mine {
                        self.start_trip("restock cobblestone".into());
                        return Ok(true);
                    }
                    // (it waited 20 s at every one of 41 holes, none of which it could close)
                    let n = open.len() as u32;
                    let t = self.tunnel();
                    t.no_blocks = n;
                    t.seal.clear();
                    t.at = None;
                    self.chase = None;
                    crate::ledger::emit(
                        json!({"event":"seal_no_blocks","worker":self.name,"left":n}),
                    );
                    return Ok(false);
                }
            }
            PlaceOutcome::Cooldown | PlaceOutcome::NeedJumpWait => {}
        }
        if drop_it {
            crate::ledger::emit(
                json!({"event":"seal_give_up","worker":self.name,"cell":cell,"pos":self.pose.xyz}),
            );
            let t = self.tunnel();
            t.seal.retain(|c| *c != cell);
            t.at = None;
            self.chase = None;
        }
        Ok(true)
    }

    /// True while there are torches to set. The section is dug clean by now.
    pub(super) async fn tunnel_torches(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let Some(t) = self.active_lease.as_ref().and_then(|l| l.tunnel.as_ref()) else {
            return Ok(false);
        };
        if t.torches.is_empty() {
            return Ok(false);
        }
        let left: Vec<Cell> = t
            .torches
            .iter()
            .copied()
            .filter(|c| !is_torch(&self.world, *c))
            .collect();
        let at = t.at;
        let Some(cell) = self.tunnel_next(&left, at.map(|a| a.0)) else {
            // the server may yet refuse one: its word comes some ticks after the click
            if self.pending_places.is_empty() && self.tick_num > self.last_place_tick + 10 {
                self.tunnel().torches.clear();
            }
            return Ok(true);
        };
        let now = self.tick_num;
        if self.inv.count_item_named("torch") == 0 && self.pending_places.is_empty() {
            let base = self.base.as_ref().map(|b| b.1.clone());
            let asked = self.trip_unmet_until.get("torch").is_some_and(|t| *t > now);
            if base.is_some_and(|b| b.has_tools() && b.restock) && !asked {
                self.start_trip("restock torch".into());
                return Ok(true);
            }
            let n = left.len() as u32;
            let t = self.tunnel();
            t.no_torch = n;
            t.torches.clear();
            return Ok(false);
        }
        let since = at.filter(|a| a.0 == cell).map_or(now, |a| a.1);
        self.tunnel().at = Some((cell, since));
        let mut drop_it = now > since + CELL_TICKS;
        match self
            .try_place_block_opts(tx, cell, Some("torch"), true)
            .await?
        {
            PlaceOutcome::Placed => {
                self.world.own_placed.remove(&cell);
                self.active_lease.as_mut().unwrap().progress_tick = now;
            }
            PlaceOutcome::TooFar => {
                self.walk_toward(cell);
            }
            PlaceOutcome::NoSupport => {
                // over a shallow cave that gets daylight, which is not closed: a block to stand on first
                match under_torch(&self.world, cell) {
                    Some(under) => {
                        if matches!(
                            self.try_place_block_opts(tx, under, None, true).await?,
                            PlaceOutcome::TooFar
                        ) {
                            self.walk_toward(cell);
                        }
                    }
                    None => drop_it = true,
                }
            }
            PlaceOutcome::NoBlocks | PlaceOutcome::Cooldown | PlaceOutcome::NeedJumpWait => {}
        }
        if drop_it {
            crate::ledger::emit(
                json!({"event":"torch_give_up","worker":self.name,"cell":cell,"pos":self.pose.xyz}),
            );
            let t = self.tunnel();
            t.torches.retain(|c| *c != cell);
            t.at = None;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_roof_follows_a_slope() {
        let r = roof(&[
            Box3::from_bounds([0, 64, 0, 3, 67, 2]),
            Box3::from_bounds([4, 65, 0, 7, 68, 2]),
        ]);
        assert_eq!(
            (r[&(3, 1)], r[&(4, 1)], r[&(-5, 1)], r[&(3, -2)]),
            ((62, 67), (63, 68), (62, 67), (62, 68))
        );
        assert!(!r.contains_key(&(-6, 1)));
    }

    #[test]
    fn a_bot_holds_to_its_goal_at_the_mouth() {
        assert!(goes_on(None, true, false, false), "in the tunnel: on");
        assert!(
            !goes_on(Some(false), true, false, false),
            "one step in on its way round: to the opening still"
        );
        assert!(
            goes_on(Some(true), false, false, false),
            "one step out: on still"
        );
        assert!(
            !goes_on(Some(true), true, false, true),
            "no route through here: round to the opening"
        );
        assert!(
            goes_on(Some(false), false, true, true),
            "at the opening: on"
        );
    }

    #[test]
    fn only_the_tunnel_close_to_the_opening_will_do() {
        let ends = [
            Box3::from_bounds([0, 64, 0, 3, 67, 20]),
            Box3::from_bounds([0, 64, 200, 3, 67, 220]),
        ];
        let near = close_to(&ends, (1, 64, -1), 8);
        assert_eq!(near.len(), 1);
        assert_eq!(
            (off(&near, (1, 64, 7)), off(&near, (1, 64, 210)) > 0),
            (0, true)
        );
    }

    #[test]
    fn leaves_by_the_opening_of_its_own_part() {
        let area = [
            Box3::from_bounds([0, 64, 0, 4, 67, 20]),
            Box3::from_bounds([0, 64, 100, 4, 67, 160]),
            Box3::from_bounds([0, 65, 161, 4, 68, 200]),
        ];
        let exits = [(2, 64, -1), (2, 65, 201)];
        assert_eq!(
            exit_for(&area, &exits, (2, 64, 100), (2, 64, -1)),
            Some((2, 65, 201))
        );
        assert_eq!(
            exit_for(&area, &exits, (2, 64, 10), (2, 64, -1)),
            None,
            "its own opening"
        );
        assert_eq!(
            exit_for(&area, &exits, (30, 64, 50), (2, 64, -1)),
            None,
            "outside"
        );
        assert!(
            clicks_from((2, 64, 10), (2, 69, 10)),
            "a roof 5 high from the floor"
        );
        assert!(!clicks_from((2, 64, 10), (2, 72, 10)));
        assert_eq!(
            way_out(&area, &exits, (2, 64, 100), (2, 64, -1)),
            Some(Some((2, 65, 201)))
        );
        assert_eq!(
            way_out(&area, &exits, (2, 64, 10), (2, 64, -1)),
            Some(None),
            "in, but the right part"
        );
        assert_eq!(
            way_out(&area, &exits, (2, 65, 200), (2, 64, -1)),
            None,
            "at the exit"
        );
        assert_eq!(
            way_out(&area, &exits, (30, 64, 50), (2, 64, -1)),
            None,
            "outside it is out, not undecided"
        );
    }

    #[test]
    fn tries_no_opening_beside_one_that_failed() {
        let at = |z| ((441, -60, z), (441, -60, z));
        let ways = [at(291), at(295), at(311), at(39), at(43)];
        assert_eq!((next_way(&ways, 0), next_way(&ways, 3)), (3, 5));
        assert_eq!(next_way(&ways[..3], 0), 3);
    }

    #[test]
    fn cleans_up_only_where_it_is_not_called_back() {
        let t = TunnelWork::default();
        let section = [Box3::from_bounds([464, -60, 40, 467, -56, 46])];
        assert!(!t.in_range(&section, (439, -52, 56)));
        assert!(t.in_range(&section, (450, -52, 56)));
    }

    #[test]
    fn climbs_out_where_the_hole_is_open() {
        let mut w = World::default();
        let rock = vec![crate::world::SectionStorage::Uniform(9); 24];
        w.chunks.insert(
            (0, 0),
            crate::world::ChunkColumn {
                min_y: -64,
                sections: rock,
            },
        );
        for x in 2..=8 {
            for y in -58..=-56 {
                w.set_block(x, y, 5, 0); // the cave
            }
        }
        for y in -55..=-46 {
            w.set_block(7, y, 5, 0); // the shaft it fell down
        }
        for x in 7..=14 {
            for y in -48..=-46 {
                w.set_block(x, y, 5, 0); // the tunnel over it
            }
        }
        let spot = climb_spot(&w, (3, -58, 5), (14, -48, 5), false);
        assert_eq!(spot, Some(((7, -58, 5), -48)));
    }

    #[test]
    fn climbs_out_of_a_big_cave_too() {
        let mut w = World::default();
        for cx in 0..5 {
            for cz in 0..5 {
                let rock = vec![crate::world::SectionStorage::Uniform(9); 24];
                w.chunks.insert(
                    (cx, cz),
                    crate::world::ChunkColumn {
                        min_y: -64,
                        sections: rock,
                    },
                );
            }
        }
        for x in 2..=70 {
            for z in 2..=70 {
                for y in -58..=-56 {
                    w.set_block(x, y, z, 0); // the cave
                }
            }
        }
        for x in 36..=43 {
            for y in -55..=-53 {
                w.set_block(x, y, 36, 0); // the tunnel, its floor open over the cave up to x 39
            }
        }
        for x in 36..=39 {
            w.set_block(x, -56, 36, 0);
        }
        for x in 40..=43 {
            for y in -58..=-56 {
                w.set_block(x, y, 36, 9);
            }
        }
        assert_eq!(
            climb_spot(&w, (39, -58, 37), (43, -55, 36), false),
            None,
            "one walks on from there"
        );
        assert_eq!(
            climb_spot(&w, (39, -58, 37), (43, -55, 36), true),
            Some(((39, -58, 36), -55))
        );
    }

    #[test]
    fn a_plug_across_the_tunnel_is_taken_out() {
        let mut w = World::default();
        let air = vec![crate::world::SectionStorage::Uniform(0); 24];
        w.chunks.insert(
            (0, 0),
            crate::world::ChunkColumn {
                min_y: -64,
                sections: air,
            },
        );
        let cobble = registry::find_block_by_name("cobblestone")
            .unwrap()
            .start_id;
        let area = [Box3::from_bounds([0, 60, 4, 12, 62, 6])];
        w.set_block(6, 60, 5, cobble);
        w.set_block(6, 61, 5, cobble);
        assert_eq!(
            clutter(&w, &area, (5, 60, 5), (12, 60, 5)),
            Some((6, 61, 5))
        );
        assert_eq!(clutter(&w, &area, (7, 60, 5), (12, 60, 5)), None); // behind it
        assert_eq!(clutter(&w, &area[..0], (5, 60, 5), (12, 60, 5)), None);
    }

    #[test]
    fn water_that_runs_along_the_tunnel_holds_nothing_back() {
        let mut w = World::default();
        let rock = vec![crate::world::SectionStorage::Uniform(9); 24];
        w.chunks.insert(
            (0, 0),
            crate::world::ChunkColumn {
                min_y: -64,
                sections: rock,
            },
        );
        let water = registry::find_block_by_name("water").unwrap().start_id;
        w.set_block(5, 60, 5, water + 3);
        assert!(w.touches_fluid_side_or_top(6, 60, 5));
        w.dig_only = Some(vec![Box3::from_bounds([0, 60, 4, 7, 62, 6])]);
        assert!(
            !w.touches_fluid_side_or_top(6, 60, 5) && w.adjacent_fluid_cells(6, 60, 5).is_empty()
        );
        // the floor under it is dug on like any other
        let stair = [Box3::from_bounds([5, 58, 5, 5, 60, 5])];
        w.dig_only.as_mut().unwrap().extend(stair);
        let todo = clear_candidates(&w, &stair, &[], None, &HashSet::new(), false);
        assert_eq!(
            todo.iter().map(|c| (c.0, c.1, c.2)).collect::<Vec<_>>(),
            vec![(5, 59, 5)]
        );
        w.set_block(5, 60, 5, water); // a source does
        assert!(w.touches_fluid_side_or_top(6, 60, 5));
        w.set_block(5, 63, 5, water + 3); // and what comes in through the roof
        assert_eq!(w.adjacent_fluid_cells(5, 62, 5), vec![(5, 63, 5)]);
    }

    #[test]
    fn at_an_opening_under_water_it_goes_in_first() {
        let mut w = World::default();
        let air = vec![crate::world::SectionStorage::Uniform(0); 24];
        w.chunks.insert(
            (0, 0),
            crate::world::ChunkColumn {
                min_y: -64,
                sections: air,
            },
        );
        let water = registry::find_block_by_name("water").unwrap().start_id;
        for x in 0..10 {
            w.set_block(x, 59, 5, 9);
        }
        let area = [Box3::from_bounds([4, 60, 5, 9, 62, 5])];
        assert_eq!(step_in(&w, &area, (3, 60, 5)), None); // dry
        w.set_block(3, 60, 5, water);
        assert_eq!(step_in(&w, &area, (3, 60, 5)), Some((4, 60, 5)));
        assert_eq!(step_in(&w, &area, (4, 60, 5)), None); // in
        assert_eq!(step_in(&w, &area, (2, 61, 5)), Some((4, 60, 5))); // on the edge
        for x in 4..8 {
            w.set_block(x, 60, 5, 9);
            w.set_block(x, 61, 5, 9);
            w.set_block(x, 62, 5, 9);
        }
        assert_eq!(step_in(&w, &area, (3, 60, 5)), None); // nothing dug: that is done from outside
    }

    #[test]
    fn a_mob_in_a_side_cave_is_not_followed() {
        let mut w = World::default();
        let air = vec![crate::world::SectionStorage::Uniform(0); 24];
        w.chunks.insert(
            (0, 0),
            crate::world::ChunkColumn {
                min_y: -64,
                sections: air,
            },
        );
        w.set_block(9, 64, 5, 9);
        let area = [Box3::from_bounds([0, 60, 4, 7, 62, 6])];
        assert!(into_cave(&w, &area, (5, 60, 5), (9, 60, 5)));
        assert!(!into_cave(&w, &area, (5, 60, 5), (10, 60, 5))); // open sky: out at the mouth
        assert!(!into_cave(&w, &area, (5, 60, 5), (7, 60, 5)));
        assert!(!into_cave(&w, &area, (9, 60, 5), (9, 61, 5))); // already there: out by any way
    }

    #[test]
    fn a_plugged_opening_gets_a_door() {
        let mut w = World::default();
        let air = vec![crate::world::SectionStorage::Uniform(0); 24];
        w.chunks.insert(
            (0, 0),
            crate::world::ChunkColumn {
                min_y: -64,
                sections: air,
            },
        );
        let id = |n: &str| registry::find_block_by_name(n).unwrap().start_id;
        assert_eq!(door(&w, (5, 60, 5), 62), None);
        for y in 60..=62 {
            w.set_block(5, y, 5, id("cobblestone"));
        }
        assert_eq!(door(&w, (5, 60, 5), 62), None); // no water: a hole closed on purpose
        w.set_block(4, 62, 5, id("water"));
        assert_eq!(door(&w, (5, 60, 5), 62), Some((5, 62, 5)));
        w.set_block(5, 62, 5, 0);
        w.set_block(4, 61, 5, id("water"));
        assert_eq!(door(&w, (5, 60, 5), 62), Some((5, 61, 5)));
    }

    #[test]
    fn a_torch_over_a_hole_gets_a_floor_from_below() {
        let mut w = World::default();
        let rock = vec![crate::world::SectionStorage::Uniform(9); 24];
        w.chunks.insert(
            (0, 0),
            crate::world::ChunkColumn {
                min_y: -64,
                sections: rock,
            },
        );
        for x in 4..=10 {
            for z in 4..=10 {
                for y in -52..=-46 {
                    w.set_block(x, y, z, 0);
                }
            }
        }
        assert_eq!(under_torch(&w, (7, -50, 7)), Some((7, -52, 7)));
        w.set_block(7, -52, 7, 9);
        assert_eq!(under_torch(&w, (7, -50, 7)), Some((7, -51, 7)));
        w.set_block(7, -51, 7, 9);
        assert_eq!(under_torch(&w, (7, -50, 7)), None);
    }

    #[test]
    fn inside_is_not_on_top() {
        let b = [Box3::from_bounds([0, 64, 0, 9, 67, 3])];
        assert!(inside(&b, (5, 64, 1)) && inside(&b, (-2, 64, 1)) && inside(&b, (11, 63, 1)));
        assert!(!inside(&b, (5, 68, 1)) && !inside(&b, (5, 80, 1)));
        assert_eq!(off(&b, (12, 64, 1)), 3);
        assert_eq!(off(&b, (5, 80, 1)), 13);
    }
}
