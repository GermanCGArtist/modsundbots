//! 20 Hz physics stepper, collision guard, and 3D A* pathfinder.

use crate::fasthash::FxHashMap;
use crate::protocol::Pose;
use crate::world::World;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};

/// Half the player box width (0.6), less a hair so a box exactly touching a block face does not collide. A
/// narrower box lets the bot step where the server finds it inside a block and snaps it back.
const PLAYER_HALF_W: f64 = 0.3 - 1e-6;
/// The vanilla 1.8, less a hair so that a head just touching a ceiling is clear of it. At 1.78 a bot floating
/// under a lid sent positions with its head in the block; the server set it back every tick, which restarted its
/// dig each time (drown_escape under two layers of glass).
const PLAYER_H: f64 = 1.8 - 1.0e-5;
const WALK_SPEED: f64 = 0.21;
/// Sprinting on the ground: vanilla's 1.3 times walking (0.2806 blocks a tick).
const SPRINT_SPEED: f64 = 0.27;
const WATER_SPEED: f64 = 0.11;
const JUMP_VY: f64 = 0.42;

#[inline]
pub fn is_open_for_body(world: &World, x: i32, y: i32, z: i32) -> bool {
    world
        .info(x, y, z)
        .is_some_and(|b| !b.is_solid() && !b.is_lava())
}

pub fn is_standable(world: &World, x: i32, y: i32, z: i32) -> bool {
    is_open_for_body(world, x, y, z)
        && is_open_for_body(world, x, y + 1, z)
        && (world.holds(x, y - 1, z) || world.is_water(x, y, z) || world.is_water(x, y - 1, z))
}

#[allow(dead_code)]
pub fn is_standable_dry(world: &World, x: i32, y: i32, z: i32) -> bool {
    world.holds(x, y - 1, z) && world.is_passable(x, y, z) && world.is_passable(x, y + 1, z)
}

/// Whether the player's box at this position is free of blocks and lava.
pub fn aabb_clear(world: &World, x: f64, y: f64, z: f64) -> bool {
    !aabb_any(x, y, z, |bx, by, bz| !is_open_for_body(world, bx, by, bz))
}

/// Over a fence, a closed gate or a wall: those are 1.5 high, half a block of this cell is theirs.
fn over_tall(world: &World, x: i32, y: i32, z: i32) -> bool {
    world.info(x, y - 1, z).is_some_and(|b| b.tall)
}

/// Whether the server stops a walk from `from` to `to` (at the same height) at the top of a fence beside the way. Off it is
/// fine. (A bot on the fill cut the corner of a fence one block down, and was set back every tick for 3 minutes.)
fn fence_stops(world: &World, from: [f64; 3], to: [f64; 3]) -> bool {
    let y = from[1].floor() as i32;
    if from[1] - f64::from(y) >= 0.5
        || world.is_water(from[0].floor() as i32, y, from[2].floor() as i32)
    {
        return false;
    }
    let off = |p: [f64; 3], bx: i32, bz: i32| {
        (p[0] - f64::from(bx) - 0.5)
            .abs()
            .max((p[2] - f64::from(bz) - 0.5).abs())
    };
    aabb_any(to[0], f64::from(y), to[2], |bx, by, bz| {
        by == y && over_tall(world, bx, y, bz) && off(to, bx, bz) < off(from, bx, bz) - 1e-9
    })
}

/// Whether lava reaches into the player's box.
pub fn in_lava(world: &World, x: f64, y: f64, z: f64) -> bool {
    aabb_any(x, y, z, |bx, by, bz| world.is_lava(bx, by, bz))
}

fn aabb_any(x: f64, y: f64, z: f64, hit: impl Fn(i32, i32, i32) -> bool) -> bool {
    let min_x = (x - PLAYER_HALF_W).floor() as i32;
    let max_x = (x + PLAYER_HALF_W).floor() as i32;
    let min_y = (y + 0.0005).floor() as i32;
    let max_y = (y + PLAYER_H).floor() as i32;
    let min_z = (z - PLAYER_HALF_W).floor() as i32;
    let max_z = (z + PLAYER_HALF_W).floor() as i32;
    (min_y..=max_y).any(|by| (min_z..=max_z).any(|bz| (min_x..=max_x).any(|bx| hit(bx, by, bz))))
}

pub fn look_at(eye_x: f64, eye_y: f64, eye_z: f64, tx: f64, ty: f64, tz: f64) -> (f32, f32) {
    let dx = tx - eye_x;
    let dy = ty - eye_y;
    let dz = tz - eye_z;
    let horiz = (dx * dx + dz * dz).sqrt().max(1e-6);
    let yaw = ((-dx).atan2(dz).to_degrees()) as f32;
    let pitch = ((-dy).atan2(horiz).to_degrees()) as f32;
    (yaw, pitch.clamp(-90.0, 90.0))
}

#[derive(Copy, Clone, Eq, PartialEq)]
struct Node {
    f: i32,
    g: i32,
    pos: (i32, i32, i32),
}

impl Ord for Node {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .f
            .cmp(&self.f)
            .then_with(|| other.g.cmp(&self.g))
            .then_with(|| self.pos.cmp(&other.pos))
    }
}

impl PartialOrd for Node {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Extra path cost of a step with the head under water.
const SUBMERGED_COST: i32 = 40;

pub fn find_path<G, H>(
    world: &World,
    start: (i32, i32, i32),
    goal_fn: G,
    heuristic: H,
    max_nodes: usize,
) -> Option<Vec<(i32, i32, i32)>>
where
    G: Fn(i32, i32, i32) -> bool,
    H: Fn(i32, i32, i32) -> i32,
{
    let _t = crate::prof::PATH.time();
    if goal_fn(start.0, start.1, start.2) {
        return Some(Vec::new());
    }

    let mut open = BinaryHeap::new();
    // per cell: the best cost so far and the cell it came from (one map, one hash per node)
    let mut nodes: FxHashMap<(i32, i32, i32), (i32, (i32, i32, i32))> =
        FxHashMap::with_capacity_and_hasher(4096, Default::default());

    let start_h = heuristic(start.0, start.1, start.2);
    nodes.insert(start, (0, start));
    open.push(Node {
        f: start_h,
        g: 0,
        pos: start,
    });

    let mut best_partial = start;
    let mut best_partial_h = start_h;
    // the nearest cell under water, taken only when no dry one is nearer than the start: half a route that ends in a
    // flooded cave drowned a bot (terrain_nav/4baf0039e0)
    let mut best_wet = start;
    let mut best_wet_h = start_h;
    let mut expanded = 0usize;

    while let Some(Node { g, pos: cur, .. }) = open.pop() {
        if g > nodes.get(&cur).map_or(i32::MAX, |n| n.0) {
            continue;
        }
        if goal_fn(cur.0, cur.1, cur.2)
            && (world.roof.is_none() || !world.off_tunnel(cur.0, cur.1, cur.2))
        {
            return Some(reconstruct(&nodes, cur, start));
        }
        expanded += 1;
        if expanded >= max_nodes {
            break;
        }
        // leaving a cell near where this bot died costs extra: the search goes round it when it can
        let g = g + world.danger_cost(cur.0, cur.2);

        let (x, y, z) = cur;
        // (not up on a tunnel's roof; from there it may go down)
        if world.roof.is_some()
            && cur != start
            && world.off_tunnel(x, y, z)
            && !world.off_tunnel(start.0, start.1, start.2)
        {
            continue;
        }
        let cur_h = heuristic(x, y, z);
        // (half a way that leaves the tunnel ends on the hill over the target: the bot was called back and went again,
        // for ten minutes)
        let leaves =
            world.roof.is_some() && !world.by_tunnel(x, z) && world.by_tunnel(start.0, start.2);
        if world.is_water(x, y + 1, z) {
            if !leaves && cur_h < best_wet_h {
                best_wet_h = cur_h;
                best_wet = cur;
            }
        } else if !leaves && cur != start && cur_h < best_partial_h {
            best_partial_h = cur_h;
            best_partial = cur;
        }

        // Swimming with the feet over the surface: there is nothing to jump from, and a bank one block over that is
        // out of reach (terrain_nav bobbed below one until the time ran out).
        let afloat =
            !world.is_water(x, y, z) && world.is_water(x, y - 1, z) && !world.is_solid(x, y - 1, z);

        // Cardinal steps: same Y, step up +1, drop -1..-3 (or deeper into water)
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let nx = x + dx;
            let nz = z + dz;
            // swimming is about half walking speed (0.11 vs 0.21 blocks a tick): a water step costs twice a dry
            // one, not more, or a long search spends its whole budget on land before it tries a river
            // Under water it costs much more: the bot swims up for air whenever its head is under, and never got to
            // waypoints on a lake's floor (terrain_nav: it bobbed over them until the time ran out).
            let step_water_cost = if world.is_water(nx, y + 1, nz) {
                SUBMERGED_COST
            } else if world.is_water(nx, y, nz) || world.is_water(nx, y - 1, nz) {
                10
            } else {
                0
            };
            // Same Y
            if is_standable(world, nx, y, nz) {
                push_neighbor(
                    cur,
                    (nx, y, nz),
                    g + 10 + step_water_cost,
                    &heuristic,
                    &mut nodes,
                    &mut open,
                );
            }
            // Step up +1
            if !afloat && is_open_for_body(world, x, y + 2, z) && is_standable(world, nx, y + 1, nz)
            {
                let up_water = if world.is_water(nx, y + 1, nz) { 10 } else { 0 };
                push_neighbor(
                    cur,
                    (nx, y + 1, nz),
                    g + 18 + up_water,
                    &heuristic,
                    &mut nodes,
                    &mut open,
                );
            }
            // Drop down 1..=3 onto solid ground, or up to 35 into water!
            // (into a tunnel dug down at its mouth also 4 or 5: a heart at most, and rock beside it may not be cut to a
            // step. A bot stood on the ledge over its section for 165 s)
            let deepest = if world.dig_only.is_some() { 5 } else { 3 };
            if is_open_for_body(world, nx, y, nz) && is_open_for_body(world, nx, y + 1, nz) {
                for drop in 1..=35 {
                    let ny = y - drop;
                    let Some(info) = world.info(nx, ny, nz) else {
                        break;
                    };
                    if info.is_lava() || world.is_lava(nx, ny - 1, nz) {
                        break;
                    }
                    if info.is_wet() {
                        // a drop of 3 or more into water is a way into a pond whose walls are as high: nothing
                        // in the path climbs back out, and where the Engine may not place or break blocks
                        // (outside the job's boxes) the bots stay there. Go round.
                        // (under water it costs what every step there does. Without that a dive went from side to side, a
                        // block down for each one sideways, at half the speed of a straight one)
                        let under = if world.is_water(nx, ny + 1, nz) {
                            SUBMERGED_COST
                        } else {
                            0
                        };
                        if drop <= 2 && is_standable(world, nx, ny, nz) {
                            push_neighbor(
                                cur,
                                (nx, ny, nz),
                                g + 25 + drop * 2 + under,
                                &heuristic,
                                &mut nodes,
                                &mut open,
                            );
                        }
                        break;
                    }
                    if drop <= deepest && is_standable(world, nx, ny, nz) {
                        push_neighbor(
                            cur,
                            (nx, ny, nz),
                            g + 12 + drop * 2 + if drop > 3 { 200 } else { 0 },
                            &heuristic,
                            &mut nodes,
                            &mut open,
                        );
                        break;
                    }
                    // (air is no "passable" block: with that alone no drop of 2 or 3 was ever found)
                    if !info.is_air() && !info.is_passable() {
                        break;
                    }
                }
            }
        }

        // Swim straight up or down inside water columns
        if world.is_water(x, y, z) {
            if is_standable(world, x, y + 1, z) {
                push_neighbor(
                    cur,
                    (x, y + 1, z),
                    g + 20,
                    &heuristic,
                    &mut nodes,
                    &mut open,
                );
            }
            if world.is_water(x, y - 1, z) && is_standable(world, x, y - 1, z) {
                push_neighbor(
                    cur,
                    (x, y - 1, z),
                    g + 22 + SUBMERGED_COST,
                    &heuristic,
                    &mut nodes,
                    &mut open,
                );
            }
        }

        // Diagonal steps on same Y (both adjacent cardinal columns clear and dry)
        for (dx, dz) in [(1, 1), (1, -1), (-1, 1), (-1, -1)] {
            let nx = x + dx;
            let nz = z + dz;
            if is_standable(world, nx, y, nz)
                && is_open_for_body(world, x + dx, y, z)
                && is_open_for_body(world, x + dx, y + 1, z)
                && is_open_for_body(world, x, y, z + dz)
                && is_open_for_body(world, x, y + 1, z + dz)
                && !over_tall(world, x + dx, y, z)
                && !over_tall(world, x, y, z + dz)
            {
                let d_water = if world.is_water(nx, y + 1, nz) {
                    SUBMERGED_COST
                } else if world.is_water(nx, y, nz) || world.is_water(nx, y - 1, nz) {
                    14
                } else {
                    0
                };
                push_neighbor(
                    cur,
                    (nx, y, nz),
                    g + 14 + d_water,
                    &heuristic,
                    &mut nodes,
                    &mut open,
                );
            }
        }
    }

    if best_partial == start {
        best_partial = best_wet;
    }
    if best_partial != start {
        Some(reconstruct(&nodes, best_partial, start))
    } else {
        None
    }
}

/// The way from a cell under water to the nearest one where the head is out of it.
pub fn path_to_air(world: &World, from: (i32, i32, i32)) -> Option<Vec<(i32, i32, i32)>> {
    let airy = |x: i32, y: i32, z: i32| !world.is_water(x, y + 1, z);
    // straight up where that is open: in a wide sea the search all round ran out of nodes 20 deep, found no way, and the
    // bot stayed down there until it drowned
    let (x, y, z) = from;
    let mut up = Vec::new();
    for h in y..y + 384 {
        if !is_open_for_body(world, x, h, z) || !is_open_for_body(world, x, h + 1, z) {
            break;
        }
        if h > y {
            up.push((x, h, z));
        }
        if airy(x, h, z) {
            return Some(up);
        }
    }
    let path = find_path(world, from, airy, |_, _, _| 0, 6000)?;
    path.last()
        .is_none_or(|&(x, y, z)| airy(x, y, z))
        .then_some(path)
}

fn push_neighbor<H: Fn(i32, i32, i32) -> i32>(
    cur: (i32, i32, i32),
    next: (i32, i32, i32),
    cand_g: i32,
    heuristic: &H,
    nodes: &mut FxHashMap<(i32, i32, i32), (i32, (i32, i32, i32))>,
    open: &mut BinaryHeap<Node>,
) {
    let slot = nodes.entry(next).or_insert((i32::MAX, cur));
    if cand_g < slot.0 {
        *slot = (cand_g, cur);
        let f = cand_g + heuristic(next.0, next.1, next.2);
        open.push(Node {
            f,
            g: cand_g,
            pos: next,
        });
    }
}

fn reconstruct(
    nodes: &FxHashMap<(i32, i32, i32), (i32, (i32, i32, i32))>,
    mut cur: (i32, i32, i32),
    start: (i32, i32, i32),
) -> Vec<(i32, i32, i32)> {
    let mut path = Vec::new();
    while cur != start {
        path.push(cur);
        match nodes.get(&cur).map(|n| n.1) {
            Some(prev) => cur = prev,
            None => break,
        }
    }
    path.reverse();
    path
}

#[derive(Default, Debug)]
pub struct Stepper {
    pub waypoints: VecDeque<(i32, i32, i32)>,
    pub vy: f64,
    pub on_ground: bool,
    pub in_water: bool,
    pub swim_up: bool,
    pub stuck_ticks: u32,
    /// The waypoint reached last: the cell the player stands in while it heads for the next one.
    pub last_wp: Option<(i32, i32, i32)>,
    /// Ticks spent on the current waypoint.
    pub wp_ticks: u32,
    /// Sprinting (the worker told the server so): walks at SPRINT_SPEED.
    pub sprint: bool,
    /// How far one tick may take the player along its path (0: walks like the normal client). See `stride`.
    pub stride: f64,
    /// Ticks to walk normally after the server set the player back.
    pub careful: u32,
    /// Why the last stride was none (for the log).
    pub short: Option<([f64; 3], &'static str)>,
}

/// Whether the server lets the player's box through a move it is sent in one packet: its Entity.move collides the
/// whole way up or down first, then along the longer horizontal axis, then the other.
fn move_is_clear(world: &World, from: [f64; 3], to: [f64; 3]) -> bool {
    let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
    let order = if d[0].abs() >= d[2].abs() {
        [1, 0, 2]
    } else {
        [1, 2, 0]
    };
    let mut at = from;
    for axis in order {
        // boxes at most a block apart along the way, and the one at its end
        let n = (d[axis].abs() / 0.6).ceil() as i32;
        for i in 1..=n {
            let was = at;
            at[axis] = if i == n {
                to[axis]
            } else {
                from[axis] + d[axis] * f64::from(i) / f64::from(n)
            };
            if !aabb_clear(world, at[0], at[1], at[2]) || axis != 1 && fence_stops(world, was, at) {
                return false;
            }
        }
    }
    true
}

impl Stepper {
    pub fn reset(&mut self) {
        self.waypoints.clear();
        self.vy = 0.0;
        self.on_ground = true;
        self.in_water = false;
        self.swim_up = false;
        self.stuck_ticks = 0;
    }

    /// Put somewhere by the server: whether it floats or stands there. (With 'on dry ground' after every reset a dig
    /// under water was planned for 9 ticks where the server wanted 225, and a bot under a lid drowned.)
    pub fn sense(&mut self, at: [f64; 3], world: &World) {
        let (x, y, z) = (
            at[0].floor() as i32,
            at[1].floor() as i32,
            at[2].floor() as i32,
        );
        if world.get_block(x, y - 1, z).is_none() {
            return;
        }
        self.in_water =
            world.is_water(x, y, z) || world.is_water(x, (at[1] + 0.4).floor() as i32, z);
        self.on_ground = has_floor_support(world, at[0], at[1], at[2])
            && (at[1] - at[1].floor()).abs() < 0.08
            || on_fence(world, at);
    }

    pub fn clear_path(&mut self) {
        self.waypoints.clear();
        self.stuck_ticks = 0;
        self.wp_ticks = 0;
    }

    pub fn set_path(&mut self, path: Vec<(i32, i32, i32)>) {
        self.waypoints = path.into_iter().collect();
        self.stuck_ticks = 0;
        self.wp_ticks = 0;
        self.last_wp = None;
    }

    pub fn has_path(&self) -> bool {
        !self.waypoints.is_empty()
    }

    pub fn trigger_jump(&mut self) {
        if self.on_ground {
            self.vy = JUMP_VY;
            self.on_ground = false;
        }
    }

    /// One straight move to the farthest path cell within `stride`, or part of the way to the next one. The server
    /// takes a move of up to 10 blocks a packet if nothing is in its way; steps up need no jump, a drop goes over
    /// the edge first and straight down in the tick after. False when only normal walking helps.
    fn stride(&mut self, pose: &mut Pose, world: &World) -> bool {
        let from = pose.xyz;
        self.short = None;
        let feet = from[1].floor();
        let mut to = None;
        for (i, &(wx, wy, wz)) in self.waypoints.iter().enumerate() {
            let c = [f64::from(wx) + 0.5, f64::from(wy), f64::from(wz) + 0.5];
            // (steps up and drops come on top: the path drops 3 at most)
            let len = ((c[0] - from[0]).powi(2) + (c[2] - from[2]).powi(2)).sqrt();
            if len > self.stride
                || (c[1] - from[1]).abs() > 4.0
                || !(world.is_solid(wx, wy - 1, wz) || world.is_water(wx, wy, wz))
                || (c[1] < from[1] && (c[0] != from[0] || c[2] != from[2]))
                || !move_is_clear(world, from, c)
            {
                break;
            }
            to = Some((c, i + 1));
        }
        let (to, reached) = match (to, self.waypoints.front()) {
            (Some(t), _) => t,
            (None, Some(&(wx, wy, wz))) => {
                let (dx, dz) = (f64::from(wx) + 0.5 - from[0], f64::from(wz) + 0.5 - from[2]);
                let len = (dx * dx + dz * dz).sqrt();
                // up: only from within a stride of it. Down: over the edge at this height first
                if f64::from(wy) > feet || len < 1e-6 {
                    self.short = Some((from, "up or down"));
                    return false;
                }
                let part = (self.stride / len).min(1.0);
                let c = [from[0] + dx * part, from[1], from[2] + dz * part];
                if !move_is_clear(world, from, c) {
                    self.short = Some((c, "blocked"));
                    return false;
                }
                (c, 0)
            }
            (None, None) => return false,
        };
        if to[0] != from[0] || to[2] != from[2] {
            pose.angles[0] = look_at(from[0], from[1], from[2], to[0], from[1], to[2]).0;
        }
        pose.xyz = to;
        for _ in 0..reached {
            self.last_wp = self.waypoints.pop_front();
        }
        self.vy = 0.0;
        self.stuck_ticks = 0;
        self.wp_ticks = if reached > 0 { 0 } else { self.wp_ticks + 1 };
        if self.wp_ticks >= 100 {
            self.clear_path();
        }
        self.on_ground = has_floor_support(world, to[0], to[1], to[2]);
        true
    }

    /// Steps physics & movement by one 50 ms tick. Returns `(on_ground, horizontal_collision)`.
    pub fn tick(&mut self, pose: &mut Pose, world: &World) -> (bool, bool) {
        let bx = pose.xyz[0].floor() as i32;
        let by = pose.xyz[1].floor() as i32;
        let bz = pose.xyz[2].floor() as i32;

        // Do not simulate falling if the column below is not loaded yet.
        if world.get_block(bx, by - 1, bz).is_none() {
            self.vy = 0.0;
            self.on_ground = true;
            self.in_water = false;
            return (true, false);
        }

        self.in_water = world.is_water(bx, by, bz)
            || world.is_water(bx, (pose.xyz[1] + 0.4).floor() as i32, bz);

        // Check ground support under the player's horizontal AABB footprint.
        let grounded_now =
            self.vy <= 0.0 && has_floor_support(world, pose.xyz[0], pose.xyz[1], pose.xyz[2]);
        if grounded_now {
            let floor_y = pose.xyz[1].floor();
            if (pose.xyz[1] - floor_y).abs() < 0.08 && !on_fence(world, pose.xyz) {
                pose.xyz[1] = floor_y;
                self.vy = 0.0;
                self.on_ground = true;
            }
        } else {
            self.on_ground = self.vy <= 0.0 && on_fence(world, pose.xyz);
        }

        // The world changed under the plan: another bot dug the block the next step up stands on (this one jumped in
        // place under it for 5 s, at every section border), or something fills its cell. Plan again.
        if self.on_ground || self.in_water {
            if let Some(&(wx, wy, wz)) = self.waypoints.front() {
                let nothing_there = wy > pose.xyz[1].floor() as i32
                    && !world.is_solid(wx, wy - 1, wz)
                    && !world.is_water(wx, wy, wz)
                    && !world.is_water(wx, wy - 1, wz);
                // (its own cell, full of lava: to the middle of it, for the jump out)
                let own_lava = (wx, wy, wz) == (bx, by, bz) && world.is_lava(wx, wy, wz);
                if nothing_there || !own_lava && !is_open_for_body(world, wx, wy, wz) {
                    self.clear_path();
                }
            }
        }

        if self.careful > 0 {
            self.careful -= 1;
        } else if self.stride > 0.0
            // (in water too: at swimming speed a bot ran short of air halfway down its own 30 high waterfall and
            // turned back up, over and over)
            && (self.in_water || self.vy == 0.0)
            && !self.waypoints.is_empty()
            && !in_lava(world, pose.xyz[0], pose.xyz[1], pose.xyz[2])
            && self.stride(pose, world)
        {
            return (self.on_ground, false);
        }

        // Lava is a wall to keep out of, but no wall to a bot it has already run onto: with every move 'blocked'
        // the bot stood in it until it died (clear_seal).
        let burning = in_lava(world, pose.xyz[0], pose.xyz[1], pose.xyz[2]);
        // Nor is a block that came where the box already was (gravel that landed, a dig the server took back): the
        // client and the server let a player out of it. With every move 'blocked' a bot stood 5 minutes in a trench.
        let at = pose.xyz;
        let mut inside: Vec<(i32, i32, i32)> = Vec::new();
        if !burning && !aabb_clear(world, at[0], at[1], at[2]) {
            let cells = std::cell::RefCell::new(&mut inside);
            aabb_any(at[0], at[1], at[2], |bx, by, bz| {
                if !is_open_for_body(world, bx, by, bz) {
                    cells.borrow_mut().push((bx, by, bz));
                }
                false
            });
        }
        // out of it, not further in
        let off = |x: f64, z: f64, b: &(i32, i32, i32)| {
            (x - f64::from(b.0) - 0.5)
                .abs()
                .max((z - f64::from(b.2) - 0.5).abs())
        };
        // (nor up into one its head only touches: 0.00001 inside the lid over it, a bot swam on up into that, was put back
        // by the server every tick, and drowned)
        let touches =
            |b: &(i32, i32, i32)| (0.0..0.01).contains(&(at[1] + PLAYER_H - f64::from(b.1)));
        let clear = |x: f64, y: f64, z: f64| {
            if burning {
                !aabb_any(x, y, z, |bx, by, bz| world.is_solid(bx, by, bz))
            } else {
                !aabb_any(x, y, z, |bx, by, bz| {
                    !is_open_for_body(world, bx, by, bz)
                        && !inside.iter().any(|b| {
                            *b == (bx, by, bz)
                                && off(x, z, b) >= off(at[0], at[2], b) - 1e-9
                                && !(y > at[1] && touches(b))
                        })
                })
            }
        };

        let mut h_coll = false;
        let prev_xz = (pose.xyz[0], pose.xyz[2]);

        // Falling past it: a way planned in mid-air led back up, and the bot steered for it, off the block 11 or 15 below that
        // it had stepped down to. (Two bots fell 25 and 26 that way, and died.)
        let past = |wy: i32| {
            !self.on_ground && !self.in_water && self.vy < 0.0 && f64::from(wy) > pose.xyz[1] + 1.5
        };
        if let Some(&(wx, wy, wz)) = self.waypoints.front().filter(|w| !past(w.1)) {
            let mut tx = f64::from(wx) + 0.5;
            let mut tz = f64::from(wz) + 0.5;
            let need_jump = wy > pose.xyz[1].floor() as i32;
            // Before a step up, stand in the middle of the cell the path left from: off-centre, the jump's
            // box clips a block over the neighbouring column and the player bounces in place.
            let mut centering = false;
            if need_jump && self.on_ground && !self.in_water {
                if let Some((lx, ly, lz)) = self.last_wp {
                    let (cx, cz) = (f64::from(lx) + 0.5, f64::from(lz) + 0.5);
                    if ly == pose.xyz[1].floor() as i32
                        && ((cx - pose.xyz[0]).powi(2) + (cz - pose.xyz[2]).powi(2)).sqrt() > 0.2
                    {
                        tx = cx;
                        tz = cz;
                        centering = true;
                    }
                }
            }
            let dx = tx - pose.xyz[0];
            let dz = tz - pose.xyz[2];
            let dist = (dx * dx + dz * dz).sqrt();
            let (yaw, _) = look_at(pose.xyz[0], pose.xyz[1], pose.xyz[2], tx, pose.xyz[1], tz);
            pose.angles[0] = yaw;

            if need_jump && !centering && self.on_ground && dist <= 1.25 {
                self.vy = JUMP_VY;
                self.on_ground = false;
            }

            if dist > 1e-4 {
                let speed = if self.in_water {
                    WATER_SPEED
                } else if self.sprint {
                    SPRINT_SPEED
                } else {
                    WALK_SPEED
                };
                let step = dist.min(speed);
                let nx = pose.xyz[0] + dx / dist * step;
                let nz = pose.xyz[2] + dz / dist * step;
                // one axis at a time, the longer first, as the server collides the move it is sent: checking
                // only the end box let a diagonal step pass a block corner the server's first axis hits, and
                // the server answered every tick with 'moved wrongly' (seen sprinting along a pit wall)
                let y = pose.xyz[1];
                let x_first = (nx - pose.xyz[0]).abs() >= (nz - pose.xyz[2]).abs();
                let (mut cx, mut cz) = (pose.xyz[0], pose.xyz[2]);
                for axis_x in if x_first {
                    [true, false]
                } else {
                    [false, true]
                } {
                    if axis_x {
                        if clear(nx, y, cz) && !fence_stops(world, [cx, y, cz], [nx, y, cz]) {
                            cx = nx;
                        } else {
                            h_coll = true;
                        }
                    } else if clear(cx, y, nz) && !fence_stops(world, [cx, y, cz], [cx, y, nz]) {
                        cz = nz;
                    } else {
                        h_coll = true;
                    }
                }
                pose.xyz[0] = cx;
                pose.xyz[2] = cz;
            }
        }

        if self.in_water {
            let has_waypoint = !self.waypoints.is_empty();
            let target_y = self
                .waypoints
                .front()
                .map(|w| f64::from(w.1))
                .unwrap_or_else(|| f64::from(by));
            let want_up = self.swim_up
                || if has_waypoint {
                    target_y >= pose.xyz[1] - 0.15
                } else {
                    world.is_water(bx, (pose.xyz[1] + 1.62).floor() as i32, bz)
                        || !world.is_solid(bx, by - 1, bz)
                };
            if want_up {
                self.on_ground = false;
                self.vy = if h_coll || target_y > pose.xyz[1] + 0.3 {
                    0.22
                } else if self.swim_up {
                    0.16
                } else {
                    0.06
                };
            } else if has_waypoint && target_y < pose.xyz[1] - 0.5 {
                // (as a player who sneaks in water sinks: 0.8 of it stays, 0.04 for the key and 0.005 of its weight come on
                // top, 0.225 a tick in the end)
                self.vy = (self.vy.min(0.0) * 0.8 - 0.045).max(-0.225);
            } else {
                self.vy = (self.vy - 0.02).max(-0.12);
            }
            let next_y = pose.xyz[1] + self.vy;
            if clear(pose.xyz[0], next_y, pose.xyz[2]) {
                pose.xyz[1] = next_y;
            } else if let Some(y) =
                under_ceiling(pose.xyz[1], self.vy).filter(|&y| clear(pose.xyz[0], y, pose.xyz[2]))
            {
                pose.xyz[1] = y;
                self.vy = 0.0;
            } else if self.vy < 0.0
                // land on the top of the block the box would enter: next_y.ceil(). floor() put a bot sinking
                // from -60.0 to -60.02 at -61, inside the block, and the server set it back every tick (a
                // dig there restarted each time: clear_wet timed out)
                && pose.xyz[1] >= next_y.ceil() - 0.01
                && has_floor_support(world, pose.xyz[0], next_y.ceil(), pose.xyz[2])
            {
                pose.xyz[1] = next_y.ceil();
                self.vy = 0.0;
                self.on_ground = true;
            } else {
                self.vy = 0.0;
            }
        } else if !self.on_ground {
            let next_y = pose.xyz[1] + self.vy;
            // a fence or wall is half a block higher than its cell: fallen onto its cell's top, the server set the bot back
            // up every tick, for good
            let (cx, cz) = (pose.xyz[0].floor() as i32, pose.xyz[2].floor() as i32);
            let fence = [next_y.floor() as i32, next_y.floor() as i32 - 1]
                .into_iter()
                .filter(|y| {
                    world
                        .info(cx, *y, cz)
                        .is_some_and(|b| b.tall && b.is_solid())
                })
                .map(|y| f64::from(y) + 1.5)
                .find(|top| next_y <= *top && pose.xyz[1] >= *top - 0.01);
            if let Some(top) = fence.filter(|_| self.vy <= 0.0) {
                pose.xyz[1] = top;
                self.vy = 0.0;
                self.on_ground = true;
            } else if self.vy <= 0.0 {
                // the top of the block the feet would enter (floor() was one block too low)
                let test_floor = next_y.ceil();
                if has_floor_support(world, pose.xyz[0], test_floor, pose.xyz[2])
                    && pose.xyz[1] >= test_floor - 0.01
                {
                    pose.xyz[1] = test_floor;
                    self.vy = 0.0;
                    self.on_ground = true;
                } else {
                    pose.xyz[1] = next_y;
                    self.vy = (self.vy - 0.08) * 0.98;
                }
            } else if clear(pose.xyz[0], next_y, pose.xyz[2]) {
                pose.xyz[1] = next_y;
                self.vy = (self.vy - 0.08) * 0.98;
            } else {
                if let Some(y) = under_ceiling(pose.xyz[1], self.vy)
                    .filter(|&y| clear(pose.xyz[0], y, pose.xyz[2]))
                {
                    pose.xyz[1] = y;
                }
                self.vy = 0.0;
            }
        }

        if let Some(&(wx, wy, wz)) = self.waypoints.front() {
            let tx = f64::from(wx) + 0.5;
            let tz = f64::from(wz) + 0.5;
            let dist = ((tx - pose.xyz[0]).powi(2) + (tz - pose.xyz[2]).powi(2)).sqrt();
            let y_ok =
                (pose.xyz[1] - f64::from(wy)).abs() <= if self.in_water { 0.45 } else { 0.15 };
            if dist <= 0.22 && y_ok && (self.on_ground || self.in_water) {
                if self.on_ground {
                    pose.xyz[1] = f64::from(wy);
                }
                self.last_wp = self.waypoints.pop_front();
                self.stuck_ticks = 0;
                self.wp_ticks = 0;
            } else {
                // moving but never arriving (bouncing, sliding along a wall): drop the path, the caller plans again
                self.wp_ticks += 1;
                if self.wp_ticks >= 100 {
                    self.clear_path();
                    return (self.on_ground, h_coll);
                }
                let moved =
                    ((pose.xyz[0] - prev_xz.0).powi(2) + (pose.xyz[2] - prev_xz.1).powi(2)).sqrt();
                if moved < 0.01 && (self.on_ground || self.in_water) {
                    self.stuck_ticks += 1;
                    if self.stuck_ticks >= 20 {
                        self.clear_path();
                    }
                } else {
                    self.stuck_ticks = 0;
                }
            }
        }

        (self.on_ground, h_coll)
    }
}

/// Where a rise that would end in a block stops: with the head at that block's underside, like the client. Giving
/// the whole step up left a bot in a 1 deep pool 0.014 below the bank for good (terrain_nav, a ceiling 2.2 over it).
fn under_ceiling(y: f64, vy: f64) -> Option<f64> {
    let top = (y + vy + PLAYER_H).floor() - PLAYER_H - 1e-9;
    (vy > 0.0 && top > y).then_some(top)
}

/// On top of a fence or wall, half a block over its cell.
fn on_fence(world: &World, at: [f64; 3]) -> bool {
    let y = (at[1] - 1.5).round();
    (at[1] - 1.5 - y).abs() < 0.02
        && world
            .info(at[0].floor() as i32, y as i32, at[2].floor() as i32)
            .is_some_and(|b| b.tall && b.is_solid())
}

pub fn has_floor_support(world: &World, x: f64, feet_y: f64, z: f64) -> bool {
    let min_x = (x - PLAYER_HALF_W).floor() as i32;
    let max_x = (x + PLAYER_HALF_W).floor() as i32;
    let min_z = (z - PLAYER_HALF_W).floor() as i32;
    let max_z = (z + PLAYER_HALF_W).floor() as i32;
    let support_y = (feet_y - 0.05).floor() as i32;
    for bz in min_z..=max_z {
        for bx in min_x..=max_x {
            if world.is_solid(bx, support_y, bz) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::{ChunkColumn, SectionStorage};

    fn flat_test_world() -> World {
        let mut world = World::default();
        for cx in -1..=1 {
            for cz in -1..=1 {
                let mut sections = vec![SectionStorage::Uniform(0); 24];
                // section 0 covers y = -64..-49; set y=-61 (ly=3) solid
                let mut arr = Box::new([0u32; 4096]);
                for lz in 0..16 {
                    for lx in 0..16 {
                        arr[(3 << 8) | (lz << 4) | lx] = 9;
                    }
                }
                sections[0] = SectionStorage::Blocks(arr);
                world.chunks.insert(
                    (cx, cz),
                    ChunkColumn {
                        min_y: -64,
                        sections,
                    },
                );
            }
        }
        world
    }

    /// cargo test --release bench_find_path -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_find_path() {
        let mut world = World::default();
        for cx in -2..=10 {
            for cz in -4..=4 {
                let mut sections = vec![SectionStorage::Uniform(0); 24];
                let mut arr = Box::new([0u32; 4096]);
                for lz in 0..16 {
                    for lx in 0..16 {
                        arr[(3 << 8) | (lz << 4) | lx] = 9;
                    }
                }
                sections[0] = SectionStorage::Blocks(arr);
                world.chunks.insert(
                    (cx, cz),
                    ChunkColumn {
                        min_y: -64,
                        sections,
                    },
                );
            }
        }
        // a wall across the way with a gap at the far end
        for z in -60..=50 {
            for y in -60..=-57 {
                world.set_block(60, y, z, 9);
            }
        }
        let t = std::time::Instant::now();
        let mut len = 0;
        for _ in 0..50 {
            let p = find_path(
                &world,
                (0, -60, 0),
                |x, y, z| (x, y, z) == (120, -60, 0),
                |x, y, z| ((120 - x).abs() + (-60 - y).abs() + z.abs()) * 10,
                20_000,
            );
            len = p.map_or(0, |p| p.len());
        }
        println!(
            "find_path: {:.2} ms per search, path {len}",
            t.elapsed().as_secs_f64() * 1000.0 / 50.0
        );
    }

    #[test]
    fn path_around_wall_and_step_up() {
        let mut world = flat_test_world();
        // Wall at x=3, z=-2..=2, y=-60..-59
        for z in -2..=2 {
            world.set_block(3, -60, z, 9);
            world.set_block(3, -59, z, 9);
        }
        // 1-high step at (5, -60, 0)
        world.set_block(5, -60, 0, 9);

        let path = find_path(
            &world,
            (0, -60, 0),
            |x, y, z| (x, y, z) == (5, -59, 0),
            |x, y, z| ((5 - x).abs() + (-59 - y).abs() + z.abs()) * 10,
            2000,
        )
        .unwrap();
        assert_eq!(path.last().copied(), Some((5, -59, 0)));
        assert!(
            !path
                .iter()
                .any(|&(x, _, z)| x == 3 && (-2..=2).contains(&z))
        );

        let mut pose = Pose {
            xyz: [0.5, -60.0, 0.5],
            angles: [0.0, 0.0],
        };
        let mut stepper = Stepper::default();
        stepper.set_path(path);
        for _ in 0..200 {
            stepper.tick(&mut pose, &world);
            if !stepper.has_path() {
                break;
            }
        }
        assert!(!stepper.has_path(), "pose stuck at {:?}", pose.xyz);
        assert!((pose.xyz[0] - 5.5).abs() < 0.25);
        assert!((pose.xyz[1] - -59.0).abs() < 0.05);
        assert!((pose.xyz[2] - 0.5).abs() < 0.25);
    }

    #[test]
    fn collision_blocks_stepping_into_wall() {
        let mut world = flat_test_world();
        world.set_block(1, -60, 0, 9);
        assert!(!aabb_clear(&world, 0.85, -60.0, 0.5));
        assert!(aabb_clear(&world, 0.5, -60.0, 0.5));
    }

    #[test]
    fn keeps_off_the_top_of_a_fence_one_block_down() {
        for stride in [0.0, 4.0] {
            let mut world = flat_test_world();
            // (the way of water check things-12: from the fill beside the fence to the other side of it)
            world.set_block(
                0,
                -61,
                0,
                crate::registry::find_block_by_name("oak_fence")
                    .unwrap()
                    .start_id,
            );
            let mut pose = Pose {
                xyz: [1.1, -60.0, 1.0],
                angles: [0.0, 0.0],
            };
            let goal = (-2, -60, -1);
            let h = |x: i32, _: i32, z: i32| ((x - goal.0).abs() + (z - goal.2).abs()) * 10;
            let path = find_path(
                &world,
                pose.block_pos(),
                |x, y, z| (x, y, z) == goal,
                h,
                4000,
            )
            .unwrap();
            assert!(!path.contains(&(0, -60, 0)), "{path:?}");
            let mut s = Stepper {
                on_ground: true,
                stride,
                ..Stepper::default()
            };
            s.set_path(path);
            for _ in 0..100 {
                let was = pose.xyz;
                s.tick(&mut pose, &world);
                assert!(
                    !fence_stops(&world, was, pose.xyz),
                    "stride {stride}: {was:?} -> {:?}",
                    pose.xyz
                );
            }
            assert_eq!(pose.block_pos(), goal, "stride {stride}");
        }
    }

    #[test]
    fn walks_out_of_a_block_that_landed_on_it() {
        // gravel came down in the column its box reached into, while it stood in the next one
        for stride in [0.0, 4.0] {
            let mut world = flat_test_world();
            let mut pose = Pose {
                xyz: [1.99, -60.0, 0.75],
                angles: [0.0, 0.0],
            };
            world.set_block(2, -60, 0, 9);
            world.set_block(1, -60, 1, 9);
            let mut s = Stepper {
                on_ground: true,
                stride,
                ..Stepper::default()
            };
            s.set_path(vec![(0, -60, 0), (-1, -60, 0)]);
            for _ in 0..60 {
                s.tick(&mut pose, &world);
            }
            assert!(
                pose.xyz[0] < 0.0,
                "stride {stride}: still at {:?}",
                pose.xyz
            );
            // but not on into the block
            let mut pose = Pose {
                xyz: [1.8, -60.0, 0.5],
                angles: [0.0, 0.0],
            };
            let mut s = Stepper {
                on_ground: true,
                stride,
                ..Stepper::default()
            };
            s.waypoints.push_back((2, -60, 0));
            for _ in 0..10 {
                s.tick(&mut pose, &world);
                s.waypoints = [(3, -60, 0)].into();
            }
            assert!(
                pose.xyz[0] < 1.9,
                "stride {stride}: walked into the block, {:?}",
                pose.xyz
            );
        }
    }

    #[test]
    fn leaves_a_gap_between_two_beds() {
        // the base: two 2-wide beds either side of a 2-wide gap, the target far to the south-west
        let mut world = flat_test_world();
        let bed = crate::registry::find_block_by_name("white_bed")
            .unwrap()
            .start_id;
        for x in [-2, -1, 2, 3] {
            world.set_block(x, -60, 0, bed);
        }
        let path = find_path(
            &world,
            (0, -60, 0),
            |x, y, z| {
                (x - -300).abs() + z.abs().max(0) <= 0 && y == -60 || (x, y, z) == (-14, -60, 14)
            },
            |x, y, z| ((-14 - x).abs() + (-60 - y).abs() + (14 - z).abs()) * 10,
            20000,
        );
        let p = path.expect("a path");
        assert!(!p.is_empty(), "no step out of the gap between the beds");
    }

    #[test]
    fn centres_in_a_cell_full_of_lava() {
        let mut world = flat_test_world();
        let lava = crate::registry::find_block_by_name("lava")
            .unwrap()
            .start_id;
        world.set_block(0, -60, 0, lava);
        let mut pose = Pose {
            xyz: [0.55, -60.0, 0.76],
            angles: [0.0, 0.0],
        };
        let mut stepper = Stepper::default();
        for _ in 0..20 {
            if !stepper.has_path() {
                stepper.set_path(vec![(0, -60, 0)]);
            }
            stepper.tick(&mut pose, &world);
        }
        assert!((pose.xyz[2] - 0.5).abs() < 0.23, "{:?}", pose.xyz);
    }

    #[test]
    fn walks_out_of_lava_that_ran_onto_it() {
        let mut world = flat_test_world();
        let lava = crate::registry::find_block_by_name("lava")
            .unwrap()
            .start_id;
        world.set_block(1, -60, 0, lava);
        let mut pose = Pose {
            xyz: [0.9, -60.0, 0.5],
            angles: [0.0, 0.0],
        };
        assert!(in_lava(&world, 0.9, -60.0, 0.5));
        let mut st = Stepper::default();
        st.on_ground = true;
        st.set_path(vec![(-1, -60, 0)]);
        for _ in 0..20 {
            st.tick(&mut pose, &world);
        }
        assert!(pose.xyz[0] < 0.0, "still at {:?}", pose.xyz);
    }

    #[test]
    fn dives_straight_down_at_a_sneaking_players_speed() {
        let mut w = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for x in 2..14 {
            for z in 2..14 {
                for y in 1..=30 {
                    w.set_block(x, y, z, water);
                }
            }
        }
        let path = find_path(
            &w,
            (8, 30, 8),
            |x, y, z| (x, y, z) == (8, 5, 8),
            |_, y, _| (y - 5).abs() * 10,
            20_000,
        )
        .unwrap();
        assert!(path.iter().all(|c| (c.0, c.2) == (8, 8)), "{path:?}");
        let mut s = Stepper::default();
        let mut pose = Pose {
            xyz: [8.5, 30.0, 8.5],
            angles: [0.0, 0.0],
        };
        s.set_path(path);
        let ticks = (0..400)
            .take_while(|_| {
                let y = pose.xyz[1];
                s.tick(&mut pose, &w);
                assert!(y - pose.xyz[1] <= 0.2251, "faster than a player");
                s.has_path()
            })
            .count();
        assert!((110..=140).contains(&ticks), "{ticks} ticks for 25 blocks");
    }

    #[test]
    fn swims_across_deep_water_at_the_surface() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for x in 2..=12 {
            for z in -6..=6 {
                for y in -64..=-61 {
                    world.set_block(x, y, z, water);
                }
            }
        }
        let p = find_path(
            &world,
            (0, -60, 0),
            |x, y, z| (x, y, z) == (14, -60, 0),
            |x, y, z| ((14 - x).abs() + (-60 - y).abs() + z.abs()) * 10,
            20000,
        )
        .unwrap();
        assert_eq!(p.last(), Some(&(14, -60, 0)));
        assert!(
            p.iter().all(|c| !world.is_water(c.0, c.1 + 1, c.2)),
            "{p:?}"
        );
    }

    #[test]
    fn the_way_to_air_in_a_wide_sea_is_straight_up() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for x in -16..32 {
            for z in -16..32 {
                for y in -60..-20 {
                    world.set_block(x, y, z, water);
                }
            }
        }
        let path = path_to_air(&world, (3, -60, 8)).unwrap();
        assert_eq!(path.last(), Some(&(3, -21, 8)));
    }

    #[test]
    fn finds_the_way_to_air_round_a_ceiling() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for x in -1..=16 {
            for z in -1..=16 {
                let rim = x == -1 || x == 16 || z == -1 || z == 16;
                for y in -60..-54 {
                    world.set_block(x, y, z, if rim { 1 } else { water });
                }
                if x < 9 {
                    world.set_block(x, -57, z, 1);
                }
            }
        }
        let path = path_to_air(&world, (3, -60, 8)).unwrap();
        let end = *path.last().unwrap();
        assert!(end.0 >= 9 && end.1 == -55, "{path:?}");
        for x in 9..16 {
            for z in 0..16 {
                world.set_block(x, -57, z, 1);
            }
        }
        assert_eq!(path_to_air(&world, (3, -60, 8)), None);
    }

    #[test]
    fn leaves_a_shallow_pool_under_a_low_ceiling() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for x in 0..16 {
            for z in 0..16 {
                world.set_block(x, -60, z, if x <= 5 { water } else { 1 });
                world.set_block(x, -57, z, 1);
            }
        }
        for start_y in [-60.0, -59.014] {
            let mut pose = Pose {
                xyz: [5.61, start_y, 5.5],
                angles: [0.0, 0.0],
            };
            let mut stepper = Stepper::default();
            stepper.set_path(vec![(6, -59, 5), (7, -59, 5)]);
            let mut ticks = 0;
            while stepper.has_path() && ticks < 80 {
                stepper.tick(&mut pose, &world);
                ticks += 1;
            }
            assert_eq!(
                pose.block_pos(),
                (7, -59, 5),
                "from {start_y} after {ticks} ticks at {:?}",
                pose.xyz
            );
        }
    }

    #[test]
    fn leaves_the_water_where_the_bank_is_low() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        let stone = crate::registry::find_block_by_name("stone")
            .unwrap()
            .start_id;
        for z in -6..=6 {
            for x in 2..=12 {
                for y in -64..=-61 {
                    world.set_block(x, y, z, water);
                }
            }
            // a bank two over the surface's block, but for one gap
            for x in 13..=15 {
                if z != 5 {
                    world.set_block(x, -60, z, stone);
                }
            }
        }
        let goal = (14, -59, 0);
        let p = find_path(
            &world,
            (6, -60, 0),
            |x, y, z| (x, y, z) == goal,
            |x, y, z| ((14 - x).abs() + (-59 - y).abs() + z.abs()) * 10,
            20000,
        )
        .unwrap();
        assert_eq!(p.last(), Some(&goal));
        let out = p
            .iter()
            .find(|c| c.0 >= 13 || c.2.abs() > 6 || c.0 <= 1)
            .unwrap();
        assert_eq!(out.1, -60, "climbs a bank it cannot: {p:?}");
    }

    #[test]
    fn goes_round_a_death_spot() {
        let mut world = flat_test_world();
        world.note_death(8, 0);
        let path = find_path(
            &world,
            (0, -60, 0),
            |x, y, z| (x, y, z) == (16, -60, 0),
            |x, y, z| ((16 - x).abs() + (-60 - y).abs() + z.abs()) * 10,
            20000,
        )
        .unwrap();
        assert_eq!(path.last().copied(), Some((16, -60, 0)));
        // the straight line passes the death spot; the path keeps some distance from it
        assert!(
            path.iter()
                .all(|&(x, _, z)| (x - 8).abs().max(z.abs()) >= 4),
            "{path:?}"
        );
    }

    #[test]
    fn avoids_lava_and_walks_through_torch() {
        let mut world = flat_test_world();
        let lava = crate::registry::find_block_by_name("lava")
            .unwrap()
            .start_id;
        let torch = crate::registry::find_block_by_name("wall_torch")
            .unwrap()
            .start_id;
        world.set_block(1, -60, 0, lava);
        world.set_block(2, -60, 1, torch);

        let path = find_path(
            &world,
            (0, -60, 0),
            |x, y, z| (x, y, z) == (3, -60, 0),
            |x, y, z| ((3 - x).abs() + (-60 - y).abs() + z.abs()) * 10,
            2000,
        )
        .unwrap();
        assert_eq!(path.last().copied(), Some((3, -60, 0)));
        assert!(!path.contains(&(1, -60, 0)));
    }

    #[test]
    fn strides_reach_the_goal_in_moves_the_server_takes() {
        let mut world = flat_test_world();
        // a wall to go round, a step up and down again on the way
        for z in 2..9 {
            world.set_block(6, -60, z, 1);
            world.set_block(6, -59, z, 1);
        }
        for z in 0..16 {
            world.set_block(9, -60, z, 1);
        }
        let mut pose = Pose {
            xyz: [2.5, -60.0, 5.5],
            angles: [0.0, 0.0],
        };
        let goal = (12, -60, 5);
        let path = find_path(
            &world,
            pose.block_pos(),
            |x, y, z| (x, y, z) == goal,
            |x, _, z| ((x - goal.0).abs() + (z - goal.2).abs()) * 10,
            4000,
        )
        .unwrap();
        let mut stepper = Stepper {
            on_ground: true,
            stride: 1.5,
            ..Default::default()
        };
        stepper.set_path(path);
        let mut ticks = 0;
        while stepper.has_path() && ticks < 60 {
            let before = pose.xyz;
            stepper.tick(&mut pose, &world);
            ticks += 1;
            let d = ((pose.xyz[0] - before[0]).powi(2) + (pose.xyz[2] - before[2]).powi(2)).sqrt();
            assert!(d <= 1.5 + 1e-9, "{before:?} -> {:?}", pose.xyz);
            assert!(
                move_is_clear(&world, before, pose.xyz),
                "{before:?} -> {:?}",
                pose.xyz
            );
        }
        assert_eq!(pose.block_pos(), goal);
        assert!(stepper.on_ground && ticks < 20, "{ticks} ticks");
    }

    #[test]
    fn dives_straight_down_a_shaft() {
        let mut w = flat_test_world();
        let (stone, water) = (
            9,
            crate::registry::find_block_by_name("water")
                .unwrap()
                .start_id,
        );
        for y in -60..=-19 {
            for x in 0..=4 {
                for z in 0..=4 {
                    let inner = (1..=3).contains(&x) && (1..=3).contains(&z);
                    w.set_block(
                        x,
                        y,
                        z,
                        if !inner || y == -60 {
                            stone
                        } else if y <= -20 {
                            water
                        } else {
                            0
                        },
                    );
                }
            }
        }
        let goal = (1, -58, 3);
        let h = |x: i32, y: i32, z: i32| {
            ((x - goal.0).abs() + (y - goal.1).abs() + (z - goal.2).abs()) * 10
        };
        let way = find_path(&w, (2, -21, 2), |x, y, z| (x, y, z) == goal, h, 20_000).unwrap();
        let sideways = std::iter::once((2, -21, 2))
            .chain(way.iter().copied())
            .zip(way.iter())
            .filter(|(a, b)| (a.0, a.2) != (b.0, b.2))
            .count();
        assert!(sideways <= 2, "{sideways} steps to the side: {way:?}");
    }

    #[test]
    fn strides_down_through_water() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for y in -60..-30 {
            world.set_block(5, y, 5, water);
        }
        let mut pose = Pose {
            xyz: [5.5, -30.4, 5.5],
            angles: [0.0, 0.0],
        };
        let mut stepper = Stepper {
            stride: 4.0,
            ..Default::default()
        };
        stepper.set_path((-60..=-31).rev().map(|y| (5, y, 5)).collect());
        for _ in 0..8 {
            stepper.tick(&mut pose, &world);
        }
        assert_eq!(pose.xyz[1], -60.0);
        assert!(!stepper.has_path());
    }

    /// A round tunnel with a ledge two blocks up on either side: from the one, where the bot set a torch, it has
    /// to get near the other.
    #[test]
    fn leaves_the_ledge_of_a_round_tunnel() {
        let mut world = flat_test_world();
        for z in -8..=8 {
            for x in 0..=10 {
                for y in -60..=-52 {
                    let low = if (3..=7).contains(&x) {
                        -60
                    } else if x == 2 || x == 8 {
                        -58
                    } else if x == 1 || x == 9 {
                        -57
                    } else {
                        0
                    };
                    if y < low {
                        world.set_block(x, y, z, 9);
                    }
                }
            }
        }
        let torch = crate::registry::find_block_by_name("torch")
            .unwrap()
            .start_id;
        world.set_block(8, -58, 0, torch);
        let near = |x: i32, y: i32, z: i32| {
            (f64::from(x) - 2.0).powi(2)
                + (f64::from(y) + 1.62 + 57.5).powi(2)
                + f64::from(z).powi(2)
                <= 3.7 * 3.7
        };
        let path = find_path(
            &world,
            (8, -58, 0),
            near,
            |x, y, z| ((x - 2).abs() + (y + 58).abs() + z.abs()) * 10,
            4000,
        )
        .unwrap();
        let mut pose = Pose {
            xyz: [8.5, -58.0, 0.5],
            angles: [0.0, 0.0],
        };
        for stride in [0.0, 1.5] {
            let mut stepper = Stepper {
                on_ground: true,
                stride,
                ..Default::default()
            };
            stepper.set_path(path.clone());
            pose.xyz = [8.5, -58.0, 0.5];
            for _ in 0..80 {
                stepper.tick(&mut pose, &world);
            }
            let at = pose.block_pos();
            assert!(
                near(at.0, at.1, at.2),
                "stride {stride}: at {at:?}, path {path:?}"
            );
        }
    }

    /// Onto the ledge at the mouth of a wide tunnel, from the ground before it.
    #[test]
    fn steps_up_on_the_ledge_at_a_mouth() {
        let mut world = flat_test_world();
        for z in 0..=15 {
            for x in 8..=9 {
                for y in -60..=-50 {
                    if x == 9 || y == -60 || y > -55 {
                        world.set_block(x, y, z, 9);
                    }
                }
            }
        }
        for stride in [0.0, 1.5, 4.0] {
            let mut pose = Pose {
                xyz: [8.5, -60.0, -0.5],
                angles: [0.0, 0.0],
            };
            let mut stepper = Stepper {
                on_ground: true,
                stride,
                ..Default::default()
            };
            stepper.set_path((0..=9).map(|z| (8, -59, z)).collect());
            for _ in 0..90 {
                stepper.tick(&mut pose, &world);
            }
            assert_eq!(pose.block_pos(), (8, -59, 9), "stride {stride}");
        }
    }

    /// From a ledge five over the floor of a tunnel, never elsewhere.
    #[test]
    fn lands_on_a_fence_half_a_block_up_and_walks_off() {
        let mut world = flat_test_world();
        let fence = crate::registry::state_id("oak_fence", []).unwrap();
        world.set_block(0, -60, 0, fence);
        let mut pose = Pose {
            xyz: [0.5, -57.0, 0.5],
            angles: [0.0, 0.0],
        };
        let mut s = Stepper::default();
        for _ in 0..40 {
            s.tick(&mut pose, &world);
        }
        assert!(
            s.on_ground && (pose.xyz[1] + 58.5).abs() < 1e-6,
            "{:?}",
            pose.xyz
        );
        s.set_path(vec![(1, -60, 0)]);
        for _ in 0..40 {
            s.tick(&mut pose, &world);
        }
        assert!(
            s.on_ground && pose.xyz == [1.5, -60.0, 0.5],
            "{:?}",
            pose.xyz
        );
    }

    #[test]
    fn drops_five_into_a_tunnel() {
        let mut world = flat_test_world();
        for z in 0..=15 {
            for x in 0..=6 {
                for y in -60..=-56 {
                    world.set_block(x, y, z, 9);
                }
            }
        }
        let goal = |w: &World| {
            find_path(
                w,
                (6, -55, 5),
                |x, y, z| (x, y, z) == (9, -60, 5),
                |x, _, _| (x - 9).abs() * 10,
                5000,
            )
        };
        assert!(goal(&world).is_none_or(|p| p.last() != Some(&(9, -60, 5))));
        world.dig_only = Some(Vec::new());
        let path = goal(&world).unwrap();
        for stride in [0.0, 1.5, 4.0] {
            let mut pose = Pose {
                xyz: [6.5, -55.0, 5.5],
                angles: [0.0, 0.0],
            };
            let mut stepper = Stepper {
                on_ground: true,
                stride,
                ..Default::default()
            };
            stepper.set_path(path.clone());
            for _ in 0..80 {
                stepper.tick(&mut pose, &world);
            }
            assert_eq!(pose.block_pos(), (9, -60, 5), "stride {stride}");
        }
    }

    #[test]
    fn falls_straight_with_a_way_back_up() {
        let mut world = flat_test_world();
        world.set_block(6, -50, 5, 1);
        for stride in [0.0, 4.0] {
            let mut pose = Pose {
                xyz: [6.5, -40.0, 5.5],
                angles: [0.0, 0.0],
            };
            let mut stepper = Stepper {
                stride,
                ..Default::default()
            };
            for t in 0..60 {
                if t == 8 {
                    stepper.set_path(vec![(7, -39, 5), (8, -39, 5)]);
                }
                stepper.tick(&mut pose, &world);
                if stepper.on_ground {
                    break;
                }
            }
            assert_eq!(pose.block_pos(), (6, -49, 5), "stride {stride}");
        }
    }

    /// Under water, the head 0.00001 inside the lid as the server had put it: it stays under it and knows it floats.
    #[test]
    fn stays_under_a_lid_its_head_touches() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for y in -60..=-56 {
            for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                world.set_block(5 + dx, y, 5 + dz, 1);
            }
            world.set_block(5, y, 5, water);
        }
        world.set_block(5, -55, 5, 1);
        assert!(world.is_water(5, -58, 5));
        let mut pose = Pose {
            xyz: [5.5, -56.79999, 5.5],
            angles: [0.0, 0.0],
        };
        let mut s = Stepper::default();
        s.reset();
        s.sense(pose.xyz, &world);
        assert!(s.in_water && !s.on_ground);
        for _ in 0..40 {
            s.swim_up = true;
            s.tick(&mut pose, &world);
            assert!(pose.xyz[1] <= -56.79999 + 1e-9, "{:?}", pose.xyz);
        }
        s.sense([5.5, -60.0, 5.5], &world);
        assert!(s.in_water && s.on_ground);
    }

    #[test]
    fn drops_a_path_whose_step_was_dug_away() {
        let mut world = flat_test_world();
        world.set_block(6, -60, 5, 1);
        for stride in [0.0, 1.0] {
            let mut pose = Pose {
                xyz: [5.5, -60.0, 5.5],
                angles: [0.0, 0.0],
            };
            let mut stepper = Stepper {
                on_ground: true,
                stride,
                ..Default::default()
            };
            stepper.set_path(vec![(6, -59, 5), (7, -60, 5)]);
            world.set_block(6, -60, 5, 0);
            for _ in 0..3 {
                stepper.tick(&mut pose, &world);
            }
            assert!(!stepper.has_path());
            world.set_block(6, -60, 5, 1);
        }
    }

    #[test]
    fn crosses_two_consecutive_one_high_walls() {
        let mut world = flat_test_world();
        // Two 1-high walls separated by a 1-wide trench (nav_walls geometry)
        for z in -10..=10 {
            world.set_block(3, -60, z, 9);
            world.set_block(5, -60, z, 9);
        }
        let path = find_path(
            &world,
            (0, -60, 0),
            |x, y, z| (x, y, z) == (10, -60, 0),
            |x, y, z| ((10 - x).abs() + (-60 - y).abs() + z.abs()) * 10,
            2000,
        )
        .unwrap();
        assert_eq!(path.last().copied(), Some((10, -60, 0)));

        let mut pose = Pose {
            xyz: [0.5, -60.0, 0.5],
            angles: [0.0, 0.0],
        };
        let mut stepper = Stepper::default();
        stepper.set_path(path);
        for _ in 0..200 {
            stepper.tick(&mut pose, &world);
            if !stepper.has_path() {
                break;
            }
        }
        assert!(!stepper.has_path(), "stuck at {:?}", pose.xyz);
        assert!((pose.xyz[0] - 10.5).abs() < 0.3, "x={}", pose.xyz[0]);
        assert!((pose.xyz[1] - -60.0).abs() < 0.05);
    }

    /// Solid cells around (3412, 64, 1103) of the trench world, where Engine bots bounced in place.
    fn trench_hill_world() -> World {
        let mut world = World::default();
        for cx in (3404 >> 4)..=(3420 >> 4) {
            for cz in (1096 >> 4)..=(1112 >> 4) {
                world.chunks.insert(
                    (cx, cz),
                    ChunkColumn {
                        min_y: -64,
                        sections: (0..24).map(|_| SectionStorage::Uniform(0)).collect(),
                    },
                );
            }
        }
        for cell in include_str!("../testdata/trench_hill_3412.txt").split("),(") {
            let v: Vec<i32> = cell
                .trim_matches(|c| c == '(' || c == ')')
                .split(',')
                .map(|n| n.trim().parse().unwrap())
                .collect();
            world.set_block(v[0], v[1], v[2], 9);
        }
        world
    }

    #[test]
    fn climbs_the_trench_hill_steps() {
        let world = trench_hill_world();
        let path = vec![
            (3412, 64, 1103),
            (3411, 65, 1103),
            (3410, 66, 1103),
            (3409, 67, 1103),
        ];
        for start in [
            [3412.7, 64.0, 1103.8],
            [3412.5, 64.0, 1103.5],
            [3412.2, 64.0, 1103.6],
        ] {
            let mut pose = Pose {
                xyz: start,
                angles: [0.0, 0.0],
            };
            let mut stepper = Stepper::default();
            stepper.on_ground = true;
            stepper.set_path(path.clone());
            for _ in 0..200 {
                stepper.tick(&mut pose, &world);
                if !stepper.has_path() {
                    break;
                }
            }
            assert!(
                (
                    pose.xyz[0].floor() as i32,
                    pose.xyz[1].floor() as i32,
                    pose.xyz[2].floor() as i32
                ) == (3409, 67, 1103),
                "from {:?} stuck at {:?}, next {:?}",
                start,
                pose.xyz,
                stepper.waypoints.front()
            );
        }
    }

    #[test]
    fn steps_from_off_centre_into_a_pool() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        for x in -10..=20 {
            for z in -10..=20 {
                world.set_block(x, -61, z, 9);
            }
        }
        for x in 5..=7 {
            for z in 2..=8 {
                world.set_block(x, -64, z, 9);
                for y in -63..=-61 {
                    world.set_block(x, y, z, water);
                }
            }
        }
        let mut pose = Pose {
            xyz: [4.5, -60.0, 4.879],
            angles: [0.0, 0.0],
        };
        let mut stepper = Stepper::default();
        stepper.on_ground = true;
        stepper.set_path(vec![(4, -60, 4), (5, -61, 4)]);
        let mut trail = Vec::new();
        for _ in 0..60 {
            stepper.tick(&mut pose, &world);
            trail.push((pose.xyz, stepper.waypoints.len()));
            if !stepper.has_path() {
                break;
            }
        }
        assert!(
            !stepper.has_path(),
            "stuck: {:?}",
            &trail[trail.len().saturating_sub(5)..]
        );
    }

    #[test]
    fn steps_from_a_pillar_onto_a_column_top() {
        for &(px, pz) in &[(0.5, 1.5), (0.7, 1.5), (0.5, 1.9), (0.3, 1.1), (0.69, 1.69)] {
            let mut world = flat_test_world();
            for x in -10..=20 {
                for z in -10..=20 {
                    world.set_block(x, -61, z, 9);
                }
            }
            for x in 1..=3 {
                for z in 0..=2 {
                    for y in -60..=-58 {
                        world.set_block(x, y, z, 9);
                    }
                }
            }
            world.set_block(0, -60, 1, 9);
            world.set_block(0, -59, 1, 9);
            let mut pose = Pose {
                xyz: [px, -58.0, pz],
                angles: [0.0, 0.0],
            };
            let mut stepper = Stepper::default();
            stepper.on_ground = true;
            stepper.set_path(vec![(1, -57, 1)]);
            let mut trail = Vec::new();
            for _ in 0..80 {
                stepper.tick(&mut pose, &world);
                trail.push(pose.xyz);
                if !stepper.has_path() {
                    break;
                }
            }
            assert!(
                pose.xyz[1] >= -57.0 && (pose.xyz[0] - 1.5).abs() < 0.3,
                "from ({px},{pz}) stuck at {:?}; trail {:?}",
                pose.xyz,
                &trail[..trail.len().min(12)]
            );
        }
    }

    #[test]
    fn half_a_way_stays_in_the_tunnel() {
        let mut world = flat_test_world();
        let (sx, sy, sz) = (5, -60, 5);
        let goal = (14, sy + 20, 5);
        let far = |w: &World| {
            let h = |x: i32, y: i32, z: i32| {
                ((x - goal.0).abs() + (y - goal.1).abs() + (z - goal.2).abs()) * 10
            };
            find_path(w, (sx, sy, sz), |x, y, z| (x, y, z) == goal, h, 5000)
                .and_then(|p| p.last().map(|c| c.0))
        };
        assert_eq!(far(&world), Some(14));
        world.roof = Some(
            (0..=8)
                .flat_map(|x| (0..=10).map(move |z| ((x, z), (sy - 2, sy + 4))))
                .collect(),
        );
        assert_eq!(far(&world), Some(8));
    }

    #[test]
    fn steps_out_of_a_hole_onto_a_corner() {
        let mut world = flat_test_world();
        for x in 0..=15 {
            for z in 0..=15 {
                world.set_block(x, 62, z, 9);
            }
        }
        for &(x, y, z) in &[(6, 63, 7), (6, 63, 8), (7, 63, 8), (6, 64, 7), (6, 64, 8)] {
            world.set_block(x, y, z, 9);
        }
        let mut pose = Pose {
            xyz: [7.5, 63.0, 7.61],
            angles: [0.0, 0.0],
        };
        let mut stepper = Stepper::default();
        stepper.on_ground = true;
        stepper.set_path(vec![(7, 64, 8), (6, 65, 8), (5, 65, 9)]);
        let mut trail = Vec::new();
        for _ in 0..120 {
            stepper.tick(&mut pose, &world);
            trail.push([
                (pose.xyz[0] * 100.0).round() / 100.0,
                (pose.xyz[1] * 100.0).round() / 100.0,
                (pose.xyz[2] * 100.0).round() / 100.0,
            ]);
            if !stepper.has_path() {
                break;
            }
        }
        assert!(
            !stepper.has_path(),
            "stuck at {:?}; trail {:?}",
            pose.xyz,
            &trail[..trail.len().min(30)]
        );
    }

    #[test]
    fn walks_along_a_pool_to_reach_its_far_end() {
        let mut world = flat_test_world();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id;
        // floor top at y=-61 everywhere; a pool x 5..=7, z 2..=8, water y -63..=-61 on a floor at -64
        for x in 5..=7 {
            for z in 2..=8 {
                world.set_block(x, -64, z, 9);
                for y in -63..=-61 {
                    world.set_block(x, y, z, water);
                }
            }
        }
        for x in -10..=20 {
            for z in -10..=20 {
                if !(5..=7).contains(&x) || !(2..=8).contains(&z) {
                    world.set_block(x, -61, z, 9);
                }
            }
        }
        let target = (6, -61, 2);
        let (tx, ty, tz) = (6.5, -60.5, 2.5);
        let path = find_path(
            &world,
            (4, -60, 8),
            |x, y, z| {
                let dx = f64::from(x) + 0.5 - tx;
                let dy = f64::from(y) + 1.62 - ty;
                let dz = f64::from(z) + 0.5 - tz;
                dx * dx + dy * dy + dz * dz <= 3.7 * 3.7 && (x, z) != (target.0, target.2)
            },
            |x, y, z| ((x - target.0).abs() + (y - target.1).abs() + (z - target.2).abs()) * 10,
            20_000,
        )
        .expect("a path");
        let mut pose = Pose {
            xyz: [4.5, -60.0, 8.5],
            angles: [0.0, 0.0],
        };
        let mut stepper = Stepper::default();
        stepper.on_ground = true;
        stepper.set_path(path.clone());
        for _ in 0..400 {
            stepper.tick(&mut pose, &world);
            if !stepper.has_path() {
                break;
            }
        }
        let end = *path.last().unwrap();
        assert!(
            (pose.xyz[0] - (f64::from(end.0) + 0.5)).abs() < 0.3
                && (pose.xyz[2] - (f64::from(end.2) + 0.5)).abs() < 0.3,
            "path {:?} ended at {:?}, next {:?}",
            path,
            pose.xyz,
            stepper.waypoints.front()
        );
    }
}
