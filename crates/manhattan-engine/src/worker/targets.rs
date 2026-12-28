//! Which block or cell comes next: to dig, plug, fill, mine, cut or build, and from where.

use super::*;

pub(super) fn pillar_target_cell(world: &World, y_hint: i32, x: i32, z: i32) -> (i32, i32, i32) {
    let mut y = y_hint;
    while y > -64 && !world.is_solid(x, y - 1, z) {
        y -= 1;
    }
    (x, y, z)
}

/// How high to aim for a far place: over the ground there and the ground over the bot (out of a cave it is in).
pub(super) fn over_ground(world: &World, me: (i32, i32, i32), to: (i32, i32, i32)) -> i32 {
    let ground = |c: (i32, i32, i32)| {
        let y = (c.1..320)
            .rev()
            .find(|&y| world.is_solid(c.0, y, c.2) || world.is_fluid(c.0, y, c.2))?;
        // (the Nether's roof is no ground)
        (world.block_name(c.0, y, c.2) != Some("bedrock")).then_some(y + 1)
    };
    ground(to)
        .unwrap_or(to.1)
        .max(ground(me).unwrap_or(me.1))
        .max(me.1)
}

/// A player standing at `p` has nothing but `c` under it, and more than 3 to fall without.
pub(super) fn would_fall(world: &World, p: [f64; 3], c: (i32, i32, i32), health: f32) -> bool {
    let y = (p[1] - 0.01).floor() as i32;
    if y != c.1 || p[1] - f64::from(c.1 + 1) > 0.3 {
        return false;
    }
    let span = |v: f64| (v - 0.3).floor() as i32..=(v + 0.299).floor() as i32;
    let under: Vec<(i32, i32)> = span(p[0])
        .flat_map(|x| span(p[2]).map(move |z| (x, z)))
        .collect();
    if !under.contains(&(c.0, c.2))
        || under
            .iter()
            .any(|&(x, z)| (x, z) != (c.0, c.2) && world.is_solid(x, y, z))
    {
        return false;
    }
    // (a fall it gets over with 3 hearts left is taken: a bot waited for work on one block 11 up, and two in a row stood two
    // minutes each before that last block of their section)
    let far = 3 + (health - 6.0).max(0.0) as i32;
    !under.iter().any(|&(x, z)| {
        (1..=far).any(|d| world.is_solid(x, y - d, z))
            || (1..=30)
                .find(|&d| !world.is_passable(x, y - d, z) || world.is_fluid(x, y - d, z))
                .is_some_and(|d| world.is_fluid(x, y - d, z))
    })
}

/// `c` is below a bot that is in the air, or whose floor it has just dug: many digs go out in one tick, and the bot is only
/// moved after them. (All 40 blocks of a pillar went that way in one tick.)
pub(super) fn dug_from_under(
    world: &World,
    p: [f64; 3],
    c: (i32, i32, i32),
    on_ground: bool,
) -> bool {
    let y = (p[1] - 0.01).floor() as i32;
    let span = |v: f64| (v - 0.3).floor() as i32..=(v + 0.299).floor() as i32;
    let under: Vec<(i32, i32)> = span(p[0])
        .flat_map(|x| span(p[2]).map(move |z| (x, z)))
        .collect();
    under.contains(&(c.0, c.2))
        && c.1 <= y
        && (!on_ground || !under.iter().any(|&(x, z)| world.is_solid(x, y, z)))
}

/// A player standing at `p` has its body in the cell.
pub(super) fn stands_in(p: [f64; 3], c: (i32, i32, i32)) -> bool {
    let near = |v: f64, lo: i32| v + 0.3 > f64::from(lo) && v - 0.3 < f64::from(lo + 1);
    near(p[0], c.0) && near(p[2], c.2) && p[1] < f64::from(c.1 + 1) && p[1] + 1.8 > f64::from(c.1)
}

/// The steps from `end` to the `pick`th (round and round) of the cells within reach of the chest that `end` connects to.
pub(super) fn way_to_own_place(
    world: &World,
    end: (i32, i32, i32),
    chest: (i32, i32, i32),
    pick: usize,
) -> Vec<(i32, i32, i32)> {
    let reach = |c: (i32, i32, i32)| {
        let (dx, dy, dz) = (
            f64::from(c.0 - chest.0),
            f64::from(c.1 - chest.1) + 1.12,
            f64::from(c.2 - chest.2),
        );
        dx * dx + dy * dy + dz * dz <= 3.7 * 3.7 && (c.0, c.2) != (chest.0, chest.2)
    };
    if !reach(end) {
        return Vec::new();
    }
    // (cell, the index it was reached from)
    let mut cells = vec![(end, 0usize)];
    let mut i = 0;
    while i < cells.len() {
        let at = cells[i].0;
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let c = (at.0 + dx, at.1, at.2 + dz);
            if reach(c)
                && !cells.iter().any(|(o, _)| *o == c)
                && movement::is_standable_dry(world, c.0, c.1, c.2)
            {
                cells.push((c, i));
            }
        }
        i += 1;
    }
    let mut at = pick % cells.len();
    let mut way = Vec::new();
    while at != 0 {
        way.push(cells[at].0);
        at = cells[at].1;
    }
    way.reverse();
    way
}

pub(super) fn nearest_standable(world: &World, pos: (i32, i32, i32)) -> (i32, i32, i32) {
    if is_standable(world, pos.0, pos.1, pos.2) {
        return pos;
    }
    let mut best = pos;
    let mut best_d2 = i32::MAX;
    for dy in -2..=2 {
        for dz in -1..=1 {
            for dx in -1..=1 {
                let c = (pos.0 + dx, pos.1 + dy, pos.2 + dz);
                if is_standable(world, c.0, c.1, c.2) {
                    let d2 = dx * dx + dy * dy + dz * dz;
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best = c;
                    }
                }
            }
        }
    }
    best
}

pub(super) fn best_face(ex: f64, ey: f64, ez: f64, tx: f64, ty: f64, tz: f64) -> Direction {
    let dx = ex - tx;
    let dy = ey - ty;
    let dz = ez - tz;
    if dy.abs() >= dx.abs() && dy.abs() >= dz.abs() {
        if dy >= 0.0 {
            Direction::Up
        } else {
            Direction::Down
        }
    } else if dx.abs() >= dz.abs() {
        if dx >= 0.0 {
            Direction::East
        } else {
            Direction::West
        }
    } else if dz >= 0.0 {
        Direction::South
    } else {
        Direction::North
    }
}

pub(super) fn in_any_box(boxes: &[Box3], x: i32, y: i32, z: i32) -> bool {
    boxes
        .iter()
        .any(|b| x >= b.x && x <= b.east && y >= b.y && y <= b.top && z >= b.z && z <= b.south)
}

pub(super) fn is_exposed(world: &World, x: i32, y: i32, z: i32) -> bool {
    [
        (0, 1, 0),
        (1, 0, 0),
        (-1, 0, 0),
        (0, 0, 1),
        (0, 0, -1),
        (0, -1, 0),
    ]
    .into_iter()
    .any(|(dx, dy, dz)| world.is_passable(x + dx, y + dy, z + dz))
}

#[allow(clippy::type_complexity)]
/// Distance from a point to the nearest point of a block's cube.
pub(super) fn dist_to_block(px: f64, py: f64, pz: f64, bx: i32, by: i32, bz: i32) -> f64 {
    let axis = |p: f64, b: i32| {
        let lo = f64::from(b);
        if p < lo {
            lo - p
        } else if p > lo + 1.0 {
            p - lo - 1.0
        } else {
            0.0
        }
    };
    (axis(px, bx).powi(2) + axis(py, by).powi(2) + axis(pz, bz).powi(2)).sqrt()
}

pub(super) fn pick_clear_target(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    lease_guard: Option<(&Assignment, &WorkWorld, &str, i64, i64, &[Lock])>,
    skipped: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    allow_wet_adjacent: bool,
    stick: Option<(i32, i32, i32)>,
    held_ok: &dyn Fn(u32) -> bool,
    layers: bool,
) -> Option<(i32, i32, i32)> {
    let _t = crate::prof::PICK.time();
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let feet = pose.block_pos();
    let cands = clear_candidates(
        world,
        boxes,
        excluded,
        lease_guard,
        skipped,
        allow_wet_adjacent,
    );
    pick_from_candidates(
        world, boxes, excluded, &cands, pose, stick, px, py, pz, feet, held_ok, layers,
    )
    .map(|(pos, in_reach, stick_ok)| {
        if stick_ok && !in_reach {
            stick.unwrap()
        } else {
            pos
        }
    })
}

/// What can be dug in the boxes now is all the bot's own. A block beside a fluid does not count, as it does not when the
/// next one is picked: it waits until the fluid is closed. (Counted here only, one such block sent a bot up a tower to its
/// old blocks over the section, and at the top down again to dig the tower's foot, for 13 minutes: S1 End Portal)
pub(super) fn only_own_dry(
    world: &World,
    boxes: &[Box3],
    skipped: &HashSet<(i32, i32, i32)>,
    own: &HashSet<(i32, i32, i32)>,
) -> bool {
    clear_candidates(world, boxes, &[], None, skipped, false)
        .iter()
        .all(|c| own.contains(&(c.0, c.1, c.2)))
}

/// The blocks a clear may mine next: exposed area blocks (not air, fluid or unbreakable, not skipped, not
/// excluded, permitted by the lease), with the bottom of their box.
#[allow(clippy::type_complexity)]
pub(super) fn clear_candidates(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    lease_guard: Option<(&Assignment, &WorkWorld, &str, i64, i64, &[Lock])>,
    skipped: &HashSet<(i32, i32, i32)>,
    allow_wet_adjacent: bool,
) -> Vec<(i32, i32, i32, i32)> {
    let mut cands: Vec<(i32, i32, i32, i32)> = Vec::new();

    for b in boxes {
        for y in (b.y..=b.top).rev() {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if skipped.contains(&(x, y, z)) || in_any_box(excluded, x, y, z) {
                        continue;
                    }
                    let Some(state) = world.get_block(x, y, z) else {
                        continue;
                    };
                    let info = registry::block_info(state);
                    if info.is_air()
                        || info.is_fluid()
                        || info.is_unbreakable()
                        || world.is_kept(x, y, z)
                    {
                        continue;
                    }
                    if !allow_wet_adjacent && world.touches_fluid_side_or_top(x, y, z) {
                        continue;
                    }
                    if let Some((assignment, work_world, chunk_key, epoch, now_millis, locks)) =
                        lease_guard
                    {
                        if !assignment.permits(
                            work_world,
                            chunk_key,
                            epoch,
                            now_millis,
                            Action::Break,
                            x,
                            y,
                            z,
                            locks,
                        ) {
                            continue;
                        }
                    }
                    // (water that only runs along the dug tunnel is open too: under a stream down the stairs of a mine's
                    // shaft no bot saw a floor to dig, and every level under it stayed shut)
                    let exposed = y == b.top
                        || is_exposed(world, x, y, z)
                        || [(0, 1, 0), (1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1)]
                            .into_iter()
                            .any(|(dx, dy, dz)| world.runs_in_tunnel(x + dx, y + dy, z + dz));
                    if !exposed {
                        continue;
                    }
                    cands.push((x, y, z, b.y));
                }
            }
        }
    }
    cands
}

/// How deep the clear may dig now: three layers at a time from the highest block left within 16, also from beside
/// it (up first, then down). Digging all in reach,
/// a bot sank into its own crater within a tick or two, and what was left stood over it, to be dug from jumps at a
/// fifth of the speed (32 x 3 x 32 took 4 s, 32 x 8 x 32 took 134 s and now 16). MANHATTAN_LAYERS=0 digs as before, 1 lets a
/// bot at the foot dig from there.
pub(super) fn layer_floor(cands: &[(i32, i32, i32, i32)], feet: (i32, i32, i32)) -> i32 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    let mode = *MODE.get_or_init(|| {
        std::env::var("MANHATTAN_LAYERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2)
    });
    let high = cands
        .iter()
        .filter(|c| (c.0 - feet.0).abs() <= 16 && (c.2 - feet.2).abs() <= 16)
        .map(|c| c.1)
        .max();
    match (mode, high) {
        (1, Some(h)) => (h - 2).min(feet.1),
        (2, Some(h)) => h - 2,
        _ => i32::MIN,
    }
}

/// The best of the candidates, whether it is in reach, and whether `stick` was among them.
#[allow(clippy::too_many_arguments)]
pub(super) fn pick_from_candidates(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    cands: &[(i32, i32, i32, i32)],
    _pose: &Pose,
    stick: Option<(i32, i32, i32)>,
    px: f64,
    py: f64,
    pz: f64,
    feet: (i32, i32, i32),
    held_ok: &dyn Fn(u32) -> bool,
    layers: bool,
) -> Option<((i32, i32, i32), bool, bool)> {
    // blocks for the tool in the hand first: the server applies another one only a tick later, and in mixed ground the
    // bot changed between pickaxe and shovel at every other block (4 times as slow as plain stone)
    let mut known: Vec<(u32, bool)> = Vec::new();
    let mut best_score = f64::MAX;
    let mut best_pos = None;
    let mut best_in_reach = false;
    let mut stick_ok = false;
    // the highest area block within 5 sideways: while one 3 or more above the feet remains, digging below
    // the feet sinks the bot into a pit with that rim out of reach above it (the 64-bot trench left bots
    // in pits under the surface layer, chasing it until the skip)
    let rim = cands
        .iter()
        .filter(|c| (c.0 - feet.0).abs() <= 5 && (c.2 - feet.2).abs() <= 5)
        .map(|c| c.1)
        .max();
    let rim_above = rim.is_some_and(|r| r >= feet.1 + 3);
    let layer = if layers {
        layer_floor(cands, feet)
    } else {
        i32::MIN
    };
    for &(x, y, z, b_y) in cands {
        let d2 = (f64::from(x) + 0.5 - px).powi(2)
            + (f64::from(y) + 0.5 - py).powi(2)
            + (f64::from(z) + 0.5 - pz).powi(2);
        // the block we stand on last: mined while pillaring under a target above, it was the
        // scaffold just placed, and the bot placed and mined it in a loop
        let feet_penalty = if x == feet.0 && z == feet.2 && y == feet.1 - 1 {
            1000.0
        } else if x == feet.0 && z == feet.2 && y <= feet.1 {
            25.0
        } else {
            0.0
        };
        let in_reach = dist_to_block(px, py, pz, x, y, z) <= dig_reach();
        let reach_bonus = if in_reach { -100.0 } else { 0.0 };
        let tool_penalty = match world.get_block(x, y, z) {
            Some(state) if in_reach => {
                let ok = known
                    .iter()
                    .find(|k| k.0 == state)
                    .map(|k| k.1)
                    .unwrap_or_else(|| {
                        known.push((state, held_ok(state)));
                        known[known.len() - 1].1
                    });
                if ok { 0.0 } else { 45.0 }
            }
            _ => 0.0,
        };
        if stick == Some((x, y, z)) {
            stick_ok = true;
        }
        // top-down: a block with an area block over it that is in reach leaves an overhang when
        // mined first, which ends out of reach; take the one on top first. (A tower taller than
        // reach is mined from below.)
        let covered = world.is_solid(x, y + 1, z)
            && dist_to_block(px, py, pz, x, y + 1, z) <= dig_reach() - 0.1
            && in_any_box(boxes, x, y + 1, z)
            && !in_any_box(excluded, x, y + 1, z);
        let cover_penalty = if covered { 200.0 } else { 0.0 };
        let sink_penalty = if y < layer {
            600.0
        } else if rim_above && y < feet.1 {
            150.0
        } else {
            0.0
        };
        let score = d2 + feet_penalty + reach_bonus + tool_penalty + cover_penalty + sink_penalty
            - f64::from(y - b_y) * 3.5;
        if score < best_score - 1e-6
            || ((score - best_score).abs() <= 1e-6 && Some((x, y, z)) < best_pos)
        {
            best_score = score;
            best_pos = Some((x, y, z));
            best_in_reach = in_reach;
        }
    }
    // Out of reach, the best one changes as the bot moves: keep the one being chased (a new path every
    // tick is no walking at all) unless one in reach turns up
    best_pos.map(|p| (p, best_in_reach, stick_ok))
}

/// A walk to the nearest cell from which one of `cands` is in reach (eye within 4.3 of the block), or None.
/// The clear's pick goes for the best block and the walk planner for that one block; in a half-dug pit the
/// best block is mostly on a rim no walk leads to, and the bot stood 5-20 s in the stall fallbacks for
/// each one (4-bot trench: 97% of the samples had the target out of reach).
/// With `pillar` > 0 a cell also counts when a pillar of up to that many blocks there (headroom clear)
/// lifts the eye into reach of one: the chase pillars from there (a rim 5-6 off and 2-4 up, beside a pit,
/// had no cell in reach and the bot spent the stall fallbacks on it).
pub(super) fn find_reach_spot_path(
    world: &World,
    start: (i32, i32, i32),
    cands: &[(i32, i32, i32, i32)],
    max_nodes: usize,
    pillar: i32,
) -> Option<(Vec<(i32, i32, i32)>, (i32, i32, i32))> {
    let _t = crate::prof::REACH.time();
    let all: crate::fasthash::FxHashSet<(i32, i32, i32)> =
        cands.iter().map(|c| (c.0, c.1, c.2)).collect();
    // a block with a candidate on top is taken after that one (the pick's top-down rule): not a goal
    let set: crate::fasthash::FxHashSet<(i32, i32, i32)> = all
        .iter()
        .copied()
        .filter(|c| !all.contains(&(c.0, c.1 + 1, c.2)))
        .collect();
    if set.is_empty() {
        return None;
    }
    let mut offs: Vec<(i32, i32, i32)> = Vec::new();
    for dy in -4..=6 {
        for dz in -5..=5 {
            for dx in -5..=5 {
                if dist_to_block(0.5, 1.62, 0.5, dx, dy, dz) <= 4.3 {
                    offs.push((dx, dy, dz));
                }
            }
        }
    }
    // the cells whose eye reaches a candidate, built once: the goal test is a few lookups per node (testing
    // every offset at every node made one search ~60 ms, 45 s of path time a minute with 16 bots)
    // eye cell -> the highest candidate it reaches (the pick's top-down order)
    let mut reach: crate::fasthash::FxHashMap<(i32, i32, i32), (i32, i32, i32)> =
        crate::fasthash::FxHashMap::default();
    for c in &set {
        for &(dx, dy, dz) in &offs {
            // not the block under the feet: mined, the bot drops and the spot is gone
            if dx == 0 && dz == 0 && dy == -1 {
                continue;
            }
            let e = reach.entry((c.0 - dx, c.1 - dy, c.2 - dz)).or_insert(*c);
            if (c.1, *c) > (e.1, *e) {
                *e = *c;
            }
        }
    }
    let goal_k = |x: i32, y: i32, z: i32| -> Option<i32> {
        if reach.contains_key(&(x, y, z)) {
            return Some(0);
        }
        (1..=pillar).find(|&k| {
            reach.contains_key(&(x, y + k, z))
                // headroom for the pillar: k blocks under the feet, the player's two cells over them
                && (1..=k + 1).all(|j| !world.is_solid(x, y + j, z))
                && !world.is_fluid(x, y, z)
                && !world.is_fluid(x, y + k, z)
        })
    };
    let goal = |x: i32, y: i32, z: i32| goal_k(x, y, z).is_some();
    let p = movement::find_path(world, start, goal, |_, _, _| 0, max_nodes)?;
    let end = p.last().copied().unwrap_or(start);
    let k = goal_k(end.0, end.1, end.2)?;
    let cand = *reach.get(&(end.0, end.1 + k, end.2))?;
    Some((p, cand))
}

/// Lava within 4 blocks beside or over the boxes: it may yet run into them.
pub(super) fn lava_near(world: &World, boxes: &[Box3]) -> bool {
    boxes.iter().any(|b| {
        (b.y..=b.top + 2).any(|y| {
            (b.z - 4..=b.south + 4).any(|z| (b.x - 4..=b.east + 4).any(|x| world.is_lava(x, y, z)))
        })
    })
}

pub(super) fn pick_seal_plug_cell(
    world: &World,
    boxes: &[Box3],
    excluded: &[Box3],
    attempted: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let pz = pose.xyz[2];
    let mut best_d2 = f64::MAX;
    let mut best = None;

    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if in_any_box(excluded, x, y, z) {
                        continue;
                    }
                    if world.is_fluid(x, y, z)
                        && !attempted.contains(&(x, y, z))
                        && world.find_place_support(x, y, z).is_some()
                    {
                        let d2 =
                            (f64::from(x) + 0.5 - px).powi(2) + (f64::from(z) + 0.5 - pz).powi(2);
                        if d2 < best_d2 {
                            best_d2 = d2;
                            best = Some((x, y, z));
                        }
                    }
                    if world.is_solid(x, y, z) {
                        for fcell in world.adjacent_fluid_cells(x, y, z) {
                            if !attempted.contains(&fcell)
                                && world
                                    .find_place_support(fcell.0, fcell.1, fcell.2)
                                    .is_some()
                            {
                                let d2 = (f64::from(fcell.0) + 0.5 - px).powi(2)
                                    + (f64::from(fcell.2) + 0.5 - pz).powi(2);
                                if d2 < best_d2 {
                                    best_d2 = d2;
                                    best = Some(fcell);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    best
}

/// The fluid cell to fill next while clearing: a fluid cell in the boxes, or one beside a box cell (fluid
/// outside that would run into the cleared area). Sources first, then the nearest; the one being
/// chased is kept while it is still fluid.
pub(super) fn pick_lease_plug_cell(
    world: &World,
    boxes: &[Box3],
    given_up: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
    near_only: bool,
    upstream: bool,
) -> Option<(i32, i32, i32)> {
    let eye = [pose.xyz[0], pose.xyz[1] + 1.62, pose.xyz[2]];
    // (as near as a planned way ends, which is up to the support: measured to the cell and only for the best one, a bot on
    // its pillar beside the lake had nothing to close, dug the pillar as part of the section and began again)
    let held = |c: (i32, i32, i32)| {
        world
            .find_place_support(c.0, c.1, c.2)
            .is_some_and(|(s, _)| {
                !near_only || dist_to_block(eye[0], eye[1], eye[2], s.0, s.1, s.2) <= 4.3
            })
    };
    if let Some(c) = stick {
        if world.leaks(c.0, c.1, c.2) && !given_up.contains(&c) && held(c) {
            return Some(c);
        }
    }
    let (px, py, pz) = (pose.xyz[0], pose.xyz[1], pose.xyz[2]);
    let mut best: Option<(f64, (i32, i32, i32))> = None;
    let mut running: Vec<(i32, i32, i32)> = Vec::new();
    let mut consider = |c: (i32, i32, i32)| {
        if !near_only && world.is_fluid(c.0, c.1, c.2) && !world.is_fluid_source(c.0, c.1, c.2) {
            running.push(c);
        }
        if given_up.contains(&c) || !world.leaks(c.0, c.1, c.2) || !held(c) {
            return;
        }
        let d2 = (f64::from(c.0) + 0.5 - px).powi(2)
            + (f64::from(c.1) + 0.5 - py).powi(2)
            + (f64::from(c.2) + 0.5 - pz).powi(2);
        // the sources first, wherever they are, then the water that falls from one, from the ground up to it: running
        // water comes back as long as its source is there (one bot plugged 300 cells of it again and again for four
        // minutes, 41 sources a few blocks over it)
        let source = world.is_fluid_source(c.0, c.1, c.2);
        let under_source = || {
            (1..=16)
                .take_while(|k| world.is_fluid(c.0, c.1 + k, c.2))
                .any(|k| world.is_fluid_source(c.0, c.1 + k, c.2))
        };
        let score = d2
            - match (near_only, source) {
                (true, true) => 20.0,
                (false, true) => 2e6,
                (false, false) if under_source() => 1e6,
                _ => 0.0,
            };
        if best.is_none_or(|b| score < b.0 || (score == b.0 && c < b.1)) {
            best = Some((score, c));
        }
    };
    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    let Some(state) = world.get_block(x, y, z) else {
                        continue;
                    };
                    if registry::block_info(state).is_fluid() && !world.runs_in_tunnel(x, y, z) {
                        consider((x, y, z));
                    }
                    // fluid outside the boxes beside this cell
                    let edge = x == b.x
                        || x == b.east
                        || y == b.y
                        || y == b.top
                        || z == b.z
                        || z == b.south;
                    if edge {
                        for c in world.adjacent_fluid_cells(x, y, z) {
                            if !in_any_box(boxes, c.0, c.1, c.2) {
                                consider(c);
                            }
                        }
                    }
                }
            }
        }
    }
    let at_source = best.is_some_and(|(_, c)| world.is_fluid_source(c.0, c.1, c.2));
    if upstream && !near_only && !at_source {
        if let Some(c) = source_upstream(world, boxes, given_up, pose, running) {
            return Some(c);
        }
    }
    best.map(|b| b.1)
}

/// Whether the only fluid at the sides and the top of a block beside the bot is the water in the bot's own two cells.
/// Never a block of the floor: that would let the water down.
pub(super) fn only_own_water(world: &World, me: (i32, i32, i32), b: (i32, i32, i32)) -> bool {
    let own = |c: (i32, i32, i32)| (c.0, c.2) == (me.0, me.2) && (0..=1).contains(&(c.1 - me.1));
    b.1 >= me.1
        && [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, 1), (0, 0, -1)]
            .into_iter()
            .map(|(dx, dy, dz)| (b.0 + dx, b.1 + dy, b.2 + dz))
            .filter(|c| world.is_fluid(c.0, c.1, c.2))
            .all(|c| own(c) && world.is_water(c.0, c.1, c.2))
}

/// The gravel or sand the bot stands in: over its eyes first, then at its feet.
pub(super) fn buried_in(world: &World, at: [f64; 3]) -> Option<(i32, i32, i32)> {
    let (x, z) = (at[0].floor() as i32, at[2].floor() as i32);
    [at[1] + 1.62, at[1]]
        .into_iter()
        .map(|y| (x, y.floor() as i32, z))
        .find(|c| world.is_solid(c.0, c.1, c.2) && world.is_falling(c.0, c.1, c.2))
}

/// What is in the way of a step up onto the block at `feet`, beside `here`: there, over there, or over its own head.
pub(super) fn step_up_shut(
    world: &World,
    here: (i32, i32, i32),
    feet: (i32, i32, i32),
) -> Option<(i32, i32, i32)> {
    if !world.is_solid(feet.0, feet.1, feet.2) {
        return None;
    }
    [
        (feet.0, feet.1 + 1, feet.2),
        (feet.0, feet.1 + 2, feet.2),
        (here.0, here.1 + 2, here.2),
    ]
    .into_iter()
    .find(|c| world.is_solid(c.0, c.1, c.2))
}

/// Whether a walk leads to one of these cells.
pub(super) fn way_to_any(
    world: &World,
    start: (i32, i32, i32),
    cells: &HashSet<(i32, i32, i32)>,
) -> bool {
    movement::find_path(
        world,
        start,
        |x, y, z| cells.contains(&(x, y, z)),
        |_, _, _| 0,
        8000,
    )
    .is_some_and(|p| cells.contains(p.last().unwrap_or(&start)))
}

/// The way out of the water to the nearest dry cell with ground under it, within 4 blocks of the boxes.
pub(super) fn shore_path(
    world: &World,
    boxes: &[Box3],
    start: (i32, i32, i32),
) -> Option<Vec<(i32, i32, i32)>> {
    let dry = |x: i32, y: i32, z: i32| {
        near_boxes(boxes, (x, y, z), 4)
            && world.is_solid(x, y - 1, z)
            && !world.is_fluid(x, y, z)
            && !world.is_fluid(x, y + 1, z)
    };
    movement::find_path(world, start, dry, |_, _, _| 0, 800).filter(|p| !p.is_empty())
}

/// Within so many blocks of the boxes, beside or over them.
pub(super) fn near_boxes(boxes: &[Box3], c: (i32, i32, i32), r: i32) -> bool {
    boxes.iter().any(|b| {
        (b.x - r..=b.east + r).contains(&c.0)
            && (b.y - 1..=b.top + r).contains(&c.1)
            && (b.z - r..=b.south + r).contains(&c.2)
    })
}

/// The nearest source that feeds the running fluid of a section, looked for upstream (sideways and up) as far as 8
/// blocks outside the boxes. Only sources that run out are found, never the inside of a lake,
/// none on kept land or in the area of another job, and none at all where more than 40 run in (a sea, a river). Without it a pool two
/// blocks beside the job ran back in for good, and two bots plugged the floor of the pit over and over for 5 minutes.
pub(super) fn source_upstream(
    world: &World,
    boxes: &[Box3],
    given_up: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    mut open: Vec<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let near = |c, r| near_boxes(boxes, c, r);
    let mut leaks = 0;
    // two of them out of reach for a minute each: enough, plug what runs in
    let missed = given_up
        .iter()
        .filter(|&&c| !near(c, 1) && world.is_fluid_source(c.0, c.1, c.2))
        .count();
    if open.is_empty() || missed >= 2 {
        return None;
    }
    let mut seen: HashSet<(i32, i32, i32)> = open.iter().copied().collect();
    let mut best: Option<(f64, (i32, i32, i32))> = None;
    while let Some((x, y, z)) = open.pop() {
        for c in [
            (x, y + 1, z),
            (x + 1, y, z),
            (x - 1, y, z),
            (x, y, z + 1),
            (x, y, z - 1),
        ] {
            if !world.is_fluid(c.0, c.1, c.2) || !near(c, UPSTREAM) || !seen.insert(c) {
                continue;
            }
            if !world.is_fluid_source(c.0, c.1, c.2) {
                if seen.len() < 4000 {
                    open.push(c);
                }
                continue;
            }
            leaks += 1;
            if leaks > 40 {
                return None;
            }
            if world.foreign.iter().any(|b| b.covers(c.0, c.1, c.2)) {
                continue;
            }
            if given_up.contains(&c)
                || world.is_protected(c.0, c.1, c.2)
                || world.find_place_support(c.0, c.1, c.2).is_none()
            {
                continue;
            }
            let d2 = (f64::from(c.0) + 0.5 - pose.xyz[0]).powi(2)
                + (f64::from(c.1) + 0.5 - pose.xyz[1]).powi(2)
                + (f64::from(c.2) + 0.5 - pose.xyz[2]).powi(2);
            if best.is_none_or(|b| d2 < b.0 || (d2 == b.0 && c < b.1)) {
                best = Some((d2, c));
            }
        }
    }
    best.map(|b| b.1)
}

pub(super) fn pick_fill_fluid_cell(
    world: &World,
    boxes: &[Box3],
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let pz = pose.xyz[2];
    let eye = [pose.xyz[0], pose.xyz[1] + 1.62, pose.xyz[2]];
    let mut best_score = f64::MAX;
    let mut best = None;
    let mut best_in_reach = false;
    let mut stick_ok = false;

    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if !world.is_fluid(x, y, z) {
                        continue;
                    }
                    let Some((sup, _)) = world.find_place_support(x, y, z) else {
                        continue;
                    };
                    if stick == Some((x, y, z)) {
                        stick_ok = true;
                    }
                    let in_reach =
                        dist_to_block(eye[0], eye[1], eye[2], sup.0, sup.1, sup.2) <= dig_reach();
                    let d2 = (f64::from(x) + 0.5 - px).powi(2) + (f64::from(z) + 0.5 - pz).powi(2);
                    let src_bonus = if world.is_fluid_source(x, y, z) {
                        -20.0
                    } else {
                        0.0
                    };
                    let score = d2 + src_bonus + f64::from(y - b.y) * 4.0;
                    if score < best_score {
                        best_score = score;
                        best = Some((x, y, z));
                        best_in_reach = in_reach;
                    }
                }
            }
        }
    }
    // the best one changes as the bot moves: keep walking to the one chosen unless one can be placed now
    if stick_ok && !best_in_reach {
        return stick;
    }
    best
}

pub(super) fn pick_mine_target(
    world: &World,
    boxes: &[Box3],
    names: &[String],
    skipped: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let wanted: Vec<&str> = names
        .iter()
        .map(|s| s.strip_prefix("minecraft:").unwrap_or(s.as_str()))
        .collect();

    // The target being walked to stays the target: with the nearest one picked anew at every step, a step toward one
    // made another the nearest, whose way led back, and a bot went to and fro until the job's time ran out (mine_ore).
    let stick = stick.filter(|&(x, y, z)| {
        !skipped.contains(&(x, y, z))
            && !world.is_kept(x, y, z)
            && is_exposed(world, x, y, z)
            && boxes.iter().any(|b| {
                (b.x..=b.east).contains(&x)
                    && (b.y..=b.top).contains(&y)
                    && (b.z..=b.south).contains(&z)
            })
    });
    if let Some((x, y, z)) = stick {
        if world
            .block_name(x, y, z)
            .is_some_and(|n| wanted.contains(&n))
        {
            return stick;
        }
    }

    let mut best_direct_score = f64::MAX;
    let mut best_direct = None;
    let mut hidden_targets = Vec::new();

    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if skipped.contains(&(x, y, z)) {
                        continue;
                    }
                    let Some(name) = world.block_name(x, y, z) else {
                        continue;
                    };
                    if wanted.contains(&name) && !world.is_kept(x, y, z) {
                        let d2 = (f64::from(x) + 0.5 - px).powi(2)
                            + (f64::from(y) + 0.5 - py).powi(2)
                            + (f64::from(z) + 0.5 - pz).powi(2);
                        if is_exposed(world, x, y, z)
                            || registry::find_block_by_name(name).is_some_and(|bi| bi.is_passable())
                        {
                            if d2 < best_direct_score {
                                best_direct_score = d2;
                                best_direct = Some((x, y, z));
                            }
                        } else {
                            hidden_targets.push((x, y, z));
                        }
                    }
                }
            }
        }
    }
    if best_direct.is_some() {
        return best_direct;
    }

    if let Some(&(ox, oy, oz)) = hidden_targets.first() {
        if let Some((x, y, z)) = stick {
            if world.is_solid(x, y, z)
                && !world.is_unbreakable(x, y, z)
                && !world.touches_fluid(x, y, z)
            {
                return stick;
            }
        }
        let mut best_blocker_score = f64::MAX;
        let mut best_blocker = None;
        for b in boxes {
            for y in b.y..=b.top {
                for z in b.z..=b.south {
                    for x in b.x..=b.east {
                        if skipped.contains(&(x, y, z)) || !world.is_solid(x, y, z) {
                            continue;
                        }
                        if world.is_unbreakable(x, y, z) || world.touches_fluid(x, y, z) {
                            continue;
                        }
                        if !is_exposed(world, x, y, z) {
                            continue;
                        }
                        let ore_d2 = (x - ox).pow(2) + (y - oy).pow(2) + (z - oz).pow(2);
                        let p_d2 =
                            (f64::from(x) + 0.5 - px).powi(2) + (f64::from(z) + 0.5 - pz).powi(2);
                        let score = f64::from(ore_d2) * 4.0 + p_d2;
                        if score < best_blocker_score {
                            best_blocker_score = score;
                            best_blocker = Some((x, y, z));
                        }
                    }
                }
            }
        }
        return best_blocker;
    }
    None
}

pub(super) fn pick_tree_log_target(
    world: &World,
    boxes: &[Box3],
    skipped: &HashSet<(i32, i32, i32)>,
    pose: &Pose,
    stick: Option<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let mut best_score = f64::MAX;
    let mut best = None;
    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if skipped.contains(&(x, y, z)) {
                        continue;
                    }
                    let Some(name) = world.block_name(x, y, z) else {
                        continue;
                    };
                    if (!name.ends_with("_log") && !name.ends_with("_wood"))
                        || world.is_kept(x, y, z)
                    {
                        continue;
                    }
                    let d2 = (f64::from(x) + 0.5 - px).powi(2)
                        + (f64::from(y) + 0.5 - py).powi(2)
                        + (f64::from(z) + 0.5 - pz).powi(2);
                    // the log the bot is on its way to stays the target until one is in reach: two trees about
                    // as far off took turns with every step, and the bot walked between them for 14 minutes
                    let reach_bonus = if d2 <= 4.1 * 4.1 {
                        -2000.0
                    } else if stick == Some((x, y, z)) {
                        -1000.0
                    } else {
                        0.0
                    };
                    let score = d2 + reach_bonus + f64::from(y - b.y) * 3.0;
                    if score < best_score {
                        best_score = score;
                        best = Some((x, y, z));
                    }
                }
            }
        }
    }
    best
}

/// The cells to step back over from a group of mobs: up to three in a line on the level, to where the nearest of
/// them is farthest. None in a corner.
pub(super) fn way_back(
    world: &World,
    pose: &Pose,
    mobs: &[TrackedEntity],
) -> Option<Vec<(i32, i32, i32)>> {
    let f = pose.block_pos();
    let gap = |x: f64, z: f64| {
        mobs.iter()
            .map(|m| (m.xyz[0] - x).hypot(m.xyz[2] - z))
            .fold(f64::MAX, f64::min)
    };
    let mut best = (gap(pose.xyz[0], pose.xyz[2]) + 0.5, None);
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
        let mut way = Vec::new();
        for k in 1..=3 {
            let c = (f.0 + dx * k, f.1, f.2 + dz * k);
            let open = |x: i32, z: i32| {
                movement::is_open_for_body(world, x, f.1, z)
                    && movement::is_open_for_body(world, x, f.1 + 1, z)
            };
            if !world.is_solid(c.0, c.1 - 1, c.2)
                || !open(c.0, c.2)
                || !open(c.0 - dx, c.2)
                || !open(c.0, c.2 - dz)
            {
                break;
            }
            let (x, z) = (f64::from(c.0) + 0.5, f64::from(c.2) + 0.5);
            // not past a mob
            if gap(x, z) < 1.4 {
                break;
            }
            way.push(c);
            if gap(x, z) > best.0 {
                best = (gap(x, z), Some(way.clone()));
            }
        }
    }
    best.1
}

/// Whether a block the bot placed during a build has to go: solid, and not the block the plan has in that cell.
pub(super) fn not_as_planned(world: &World, blocks: &[SchemCell], pos: (i32, i32, i32)) -> bool {
    if !world.is_solid(pos.0, pos.1, pos.2) {
        return false;
    }
    let got = world
        .get_block(pos.0, pos.1, pos.2)
        .map(|s| registry::block_info(s).name);
    blocks
        .iter()
        .find(|c| (c.x, c.y, c.z) == pos)
        .is_none_or(|c| got != Some(c.block.strip_prefix("minecraft:").unwrap_or(&c.block)))
}

pub(super) fn pick_schem_fix_target(
    world: &World,
    blocks: &[SchemCell],
    pose: &Pose,
) -> Option<(i32, i32, i32)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let mut best_score = f64::MAX;
    let mut best = None;
    for c in blocks {
        let Some(state) = world.get_block(c.x, c.y, c.z) else {
            continue;
        };
        let info = registry::block_info(state);
        if info.is_air() || info.is_fluid() || info.is_unbreakable() {
            continue;
        }
        let target_name = c.block.strip_prefix("minecraft:").unwrap_or(&c.block);
        if info.name == target_name {
            continue;
        }
        let d2 = (f64::from(c.x) + 0.5 - px).powi(2)
            + (f64::from(c.y) + 0.5 - py).powi(2)
            + (f64::from(c.z) + 0.5 - pz).powi(2);
        let score = f64::from(c.y) * 50.0 + d2;
        if score < best_score {
            best_score = score;
            best = Some((c.x, c.y, c.z));
        }
    }
    best
}

pub(super) fn pick_schem_place_target<'a>(
    world: &World,
    blocks: &'a [SchemCell],
    inv: &Inventory,
    pose: &Pose,
    fix_mode: bool,
) -> Option<(&'a SchemCell, bool)> {
    let px = pose.xyz[0];
    let py = pose.xyz[1] + 1.62;
    let pz = pose.xyz[2];
    let feet = pose.block_pos();
    let mut best_sup_score = f64::MAX;
    let mut best_sup: Option<&SchemCell> = None;
    let mut best_unsup_score = f64::MAX;
    let mut best_unsup: Option<&SchemCell> = None;

    for c in blocks {
        let Some(state) = world.get_block(c.x, c.y, c.z) else {
            continue;
        };
        let info = registry::block_info(state);
        let target_name = c.block.strip_prefix("minecraft:").unwrap_or(&c.block);
        if info.name == target_name {
            continue;
        }
        if !info.is_air() && !info.is_passable() && !info.is_fluid() {
            if !fix_mode {
                continue;
            }
            continue;
        }
        if inv.find_exact_placeable_block(target_name).is_none() {
            continue;
        }
        let d2 = (f64::from(c.x) + 0.5 - px).powi(2)
            + (f64::from(c.y) + 0.5 - py).powi(2)
            + (f64::from(c.z) + 0.5 - pz).powi(2);
        let overlap_pen = if c.x == feet.0 && c.z == feet.2 && (c.y == feet.1 || c.y == feet.1 + 1)
        {
            8.0
        } else {
            0.0
        };
        let reach_bonus = if d2 <= 4.1 * 4.1 { -20.0 } else { 0.0 };
        let score = f64::from(c.y) * 100.0 + d2 + overlap_pen + reach_bonus;
        if world.find_place_support(c.x, c.y, c.z).is_some() {
            if score < best_sup_score {
                best_sup_score = score;
                best_sup = Some(c);
            }
        } else if score < best_unsup_score {
            best_unsup_score = score;
            best_unsup = Some(c);
        }
    }

    if let Some(c) = best_sup {
        Some((c, true))
    } else {
        best_unsup.map(|c| (c, false))
    }
}

pub(super) fn pick_schem_scaffold_cell(
    world: &World,
    target: (i32, i32, i32),
    schem_set: &HashSet<(i32, i32, i32)>,
) -> Option<(i32, i32, i32)> {
    let candidates = [
        (target.0, target.1 - 1, target.2),
        (target.0 + 1, target.1, target.2),
        (target.0 - 1, target.1, target.2),
        (target.0, target.1, target.2 + 1),
        (target.0, target.1, target.2 - 1),
    ];
    for c in candidates {
        if !schem_set.contains(&c)
            && !world.is_solid(c.0, c.1, c.2)
            && world.find_place_support(c.0, c.1, c.2).is_some()
        {
            return Some(c);
        }
    }
    None
}
