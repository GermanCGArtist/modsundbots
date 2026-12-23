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
        && (world.is_solid(x, y - 1, z) || world.is_water(x, y, z) || world.is_water(x, y - 1, z))
}

#[allow(dead_code)]
pub fn is_standable_dry(world: &World, x: i32, y: i32, z: i32) -> bool {
    world.is_solid(x, y - 1, z) && world.is_passable(x, y, z) && world.is_passable(x, y + 1, z)
}

/// Whether the player's box at this position is free of blocks and lava.
pub fn aabb_clear(world: &World, x: f64, y: f64, z: f64) -> bool {
    !aabb_any(x, y, z, |bx, by, bz| !is_open_for_body(world, bx, by, bz))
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
    let mut expanded = 0usize;

    while let Some(Node { g, pos: cur, .. }) = open.pop() {
        if g > nodes.get(&cur).map_or(i32::MAX, |n| n.0) {
            continue;
        }
        if goal_fn(cur.0, cur.1, cur.2) {
            return Some(reconstruct(&nodes, cur, start));
        }
        expanded += 1;
        if expanded >= max_nodes {
            break;
        }
        // leaving a cell near where this bot died costs extra: the search goes round it when it can
        let g = g + world.danger_cost(cur.0, cur.2);

        let (x, y, z) = cur;
        let cur_h = heuristic(x, y, z);
        if cur != start && cur_h < best_partial_h {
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
            if is_open_for_body(world, nx, y, nz) && is_open_for_body(world, nx, y + 1, nz) {
                for drop in 1..=35 {
                    let ny = y - drop;
                    let Some(info) = world.info(nx, ny, nz) else {
                        break;
                    };
                    if info.is_lava() || world.is_lava(nx, ny - 1, nz) {
                        break;
                    }
                    if info.is_water() {
                        // a drop of 3 or more into water is a way into a pond whose walls are as high: nothing
                        // in the path climbs back out, and where the Engine may not place or break blocks
                        // (outside the job's boxes) the bots stay there. Go round.
                        if drop <= 2 && is_standable(world, nx, ny, nz) {
                            push_neighbor(
                                cur,
                                (nx, ny, nz),
                                g + 25 + drop * 2,
                                &heuristic,
                                &mut nodes,
                                &mut open,
                            );
                        }
                        break;
                    }
                    if drop <= 3 && is_standable(world, nx, ny, nz) {
                        push_neighbor(
                            cur,
                            (nx, ny, nz),
                            g + 12 + drop * 2,
                            &heuristic,
                            &mut nodes,
                            &mut open,
                        );
                        break;
                    }
                    if !info.is_passable() {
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

    if best_partial != start {
        Some(reconstruct(&nodes, best_partial, start))
    } else {
        None
    }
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
            if (pose.xyz[1] - floor_y).abs() < 0.08 {
                pose.xyz[1] = floor_y;
                self.vy = 0.0;
                self.on_ground = true;
            }
        } else {
            self.on_ground = false;
        }

        // Lava is a wall to keep out of, but no wall to a bot it has already run onto: with every move 'blocked'
        // the bot stood in it until it died (clear_seal).
        let burning = in_lava(world, pose.xyz[0], pose.xyz[1], pose.xyz[2]);
        let clear = |x: f64, y: f64, z: f64| {
            if burning {
                !aabb_any(x, y, z, |bx, by, bz| world.is_solid(bx, by, bz))
            } else {
                aabb_clear(world, x, y, z)
            }
        };

        let mut h_coll = false;
        let prev_xz = (pose.xyz[0], pose.xyz[2]);

        if let Some(&(wx, wy, wz)) = self.waypoints.front() {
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
                        if clear(nx, y, cz) {
                            cx = nx;
                        } else {
                            h_coll = true;
                        }
                    } else if clear(cx, y, nz) {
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
            } else {
                self.vy = (self.vy - 0.02).max(-0.12);
            }
            let next_y = pose.xyz[1] + self.vy;
            if clear(pose.xyz[0], next_y, pose.xyz[2]) {
                pose.xyz[1] = next_y;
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
            if self.vy <= 0.0 {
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

fn has_floor_support(world: &World, x: f64, feet_y: f64, z: f64) -> bool {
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
