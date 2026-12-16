//! 20 Hz physics stepper, collision guard, and 3D A* pathfinder.

use crate::protocol::Pose;
use crate::world::World;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, VecDeque};

const PLAYER_HALF_W: f64 = 0.28;
const PLAYER_H: f64 = 1.78;
const WALK_SPEED: f64 = 0.21;
const JUMP_VY: f64 = 0.42;

pub fn is_standable(world: &World, x: i32, y: i32, z: i32) -> bool {
    world.is_solid(x, y - 1, z) && world.is_air(x, y, z) && world.is_air(x, y + 1, z)
}

pub fn aabb_clear(world: &World, x: f64, y: f64, z: f64) -> bool {
    let min_x = (x - PLAYER_HALF_W).floor() as i32;
    let max_x = (x + PLAYER_HALF_W).floor() as i32;
    let min_y = (y + 0.01).floor() as i32;
    let max_y = (y + PLAYER_H).floor() as i32;
    let min_z = (z - PLAYER_HALF_W).floor() as i32;
    let max_z = (z + PLAYER_HALF_W).floor() as i32;
    for by in min_y..=max_y {
        for bz in min_z..=max_z {
            for bx in min_x..=max_x {
                if !world.is_air(bx, by, bz) {
                    return false;
                }
            }
        }
    }
    true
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
    if goal_fn(start.0, start.1, start.2) {
        return Some(Vec::new());
    }

    let mut open = BinaryHeap::new();
    let mut g_score: HashMap<(i32, i32, i32), i32> = HashMap::new();
    let mut came_from: HashMap<(i32, i32, i32), (i32, i32, i32)> = HashMap::new();

    let start_h = heuristic(start.0, start.1, start.2);
    g_score.insert(start, 0);
    open.push(Node {
        f: start_h,
        g: 0,
        pos: start,
    });

    let mut best_partial = start;
    let mut best_partial_h = start_h;
    let mut expanded = 0usize;

    while let Some(Node { g, pos: cur, .. }) = open.pop() {
        if g > *g_score.get(&cur).unwrap_or(&i32::MAX) {
            continue;
        }
        if goal_fn(cur.0, cur.1, cur.2) {
            return Some(reconstruct(&came_from, cur, start));
        }
        expanded += 1;
        if expanded >= max_nodes {
            break;
        }

        let (x, y, z) = cur;
        let cur_h = heuristic(x, y, z);
        if cur != start && cur_h < best_partial_h {
            best_partial_h = cur_h;
            best_partial = cur;
        }

        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let nx = x + dx;
            let nz = z + dz;
            if is_standable(world, nx, y, nz) {
                push_neighbor(
                    cur,
                    (nx, y, nz),
                    g + 10,
                    &heuristic,
                    &mut g_score,
                    &mut came_from,
                    &mut open,
                );
            }
            if world.is_air(x, y + 2, z) && is_standable(world, nx, y + 1, nz) {
                push_neighbor(
                    cur,
                    (nx, y + 1, nz),
                    g + 18,
                    &heuristic,
                    &mut g_score,
                    &mut came_from,
                    &mut open,
                );
            }
            if world.is_air(nx, y, nz) && world.is_air(nx, y + 1, nz) {
                for drop in 1..=3 {
                    let ny = y - drop;
                    if is_standable(world, nx, ny, nz) {
                        push_neighbor(
                            cur,
                            (nx, ny, nz),
                            g + 12 + drop * 2,
                            &heuristic,
                            &mut g_score,
                            &mut came_from,
                            &mut open,
                        );
                        break;
                    }
                    if !world.is_air(nx, ny, nz) {
                        break;
                    }
                }
            }
        }

        for (dx, dz) in [(1, 1), (1, -1), (-1, 1), (-1, -1)] {
            let nx = x + dx;
            let nz = z + dz;
            if is_standable(world, nx, y, nz)
                && world.is_air(x + dx, y, z)
                && world.is_air(x + dx, y + 1, z)
                && world.is_air(x, y, z + dz)
                && world.is_air(x, y + 1, z + dz)
            {
                push_neighbor(
                    cur,
                    (nx, y, nz),
                    g + 14,
                    &heuristic,
                    &mut g_score,
                    &mut came_from,
                    &mut open,
                );
            }
        }
    }

    if best_partial != start {
        Some(reconstruct(&came_from, best_partial, start))
    } else {
        None
    }
}

fn push_neighbor<H: Fn(i32, i32, i32) -> i32>(
    cur: (i32, i32, i32),
    next: (i32, i32, i32),
    cand_g: i32,
    heuristic: &H,
    g_score: &mut HashMap<(i32, i32, i32), i32>,
    came_from: &mut HashMap<(i32, i32, i32), (i32, i32, i32)>,
    open: &mut BinaryHeap<Node>,
) {
    if cand_g < *g_score.get(&next).unwrap_or(&i32::MAX) {
        g_score.insert(next, cand_g);
        came_from.insert(next, cur);
        let f = cand_g + heuristic(next.0, next.1, next.2);
        open.push(Node {
            f,
            g: cand_g,
            pos: next,
        });
    }
}

fn reconstruct(
    came_from: &HashMap<(i32, i32, i32), (i32, i32, i32)>,
    mut cur: (i32, i32, i32),
    start: (i32, i32, i32),
) -> Vec<(i32, i32, i32)> {
    let mut path = Vec::new();
    while cur != start {
        path.push(cur);
        match came_from.get(&cur) {
            Some(&prev) => cur = prev,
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
    pub stuck_ticks: u32,
}

impl Stepper {
    pub fn reset(&mut self) {
        self.waypoints.clear();
        self.vy = 0.0;
        self.on_ground = true;
        self.stuck_ticks = 0;
    }

    pub fn clear_path(&mut self) {
        self.waypoints.clear();
        self.stuck_ticks = 0;
    }

    pub fn set_path(&mut self, path: Vec<(i32, i32, i32)>) {
        self.waypoints = path.into_iter().collect();
        self.stuck_ticks = 0;
    }

    pub fn has_path(&self) -> bool {
        !self.waypoints.is_empty()
    }

    /// Steps physics & movement by one 50 ms tick. Returns `(on_ground, horizontal_collision)`.
    pub fn tick(&mut self, pose: &mut Pose, world: &World) -> (bool, bool) {
        let bx = pose.xyz[0].floor() as i32;
        let by = pose.xyz[1].floor() as i32;
        let bz = pose.xyz[2].floor() as i32;

        if world.get_block(bx, by - 1, bz).is_none() {
            self.vy = 0.0;
            self.on_ground = true;
            return (true, false);
        }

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

        let mut h_coll = false;
        let prev_xz = (pose.xyz[0], pose.xyz[2]);

        if let Some(&(wx, wy, wz)) = self.waypoints.front() {
            let tx = f64::from(wx) + 0.5;
            let tz = f64::from(wz) + 0.5;
            let dx = tx - pose.xyz[0];
            let dz = tz - pose.xyz[2];
            let dist = (dx * dx + dz * dz).sqrt();
            let (yaw, _) = look_at(pose.xyz[0], pose.xyz[1], pose.xyz[2], tx, pose.xyz[1], tz);
            pose.angles[0] = yaw;

            let need_jump = wy > pose.xyz[1].floor() as i32;
            if need_jump && self.on_ground && dist <= 1.25 {
                self.vy = JUMP_VY;
                self.on_ground = false;
            }

            if dist > 1e-4 {
                let step = dist.min(WALK_SPEED);
                let nx = pose.xyz[0] + dx / dist * step;
                let nz = pose.xyz[2] + dz / dist * step;
                if aabb_clear(world, nx, pose.xyz[1], nz) {
                    pose.xyz[0] = nx;
                    pose.xyz[2] = nz;
                } else if aabb_clear(world, nx, pose.xyz[1], pose.xyz[2]) {
                    pose.xyz[0] = nx;
                    h_coll = true;
                } else if aabb_clear(world, pose.xyz[0], pose.xyz[1], nz) {
                    pose.xyz[2] = nz;
                    h_coll = true;
                } else {
                    h_coll = true;
                }
            }
        }

        if !self.on_ground {
            let next_y = pose.xyz[1] + self.vy;
            if self.vy <= 0.0 {
                let test_floor = next_y.floor();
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
            } else if aabb_clear(world, pose.xyz[0], next_y, pose.xyz[2]) {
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
            if dist <= 0.16 && (pose.xyz[1] - f64::from(wy)).abs() <= 0.15 && self.on_ground {
                pose.xyz[1] = f64::from(wy);
                self.waypoints.pop_front();
                self.stuck_ticks = 0;
            } else {
                let moved =
                    ((pose.xyz[0] - prev_xz.0).powi(2) + (pose.xyz[2] - prev_xz.1).powi(2)).sqrt();
                if moved < 0.01 && self.on_ground {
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

    #[test]
    fn path_around_wall_and_step_up() {
        let mut world = flat_test_world();
        for z in -2..=2 {
            world.set_block(3, -60, z, 9);
            world.set_block(3, -59, z, 9);
        }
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
}
