//! The lease jobs that are not digging: `FILL_WATER`, `DRAIN`, `FLOOD`, `SCHEM_BUILD`, `DUMP` and `RESTOCK`.
//!
//! A job reports DONE only when the world shows it done. What it could not do (no blocks, no way there, a click the
//! server refuses) goes into a DEFERRED report with the reason, and work no worker can do is FAILED at once.

use super::*;
use crate::schem;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

type Pos = (i32, i32, i32);

/// 5 minutes without a block placed, dug or poured: the section goes back.
const QUIET_TICKS: u64 = 6000;
/// Clicks at one cell before it is given up.
const MAX_TRIES: u32 = 6;
/// Without a hole of air less in a fill, or a block of its own less to take down, the rest stays.
const AIR_TICKS: u64 = 600;
const TEAR_TICKS: u64 = 400;
/// On its way to a hole, along a way it had to dig, a bot has longer: it finds that way only after the short ones failed.
const WAY_TICKS: u64 = 3000;
const FEW_HOLES: usize = 8;
/// From the eye to the cell with a mob to hit (the server allows 3 to the mob).
pub(super) const HIT_REACH: f64 = 2.4;

/// What a job lease keeps between ticks.
#[derive(Default)]
pub(super) struct JobState {
    /// Set when the work cannot be done by any worker: reported FAILED.
    refuse: Option<String>,
    placement: Option<String>,
    schem_mode: String,
    /// The task's whole area (`boxes` is only the section).
    area: Vec<Box3>,
    /// Cells given up, and why.
    skipped: HashMap<Pos, &'static str>,
    /// Cells left alone until a tick (the bot stood in the way).
    later: HashMap<Pos, u64>,
    tries: HashMap<Pos, u32>,
    /// A base trip was started and its result is not looked at yet.
    fetching: bool,
    /// Items the base had none of.
    unavailable: HashSet<String>,
    /// Cells left at the last count: fewer is progress.
    left: Option<usize>,
    /// Nothing left to do since this tick (fluids still move).
    calm_since: Option<u64>,
    wait_until: u64,
    /// The cell last clicked, the click's sequence number and when.
    clicked: Option<(Pos, i32, u64)>,
    /// Schematic cells this bot placed: a wrong one is dug out again in any mode.
    placed: HashSet<Pos>,
    /// The section's cells of the schematic, bottom up.
    cells: Option<Arc<Vec<(Pos, u32)>>>,
    /// How often each cell waited for another bot to get out of it.
    waited: HashMap<Pos, u32>,
    /// Where the bot was last tick, about to use a bucket, and since when it waits to stand still.
    steady: Option<([f64; 3], u64)>,
    /// The column job_walk last saw the bot in, and since when.
    walk_at: Option<(i32, i32, u64)>,
    /// Pillaring to see this cell since the tick.
    climb: Option<(Pos, u64)>,
    /// The build is done and the bot is on its way out of it since the tick.
    leaving: Option<u64>,
    /// The cells given up got their second chance.
    retried: bool,
    /// The cell of water under rock the bot is digging its way to.
    shaft: Option<Pos>,
    /// The fluids a `FILL_WATER` turns into blocks: water unless the task says which. None: every fluid (`DRAIN`).
    fluids: Option<Vec<String>>,
    /// Cells there was no way to on foot: one is built, once.
    hung: HashSet<Pos>,
    /// The fill cell it walks or swims to, with no dry way there, and where it stood when that got it no closer.
    on_foot: Option<Pos>,
    /// The cell with a mob in it the bot is on its way to, and since when.
    mob_at: Option<(Pos, u64)>,
    stuck_at: Option<Pos>,
    /// How many of its own blocks stood, or how many holes of air were open, when that last got fewer, and the tick.
    fewer: std::collections::HashMap<&'static str, (usize, u64)>,
    /// The fluid cells a `FILL_WATER` found: one that is air later on is a hole, not done.
    was: Option<HashSet<Pos>>,
    /// Those water only ran through.
    ran: HashSet<Pos>,
    /// The cell worked at last and what came of it, for the log.
    said: String,
    /// All that is dug while only open water is filled: its cells (`no_ground`). None: there is other fluid too.
    diggable: Option<HashSet<Pos>>,
    /// The task's `caves`: water under rock is filled too where the area holds open water.
    with_caves: bool,
    /// Water under rock that stays. None: it is filled like any other.
    caves: Option<HashSet<Pos>>,
    /// The sea's surface here: water under a cliff that comes up to it is no cave.
    pub(super) level: Option<i32>,
    /// The open water of a fill (`fill.rs`).
    sea: Option<Box<fill::Sea>>,
    /// Cells of neighbours this bot dug open since the last tick of the fill: they join the sea.
    reopened: Vec<Pos>,
}

/// A way the bot digs and builds for itself (`dry_way`), to water under rock and out into the open again.
#[derive(Debug, Default)]
pub(super) struct DryWay {
    /// The block a waiting bot stands on in the air, with one placed under it: dug next (`step_off_island`).
    off: Option<Pos>,
    /// The last search for a way to work found none.
    none: bool,
    /// The block under which one is placed, and how many ticks it has been tried.
    lower: Option<(Pos, u32)>,
    /// Where it may dig: the area of its last fill.
    area: Vec<Box3>,
    /// Blocks that would not break.
    shut: HashSet<Pos>,
    cells: std::collections::VecDeque<Pos>,
    /// When it last got a cell further, and how often it had to be planned anew.
    tick: u64,
    tries: u32,
    /// On the way out (`step_way_out`), and when to look next whether there is need of one.
    out: bool,
    look: u64,
    /// Straight up through what is wet, with no dry way out, until that tick.
    up: u64,
    /// What clear work is on its way to (`step_work_way`).
    work: Option<Pos>,
}

impl DryWay {
    pub(super) fn on_the_way(&self) -> bool {
        self.work.is_some() && !self.cells.is_empty()
    }

    /// In the area the job digs.
    pub(super) fn in_area(&self, c: Pos) -> bool {
        in_any_box(&self.area, c.0, c.1, c.2)
    }

    /// On its way out into the open.
    pub(super) fn leaving(&self) -> bool {
        self.out
    }
}

impl JobState {
    pub(super) fn new(
        refuse: Option<String>,
        placement: Option<String>,
        schem_mode: &str,
        area: Vec<Box3>,
    ) -> Self {
        Self {
            refuse,
            placement,
            schem_mode: schem_mode.to_ascii_lowercase(),
            area,
            ..Self::default()
        }
    }

    pub(super) fn with_fluids(mut self, kind: &str, param: Option<&serde_json::Value>) -> Self {
        if kind == "FILL_WATER" {
            self.fluids = Some(asked_fluids(param));
        }
        self
    }

    pub(super) fn with_caves(mut self, param: Option<&serde_json::Value>) -> Self {
        self.with_caves = param.and_then(serde_json::Value::as_bool).unwrap_or(false);
        self
    }

    /// Water in a cave under a sea that is filled: it stays, and so does the rock over it.
    fn leaves(&self, world: &World, c: Pos) -> bool {
        self.caves.as_ref().is_some_and(|k| {
            k.contains(&c)
                || !self.sea.as_ref().is_some_and(|s| s.has(c))
                    && !self.was.as_ref().is_some_and(|w| w.contains(&c))
                    && self.in_cave(world, c)
        })
    }

    fn in_cave(&self, world: &World, c: Pos) -> bool {
        under_rock(world, c).is_some_and(|top| self.level.is_none_or(|l| top.1 < l))
    }

    /// In the area of the whole job, not only in this section.
    pub(super) fn in_job(&self, c: Pos) -> bool {
        in_any_box(&self.area, c.0, c.1, c.2)
    }

    fn fills(&self, name: &str) -> bool {
        self.fluids
            .as_ref()
            .is_none_or(|f| f.iter().any(|k| k == name))
    }
}

/// The task's `fluids`: a list of names, or one name.
fn asked_fluids(param: Option<&serde_json::Value>) -> Vec<String> {
    let name = |v: &serde_json::Value| {
        v.as_str()
            .map(|s| {
                s.trim()
                    .trim_start_matches("minecraft:")
                    .to_ascii_lowercase()
            })
            .filter(|s| !s.is_empty())
    };
    let out: Vec<String> = match param {
        Some(serde_json::Value::Array(a)) => a.iter().filter_map(name).collect(),
        Some(v) => name(v).into_iter().collect(),
        None => Vec::new(),
    };
    if out.is_empty() {
        vec!["water".into()]
    } else {
        out
    }
}

/// The fluid in a cell, by the name a task gives it (a plant in water is water).
fn fluid_name(world: &World, c: Pos) -> &'static str {
    match world.info(c.0, c.1, c.2) {
        Some(b) if b.is_lava() => "lava",
        Some(_) if world.is_water(c.0, c.1, c.2) => "water",
        Some(b) => b.name,
        None => "",
    }
}

/// What to do next about one cell of a schematic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellWork {
    Fine,
    Dig,
    Place,
    /// Another block stands there and the mode leaves it.
    Foreign,
    /// Not something a bot can place: a fluid, or a block without an item.
    CannotBuild,
}

fn grows_over(name: &str) -> bool {
    matches!(
        name,
        "short_grass"
            | "tall_grass"
            | "short_dry_grass"
            | "tall_dry_grass"
            | "fern"
            | "large_fern"
            | "dead_bush"
            | "vine"
            | "seagrass"
            | "tall_seagrass"
            | "fire"
            | "soul_fire"
            | "bush"
            | "leaf_litter"
            | "hanging_roots"
            | "crimson_roots"
            | "warped_roots"
            | "nether_sprouts"
    )
}

fn cell_work(world_state: u32, want: u32, mode: &str, ours: bool) -> CellWork {
    let (is, w) = (
        registry::block_info(world_state),
        registry::block_info(want),
    );
    if w.is_air() {
        return if mode == "exact" && !is.is_air() && !is.is_fluid() {
            CellWork::Dig
        } else {
            CellWork::Fine
        };
    }
    if schem::same(world_state, want) || schem::comes_along(want) {
        return CellWork::Fine;
    }
    if w.is_fluid() || schem::item_for(want).is_none() {
        return CellWork::CannotBuild;
    }
    if is.is_air() || is.is_fluid() || grows_over(is.name) || schem::unfinished(world_state, want) {
        return CellWork::Place;
    }
    if ours || is.is_passable() || matches!(mode, "fix" | "exact") {
        return CellWork::Dig;
    }
    CellWork::Foreign
}

/// The next fluid cell to put a block in: sources before flowing fluid, then the nearest; the one being walked to
/// stays unless another is in reach. Also how many fluid cells there are.
fn next_fluid(
    world: &World,
    boxes: &[Box3],
    pose: &Pose,
    stick: Option<Pos>,
    sources_only: bool,
    was: Option<&HashSet<Pos>>,
    counts: impl Fn(Pos) -> bool,
    usable: impl Fn(Pos) -> bool,
) -> (Option<Pos>, usize) {
    let eye = [pose.xyz[0], pose.xyz[1] + 1.62, pose.xyz[2]];
    let (mut left, mut stick_ok) = (0, false);
    let mut best: Option<(f64, Pos, bool)> = None;
    let low = boxes.iter().map(|b| b.y).min().unwrap_or(0);
    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    let hole =
                        was.is_some_and(|w| w.contains(&(x, y, z))) && !world.is_solid(x, y, z);
                    if !hole && !world.is_fluid(x, y, z) {
                        continue;
                    }
                    let source = world.is_fluid_source(x, y, z);
                    if sources_only && !source || !hole && !counts((x, y, z)) {
                        continue;
                    }
                    left += 1;
                    let c = (x, y, z);
                    if !usable(c) {
                        continue;
                    }
                    let Some((sup, _)) = world.find_place_support(x, y, z) else {
                        continue;
                    };
                    stick_ok |= stick == Some(c);
                    let near =
                        dist_to_block(eye[0], eye[1], eye[2], sup.0, sup.1, sup.2) <= dig_reach();
                    let score = (f64::from(x) + 0.5 - eye[0]).powi(2)
                        + (f64::from(z) + 0.5 - eye[2]).powi(2)
                        + f64::from(y - low) * 4.0
                        - if source { 20.0 } else { 0.0 };
                    if best.is_none_or(|b| score < b.0) {
                        best = Some((score, c, near));
                    }
                }
            }
        }
    }
    match best {
        Some((_, _, false)) if stick_ok => (stick, left),
        b => (b.map(|b| b.1), left),
    }
}

/// The top fluid cell of `c`'s column when there is a block anywhere over it, not only sky.
fn under_rock(world: &World, c: Pos) -> Option<Pos> {
    let mut y = c.1;
    while world.is_fluid(c.0, y + 1, c.2) {
        y += 1;
    }
    (y + 1..y + 160)
        .any(|k| world.is_solid(c.0, k, c.2))
        .then_some((c.0, y, c.2))
}

/// Coming down on `off`, one block at a time: on it, or on the one below it.
fn on_the_way_down(off: Option<Pos>, under: Pos) -> bool {
    off.is_some_and(|o| (o.0, o.2) == (under.0, under.2) && (0..=1).contains(&(o.1 - under.1)))
}

/// Rock on three sides or more, as at the bottom of a shaft.
pub(super) fn walled(world: &World, c: Pos) -> bool {
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .iter()
        .filter(|d| world.is_solid(c.0 + d.0, c.1, c.2 + d.1))
        .count()
        >= 3
}

/// What no way is dug through.
trait Shut {
    fn is_shut(&self, c: Pos) -> bool;
}

impl Shut for HashSet<Pos> {
    fn is_shut(&self, c: Pos) -> bool {
        self.contains(&c)
    }
}

/// (The ground too where open water is filled. The search did not know of that, and took one way after the other through it, 68
/// in three minutes, each given up at its first block. S1 End Portal)
impl Shut for WorkerState {
    fn is_shut(&self, c: Pos) -> bool {
        self.dry.shut.contains(&c) || self.no_ground(c)
    }
}

/// What it costs to have `c` open for the body: nothing when it is, a dig when it may be dug without letting fluid in.
fn open_cost(world: &World, area: &[Box3], shut: &impl Shut, c: Pos) -> Option<i32> {
    let b = world.info(c.0, c.1, c.2)?;
    if b.is_fluid() {
        return None;
    }
    if !b.is_solid() {
        return Some(0);
    }
    if !in_any_box(area, c.0, c.1, c.2)
        || b.is_unbreakable()
        || world.is_kept(c.0, c.1, c.2)
        || shut.is_shut(c)
    {
        return None;
    }
    if world.loosens_fluid(c, true) {
        return None;
    }
    // (sand over it comes down, and opens what is beside the sand)
    let mut y = c.1;
    loop {
        if world.touches_fluid_side_or_top(c.0, y, c.2) {
            return None;
        }
        if !world.is_falling(c.0, y + 1, c.2) {
            return Some(20 + 20 * (y - c.1));
        }
        y += 1;
    }
}

/// The cheapest way from `start` to a cell that is a `goal`, the head never under water: walking, digging inside the area
/// where no fluid is behind the block, and (`pillar`) building up, (`bridge`) or out over a gap on the level.
fn dry_way(
    world: &World,
    area: &[Box3],
    shut: &impl Shut,
    start: Pos,
    pillar: bool,
    bridge: bool,
    goal: impl Fn(Pos) -> bool,
    guess: impl Fn(Pos) -> i32,
) -> Option<Vec<Pos>> {
    let wet = |c: Pos| world.is_water(c.0, c.1, c.2);
    let up = |c: Pos, n: i32| (c.0, c.1 + n, c.2);
    // feet in water are fine: the bot swims at the top of it
    let feet = |c: Pos| {
        if wet(c) {
            Some(15)
        } else {
            open_cost(world, area, shut, c)
        }
    };
    let head = |c: Pos| open_cost(world, area, shut, c);
    // (nobody steps up on a fence: bots hovered beside one in a mineshaft until the server kicked them)
    let floor = |c: Pos| wet(c) || world.holds(c.0, c.1 - 1, c.2);
    let mut open =
        std::collections::BinaryHeap::from([std::cmp::Reverse((guess(start), 0, start))]);
    // cost, where from, and whether the bot puts the floor there itself
    let mut from: HashMap<Pos, (i32, Pos, bool), crate::fasthash::FxBuild> = HashMap::default();
    from.insert(start, (0, start, false));
    let mut looked = 0;
    while let Some(std::cmp::Reverse((_, g, c))) = open.pop() {
        // (the longer of two equal ways first: a pillar is followed to its top before the next one is begun)
        let g = -g;
        if g > from[&c].0 {
            continue;
        }
        if !wet(up(c, 1)) && goal(c) {
            let (mut way, mut at) = (Vec::new(), c);
            while at != start {
                way.push(at);
                at = from[&at].1;
            }
            way.reverse();
            return Some(way);
        }
        looked += 1;
        if looked > 60_000 {
            return None;
        }
        let mut next: Vec<(Pos, i32, bool)> = Vec::new();
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let n = (c.0 + dx, c.1, c.2 + dz);
            if let (Some(a), Some(b)) = (feet(n), head(up(n, 1))) {
                // on the level, or down over an edge (4 costs half a heart: over the wall of a lake into the pit behind it)
                let mut lands = false;
                for drop in 0..=4 {
                    let d = up(n, -drop);
                    if drop > 0 && !wet(d) && !world.is_passable(d.0, d.1, d.2) {
                        break;
                    }
                    if floor(d) {
                        next.push((d, 10 + a + b + if drop > 3 { 60 } else { 3 * drop }, false));
                        lands = true;
                        break;
                    }
                }
                // down a sheer wall: a block against it 2 or 1 lower, to step onto
                if pillar && !lands && a == 0 {
                    let air = |c: Pos| {
                        world
                            .info(c.0, c.1, c.2)
                            .is_some_and(|b| !b.is_solid() && !b.is_fluid())
                    };
                    let step = [2, 1].into_iter().find(|&d| {
                        (1..=d + 1).all(|k| air(up(n, -k)))
                            && world.find_place_support(n.0, n.1 - d - 1, n.2).is_some()
                    });
                    if let Some(d) = step.filter(|d| !world.loosens_fluid(up(n, -d - 1), false)) {
                        next.push((up(n, -d), 40 + b + 3 * d, true));
                    }
                }
                // out over the gap: a block against the one it stands on
                let under = up(n, -1);
                let on = world.is_solid(c.0, c.1 - 1, c.2) || from[&c].2;
                if bridge
                    && pillar
                    && on
                    && a == 0
                    && !wet(n)
                    && world
                        .info(under.0, under.1, under.2)
                        .is_some_and(|b| b.is_air())
                {
                    next.push((n, 40 + b, true));
                }
            }
            if let (Some(a), Some(b), Some(o)) = (feet(up(n, 1)), head(up(n, 2)), head(up(c, 2))) {
                if floor(up(n, 1)) {
                    next.push((up(n, 1), 18 + a + b + o, false));
                }
            }
        }
        if wet(c) {
            if wet(up(c, 1)) {
                next.push((up(c, 1), 10, false));
            }
        } else {
            if let Some(a) = open_cost(world, area, shut, up(c, -1)) {
                if let Some(d) = (1..=3).find(|&d| {
                    world.is_solid(c.0, c.1 - d - 1, c.2) || world.is_fluid(c.0, c.1 - d - 1, c.2)
                }) {
                    if world.holds(c.0, c.1 - d - 1, c.2) {
                        next.push((up(c, -d), 5 + a + 3 * d, false));
                    }
                }
            }
            // (on a pillar it has just built there is a floor too)
            if pillar && (floor(c) || from[&c].2) && !world.loosens_fluid(c, false) {
                if let Some(o) = head(up(c, 2)) {
                    next.push((up(c, 1), 30 + o, true));
                }
            }
        }
        for (n, cost, built) in next {
            let g = g + cost;
            if from.get(&n).is_none_or(|f| g < f.0) {
                from.insert(n, (g, c, built));
                open.push(std::cmp::Reverse((g + guess(n), -g, n)));
            }
        }
    }
    None
}

/// `dry_way` to where `sup` is in reach: a block is placed through rock, so water in a closed cave is filled from the
/// dry side.
fn way_to_water(
    world: &World,
    area: &[Box3],
    shut: &impl Shut,
    start: Pos,
    target: Pos,
    sup: Pos,
    reach: f64,
    pillar: bool,
    bridge: bool,
) -> Option<Vec<Pos>> {
    let dist = |c: Pos| {
        dist_to_block(
            f64::from(c.0) + 0.5,
            f64::from(c.1) + 1.62,
            f64::from(c.2) + 0.5,
            sup.0,
            sup.1,
            sup.2,
        )
    };
    let goal = |c: Pos| dist(c) <= reach && c != target && (c.0, c.1 + 1, c.2) != target;
    // (three times what walking costs, about what digging does: with less, 35 blocks down was beyond the search)
    dry_way(world, area, shut, start, pillar, bridge, goal, |c| {
        ((dist(c) - reach).max(0.0) * 30.0) as i32
    })
}

/// `dry_way` to firm, dry ground that has `sup` in reach.
fn way_to_work(
    world: &World,
    area: &[Box3],
    shut: &impl Shut,
    start: Pos,
    sup: Pos,
    pillar: bool,
) -> Option<Vec<Pos>> {
    let dist = |c: Pos| {
        dist_to_block(
            f64::from(c.0) + 0.5,
            f64::from(c.1) + 1.62,
            f64::from(c.2) + 0.5,
            sup.0,
            sup.1,
            sup.2,
        )
    };
    // (not from on top of it either: a bot that was to take down its pillar built it one higher each time, and fell 18)
    let goal = |c: Pos| {
        dist(c) <= 4.1
            && !world.is_water(c.0, c.1, c.2)
            && c != sup
            && (c.0, c.1 + 1, c.2) != sup
            && ((c.0, c.2) != (sup.0, sup.2) || c.1 < sup.1)
    };
    dry_way(world, area, shut, start, pillar, false, goal, |c| {
        ((dist(c) - 4.1).max(0.0) * 30.0) as i32
    })
}

/// Beside the area or over it, under the sky, and not in a hole one block wide. (Inside, the bottom of a pit the bots dug
/// is under the sky too, and nobody walks out of it.)
fn in_the_open(world: &World, area: &[Box3], c: Pos) -> bool {
    !area
        .iter()
        .any(|b| b.covers(c.0, c.1.clamp(b.y, b.top), c.2) && c.1 <= b.top)
        && !walled(world, c)
        && !(c.1 + 1..c.1 + 160).any(|y| world.is_solid(c.0, y, c.2))
        && walks_off(world, area, c)
}

/// From `c` there is a walk of 5 blocks that ends beside the area. (A notch in the rim, two wide and two deep, has the sky
/// over it: a bot stood in one until its trip timed out, three times, and the job waited for its pickaxe.)
fn walks_off(world: &World, area: &[Box3], c: Pos) -> bool {
    let off = |x: i32, y: i32, z: i32| {
        (x - c.0).abs() + (z - c.2).abs() >= 5
            && !area
                .iter()
                .any(|b| b.covers(x, y.clamp(b.y, b.top), z) && y <= b.top)
    };
    movement::find_path(world, c, off, |_, _, _| 0, 600)
        .is_some_and(|w| w.last().is_some_and(|l| off(l.0, l.1, l.2)))
}

/// Where else a way can begin for a bot that floats or falls at `c`: on the floor of its column, up to three below, and at
/// the top of its water, each with the cells to rise through to get there.
fn column_ends(world: &World, c: Pos) -> Vec<(Pos, Vec<Pos>)> {
    let mut out = Vec::new();
    let floor = (1..=3)
        .take_while(|d| world.is_passable(c.0, c.1 - d, c.2))
        .last()
        .map(|d| (c.0, c.1 - d, c.2));
    out.extend(
        floor
            .filter(|f| world.is_solid(f.0, f.1 - 1, f.2))
            .map(|f| (f, Vec::new())),
    );
    let rise: Vec<Pos> = (c.1 + 1..c.1 + 24)
        .take_while(|&y| world.is_water(c.0, y, c.2))
        .map(|y| (c.0, y, c.2))
        .collect();
    out.extend(
        rise.last()
            .copied()
            .filter(|t| movement::is_open_for_body(world, t.0, t.1, t.2))
            .map(|t| (t, rise)),
    );
    out
}

/// A block (or open cell) over a bot shut in under water: in the area, nobody's, and no lava comes down with it.
fn may_dig_wet(world: &World, area: &[Box3], c: Pos) -> bool {
    in_any_box(area, c.0, c.1, c.2)
        && !(world.is_solid(c.0, c.1, c.2) && world.is_unbreakable(c.0, c.1, c.2))
        && ![
            (0, 0, 0),
            (1, 0, 0),
            (-1, 0, 0),
            (0, 1, 0),
            (0, 0, 1),
            (0, 0, -1),
        ]
        .iter()
        .any(|d| world.is_lava(c.0 + d.0, c.1 + d.1, c.2 + d.2))
}

const REFUSED: &str = "refused by the server";

/// A block was put there and did not stay: work for the next bot, not water that dries up by itself. (Two cells stayed open in a
/// section that was called filled: water case lava-03)
fn turned_down(skipped: &HashMap<Pos, &'static str>) -> bool {
    skipped.values().any(|w| *w == REFUSED)
}

/// Water that only runs through, with nothing beside it to hold a block: it dries up with its spring.
fn runs_through(world: &World, c: Pos) -> bool {
    world.is_water(c.0, c.1, c.2)
        && !world.is_fluid_source(c.0, c.1, c.2)
        && world.find_place_support(c.0, c.1, c.2).is_none()
}

/// `dry_way` into the open.
fn way_out(
    world: &World,
    area: &[Box3],
    shut: &impl Shut,
    start: Pos,
    pillar: bool,
) -> Option<Vec<Pos>> {
    let ground = |x: i32, z: i32| {
        (start.1..start.1 + 160)
            .rev()
            .find(|&y| world.is_solid(x, y, z))
            .unwrap_or(start.1)
            + 1
    };
    // (in an open pit nothing is overhead: it is as high as its lowest rim. Taken as no climb at all, the search spread
    // over the whole pit and ran out: S1 Airport, bots at its bottom never got to their chests. A rim that is not loaded is
    // left out: 106 off, it was taken for no rim at all)
    let rim = area
        .iter()
        .filter(|b| b.covers(start.0, start.1.clamp(b.y, b.top), start.2))
        .filter_map(|b| {
            [
                (b.x - 1, start.2),
                (b.east + 1, start.2),
                (start.0, b.z - 1),
                (start.0, b.south + 1),
            ]
            .iter()
            .filter(|c| world.info(c.0, start.1, c.1).is_some())
            .map(|c| ground(c.0, c.1))
            .min()
        });
    let top = ground(start.0, start.2).max(rim.max().unwrap_or(start.1));
    // how far it is to the side
    let side = |c: Pos| {
        let inside = area
            .iter()
            .filter(|b| b.covers(c.0, c.1.clamp(b.y, b.top), c.2));
        inside
            .map(|b| {
                (c.0 - b.x)
                    .min(b.east - c.0)
                    .min(c.2 - b.z)
                    .min(b.south - c.2)
                    + 1
            })
            .max()
            .unwrap_or(0)
    };
    dry_way(
        world,
        area,
        shut,
        start,
        pillar,
        false,
        |c| in_the_open(world, area, c),
        |c| (top - c.1).max(0) * 40 + side(c) * 10,
    )
}

/// Cells beside or below the section where water would run out of the whole area. (Protected cells get no water, so
/// nothing is closed round them.)
fn leaks(world: &World, boxes: &[Box3], area: &[Box3]) -> Vec<Pos> {
    let mut out = Vec::new();
    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if y != b.y && x != b.x && x != b.east && z != b.z && z != b.south {
                        continue;
                    }
                    if world.is_solid(x, y, z) || world.is_protected(x, y, z) {
                        continue;
                    }
                    for (dx, dy, dz) in [(0, -1, 0), (1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1)] {
                        let c = (x + dx, y + dy, z + dz);
                        if !in_any_box(area, c.0, c.1, c.2)
                            && world.is_passable(c.0, c.1, c.2)
                            && !world.is_fluid_source(c.0, c.1, c.2)
                            && !out.contains(&c)
                        {
                            out.push(c);
                        }
                    }
                }
            }
        }
    }
    out
}

/// A flood still has to turn this cell into a water source.
fn to_flood(world: &World, c: Pos) -> bool {
    !world.is_solid(c.0, c.1, c.2) && !world.is_fluid_source(c.0, c.1, c.2)
}

fn cells(boxes: &[Box3]) -> impl Iterator<Item = Pos> + '_ {
    boxes.iter().flat_map(|b| {
        (b.y..=b.top).flat_map(move |y| {
            (b.z..=b.south).flat_map(move |z| (b.x..=b.east).map(move |x| (x, y, z)))
        })
    })
}

/// A protected cell that water poured into the section would run into: 7 cells to the side, and 7 more after every drop.
/// Only through the area, whose open sides are closed before anything is poured.
fn runs_into_protected(world: &World, boxes: &[Box3], area: &[Box3]) -> Option<Pos> {
    let touches = |a: &Box3, k: &Box3| {
        a.x - 1 <= k.east
            && k.x <= a.east + 1
            && a.y - 1 <= k.top
            && k.y <= a.top
            && a.z - 1 <= k.south
            && k.z <= a.south + 1
    };
    if !area
        .iter()
        .any(|a| world.kept_boxes.iter().any(|k| touches(a, k)))
    {
        return None;
    }
    let mut far: HashMap<Pos, u8> = HashMap::new();
    let mut next = std::collections::VecDeque::new();
    for c in cells(boxes).filter(|c| to_flood(world, *c) && !world.is_protected(c.0, c.1, c.2)) {
        far.insert(c, 0);
        next.push_back((c, 0));
    }
    while let Some((c, d)) = next.pop_front() {
        if far[&c] < d {
            continue;
        }
        for (dx, dy, dz) in [(0, -1, 0), (1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1)] {
            let (n, nd) = (
                (c.0 + dx, c.1 + dy, c.2 + dz),
                if dy == 0 { d + 1 } else { 0 },
            );
            if nd > 7 || !world.is_passable(n.0, n.1, n.2) || world.is_fluid_source(n.0, n.1, n.2) {
                continue;
            }
            if world.is_protected(n.0, n.1, n.2) {
                return Some(n);
            }
            if in_any_box(area, n.0, n.1, n.2) && far.get(&n).is_none_or(|old| *old > nd) {
                far.insert(n, nd);
                next.push_back((n, nd));
            }
        }
    }
    None
}

/// The lowest layer of the boxes that is not all water yet: its cells to fill. Protected cells are left out.
fn flood_layer(world: &World, boxes: &[Box3]) -> Vec<Pos> {
    let mut out: Vec<Pos> = Vec::new();
    for b in boxes {
        for y in b.y..=b.top {
            if out.first().is_some_and(|c| c.1 < y) {
                break;
            }
            let layer: Vec<Pos> = (b.z..=b.south)
                .flat_map(|z| (b.x..=b.east).map(move |x| (x, y, z)))
                .filter(|c| to_flood(world, *c) && !world.is_protected(c.0, c.1, c.2))
                .collect();
            if !layer.is_empty() {
                if out.first().is_none_or(|c| c.1 > y) {
                    out.clear();
                }
                out.extend(layer);
                break;
            }
        }
    }
    out
}

/// Only air and fluid between the eye and `to` (a bucket's click stops at anything else, grass too).
pub(super) fn sees(world: &World, eye: [f64; 3], to: [f64; 3]) -> bool {
    let d = [to[0] - eye[0], to[1] - eye[1], to[2] - eye[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    let n = (len / 0.04).ceil().max(1.0) as i32;
    let clear = |q: [f64; 3]| {
        let at = q.map(|v| v.floor() as i32);
        world
            .info(at[0], at[1], at[2])
            .is_some_and(|b| b.is_air() || b.is_fluid())
    };
    (1..n).all(|i| {
        let q = [0, 1, 2].map(|k| eye[k] + d[k] * f64::from(i) / f64::from(n));
        // past an edge with room to spare: a ray that grazed the wall's top poured the water onto the wall
        let near_end = len * f64::from(n - i) / f64::from(n) < 0.25;
        clear(q)
            && (near_end
                || (0..3).all(|k| {
                    [-0.08, 0.08].into_iter().all(|o| {
                        let mut r = q;
                        r[k] += o;
                        clear(r)
                    })
                }))
    })
}

/// Where to aim a full bucket so the water lands in `cell`: a point on a neighbour's face toward the cell.
fn pour_aim(world: &World, eye: [f64; 3], cell: Pos) -> Option<[f64; 3]> {
    use Direction::*;
    for face in [Up, North, South, West, East, Down] {
        let n = schem::step(face);
        if !pour_side(world, cell, face) {
            continue;
        }
        for (u, v) in [(0.5, 0.5), (0.2, 0.2), (0.8, 0.8), (0.2, 0.8), (0.8, 0.2)] {
            let on = |base: i32, step: i32, free: f64| match step {
                0 => f64::from(base) + free,
                // just outside the neighbour's face, inside the cell
                1 => f64::from(base) + 0.001,
                _ => f64::from(base) + 0.999,
            };
            let p = [
                on(cell.0, n.0, u),
                on(cell.1, n.1, if n.0 == 0 { v } else { u }),
                on(cell.2, n.2, v),
            ];
            let d2 = (0..3).map(|i| (p[i] - eye[i]).powi(2)).sum::<f64>();
            // the eye must look at the face from its open side
            let front = (eye[0] - p[0]) * f64::from(n.0)
                + (eye[1] - p[1]) * f64::from(n.1)
                + (eye[2] - p[2]) * f64::from(n.2);
            if d2 <= 4.3 * 4.3 && front > 0.05 && sees(world, eye, p) {
                // a little past the face, so the click lands on the neighbour
                return Some([
                    p[0] - f64::from(n.0) * 0.02,
                    p[1] - f64::from(n.1) * 0.02,
                    p[2] - f64::from(n.2) * 0.02,
                ]);
            }
        }
    }
    None
}

/// Water that comes back by itself after a bucket is taken: two sources beside it, and a block or water below.
fn refills(world: &World, c: Pos) -> bool {
    let water = |x, y, z| world.is_water(x, y, z) && world.is_fluid_source(x, y, z);
    water(c.0, c.1, c.2)
        && (world.is_solid(c.0, c.1 - 1, c.2) || water(c.0, c.1 - 1, c.2))
        && [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .iter()
            .filter(|d| water(c.0 + d.0, c.1, c.2 + d.1))
            .count()
            >= 2
}

/// Where to aim an empty bucket so it takes the water of `c`: the first water or block on the ray must be that cell.
fn scoop_aim(world: &World, eye: [f64; 3], c: Pos) -> Option<[f64; 3]> {
    let p = [
        f64::from(c.0) + 0.5,
        f64::from(c.1) + 0.8,
        f64::from(c.2) + 0.5,
    ];
    let d = [p[0] - eye[0], p[1] - eye[1], p[2] - eye[2]];
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    let n = (len / 0.04).ceil().max(1.0) as i32;
    let first = (0..=n).find_map(|i| {
        let q = [0, 1, 2].map(|k| eye[k] + d[k] * f64::from(i) / f64::from(n));
        let at = q.map(|v| v.floor() as i32);
        let b = world.info(at[0], at[1], at[2])?;
        // (a water cell is filled to 8/9 unless there is water on top)
        let over =
            b.is_fluid() && q[1] - q[1].floor() > 0.889 && !world.is_fluid(at[0], at[1] + 1, at[2]);
        (!b.is_air() && !over).then_some((at[0], at[1], at[2]))
    });
    (len <= 4.3 && first == Some(c)).then_some(p)
}

/// The support block a click needs, when it is there.
fn click_support(world: &World, cell: Pos, face: Direction) -> Option<Pos> {
    let n = schem::step(face);
    let sup = (cell.0 - n.0, cell.1 - n.1, cell.2 - n.2);
    world.is_solid(sup.0, sup.1, sup.2).then_some(sup)
}

/// The clicks for a cell that have their support block, with that block.
fn open_clicks(world: &World, cell: Pos, want: u32) -> Vec<(schem::Click, Pos)> {
    let state = world.get_block(cell.0, cell.1, cell.2).unwrap_or(0);
    if schem::unfinished(state, want) {
        // one more slab, candle or snow layer: on the block itself. The second slab only on the open side of the first: on
        // the other one it goes into the next cell (a slab under it where the brick was still to come).
        let faces = match schem::slab_type(state) {
            Some("bottom") => vec![Direction::Up],
            Some("top") => vec![Direction::Down],
            _ => vec![Direction::Up, Direction::Down],
        };
        return faces
            .into_iter()
            .map(|face| {
                (
                    schem::Click {
                        face,
                        y: 0.5,
                        look: None,
                    },
                    cell,
                )
            })
            .collect();
    }
    if registry::block_info(want).is_falling() && !world.is_solid(cell.0, cell.1 - 1, cell.2) {
        return Vec::new();
    }
    schem::clicks(want)
        .into_iter()
        .filter_map(|c| click_support(world, cell, c.face).map(|s| (c, s)))
        .collect()
}

/// Where a filler block helps a schematic block that has nothing to be clicked onto: beside or under it, on a face the
/// block can go on, or the lowest cell of the column up to there.
fn scaffold_cell(world: &World, plan: &schem::Plan, cell: Pos, want: u32) -> Option<Pos> {
    let planned = |c: &Pos| {
        plan.cells
            .get(c)
            .is_some_and(|s| !registry::block_info(*s).is_air())
    };
    let mut faces: Vec<Direction> = if registry::block_info(want).is_falling() {
        vec![Direction::Up]
    } else {
        Vec::new()
    };
    if faces.is_empty() {
        for c in schem::clicks(want) {
            if !faces.contains(&c.face) {
                faces.push(c.face);
            }
        }
    }
    let mut best: Option<(i32, Pos)> = None;
    for face in faces {
        let n = schem::step(face);
        let mut c = (cell.0 - n.0, cell.1 - n.1, cell.2 - n.2);
        let top = c.1;
        let ok = loop {
            if planned(&c) || top - c.1 > 64 || world.get_block(c.0, c.1, c.2).is_none() {
                break false;
            }
            if world.find_place_support(c.0, c.1, c.2).is_some() {
                break true;
            }
            c.1 -= 1;
        };
        if ok && best.is_none_or(|b| top - c.1 < b.0) {
            best = Some((top - c.1, c));
        }
    }
    best.map(|b| b.1)
}

/// A neighbour of the cell water can be poured against.
fn can_pour(world: &World, cell: Pos) -> bool {
    use Direction::*;
    [Up, North, South, West, East, Down]
        .into_iter()
        .any(|face| pour_side(world, cell, face))
}

/// The cell's neighbour behind `face` takes a click with a bucket and holds no water itself.
fn pour_side(world: &World, cell: Pos, face: Direction) -> bool {
    let n = schem::step(face);
    world
        .get_block(cell.0 - n.0, cell.1 - n.1, cell.2 - n.2)
        .is_some_and(|state| {
            registry::block_info(state).is_solid()
                && !registry::state_values(state)
                    .iter()
                    .any(|p| p.0 == "waterlogged")
        })
}

fn body_in(xyz: [f64; 3], c: Pos) -> bool {
    let hit = |lo: f64, hi: f64, b: i32| hi > f64::from(b) && lo < f64::from(b + 1);
    hit(xyz[0] - 0.3, xyz[0] + 0.3, c.0)
        && hit(xyz[1], xyz[1] + 1.8, c.1)
        && hit(xyz[2] - 0.3, xyz[2] + 0.3, c.2)
}

/// Decoded schematics, shared by this Engine's bots (the file of a big build is decoded once, not 256 times).
fn shared_plan(hash: &str, project: &Project, placement: Option<&str>) -> Result<Arc<schem::Plan>> {
    static PLANS: Mutex<Vec<(String, Arc<schem::Plan>)>> = Mutex::new(Vec::new());
    let key = format!("{hash} {}", placement.unwrap_or(""));
    let mut plans = PLANS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, p)) = plans.iter().find(|(k, _)| *k == key) {
        return Ok(p.clone());
    }
    let plan = Arc::new(schem::plan(project, placement)?);
    if plans.len() >= 4 {
        plans.remove(0);
    }
    plans.push((key, plan.clone()));
    Ok(plan)
}

/// Whether the bot has been on its way to the mob in `c` for more than 20 s: for how long.
fn given_up_on(mob_at: &mut Option<(Pos, u64)>, c: Pos, now: u64) -> Option<u64> {
    let since = match *mob_at {
        Some((at, since)) if at == c => since,
        _ => {
            *mob_at = Some((c, now));
            now
        }
    };
    (now > since + 400).then(|| {
        *mob_at = None;
        now - since
    })
}

impl WorkerState {
    pub(super) fn job_sea(&mut self) -> &mut Option<Box<fill::Sea>> {
        &mut self.job().sea
    }

    /// Filling open water nothing is dug but what the bots put there and what stands in the water: not the shore, not
    /// the sea's bed.
    pub(super) fn no_ground(&self, c: Pos) -> bool {
        let Some(l) = self
            .active_lease
            .as_ref()
            .filter(|l| l.kind == "FILL_WATER")
        else {
            return false;
        };
        let Some(cells) = &l.job.diggable else {
            return false;
        };
        !cells.contains(&c)
            && self.way_up != Some(c)
            && !self.world.own_placed.contains(&c)
            && !self.surfacing
            && c != self.eye_cell()
            && self.world.is_solid(c.0, c.1, c.2)
            && !fill::is_filled(c)
    }

    /// A block into the water outside the area that is filled: nothing there needs one, a bot swims.
    pub(super) fn strays(&self, c: Pos) -> bool {
        let Some(l) = self
            .active_lease
            .as_ref()
            .filter(|l| l.kind == "FILL_WATER")
        else {
            return false;
        };
        !l.job.area.is_empty()
            && !in_any_box(&l.job.area, c.0, c.1, c.2)
            && self.world.is_water(c.0, c.1, c.2)
            && under_rock(&self.world, c).is_none()
    }

    /// A way through what a neighbour has filled: whoever opens it closes it again. (The neighbour was done, and the bot's own
    /// section never looked there: 50 cells of two shafts stayed open in a pool 24 deep)
    pub(super) fn note_reopened(&mut self, c: Pos) {
        let Some(l) = self
            .active_lease
            .as_mut()
            .filter(|l| l.kind == "FILL_WATER")
        else {
            return;
        };
        // (the server took the block there: no try of those it refused. A shaft shut and dug open for each hole beside it was
        // given up after six of them: sea-01)
        if self.world.is_solid(c.0, c.1, c.2) {
            l.job.tries.remove(&c);
        }
        let ours = in_any_box(&l.boxes, c.0, c.1, c.2)
            || l.job.reopened.contains(&c)
            || l.job.sea.as_ref().is_some_and(|s| s.has(c));
        if ours || !self.world.is_solid(c.0, c.1, c.2) || !fill::is_wanted(&l.job_id, c) {
            return;
        }
        let top = l.job.level.unwrap_or(c.1).max(c.1);
        fill::reopen(&(l.job_id.clone(), l.chunk_key.clone()), c, top);
        // (the sea is out of the job while a bot works in it)
        l.job.reopened.push(c);
    }

    /// Ground dug while filling, once per cell: what let it through.
    pub(super) fn log_ground(&self, c: Pos) {
        let Some(l) = self
            .active_lease
            .as_ref()
            .filter(|l| l.kind == "FILL_WATER")
        else {
            return;
        };
        let ours = l.job.sea.as_ref().is_some_and(|s| s.has(c))
            || l.job.was.as_ref().is_some_and(|w| w.contains(&c))
            || self.world.own_placed.contains(&c);
        if ours
            || self.world.block_name(c.0, c.1, c.2) == Some("ice")
            || !self.world.is_solid(c.0, c.1, c.2)
            || self.pending_break.as_ref().is_some_and(|p| p.pos == c)
        {
            return;
        }
        let outside = l.job.was.as_ref().map(|w| {
            w.iter()
                .filter(|w| !l.job.sea.as_ref().is_some_and(|s| s.has(**w)))
                .count()
        });
        crate::ledger::emit(
            json!({"event":"ground_dig","worker":self.name,"cell":c,"is":self.world.block_name(c.0, c.1, c.2),"pos":self.pose.xyz,"sea":l.job.sea.is_some(),"not_open":outside,"surfacing":self.surfacing,"eye":c == self.eye_cell()}),
        );
    }

    pub(super) fn fetch_blocks(&mut self, need: Vec<(String, u32)>) -> bool {
        self.job_fetch(need)
    }

    pub(super) fn fill_need(&self, want: u32) -> Vec<(String, u32)> {
        self.filler_need()
            .into_iter()
            .map(|(k, n)| (k, n.max(want)))
            .collect()
    }

    /// Out of blocks a long way from the chests: the section is for a bot that has some, and this one goes for more. (One
    /// was 6 minutes on its way there and back, with 15 bots and their dirt waiting for its section: S1 End Portal.)
    pub(super) async fn hand_over(
        &mut self,
        tx: &mut WireWriter,
        what: &str,
        left: usize,
    ) -> Result<()> {
        self.finish_job(
            tx,
            "DEFERRED",
            format!("supplies short: out of {what} far from the chests, {left} fluid cell(s) left"),
        )
        .await
    }

    pub(super) async fn finish_sea(&mut self, tx: &mut WireWriter, why: String) -> Result<()> {
        self.finish_job(tx, "DEFERRED", why).await
    }

    pub(super) fn sea_left(&mut self, left: usize) {
        self.job_left(left);
    }

    fn job(&mut self) -> &mut JobState {
        &mut self.active_lease.as_mut().expect("a job lease").job
    }

    async fn finish_job(
        &mut self,
        tx: &mut WireWriter,
        outcome: &str,
        reason: String,
    ) -> Result<()> {
        if let Some(pb) = self.pending_break.take() {
            self.maybe_abort_break(tx, pb.pos).await?;
        }
        self.set_sneak(tx, false).await?;
        self.chase = None;
        self.job_need.clear();
        crate::ledger::emit(
            json!({"event":"job_end","worker":self.name,"outcome":outcome,"reason":reason}),
        );
        let lease = self.active_lease.take().unwrap();
        self.report_lease(tx, lease, outcome.to_owned(), reason)
            .await
    }

    fn job_progress(&mut self) {
        let now = self.tick_num;
        if let Some(l) = &mut self.active_lease {
            l.progress_tick = now;
        }
    }

    /// Fewer cells left than ever before is progress.
    fn job_left(&mut self, left: usize) {
        if self.job().left.is_none_or(|l| left < l) {
            self.job().left = Some(left);
            self.job_progress();
        }
    }

    fn job_skip(&mut self, cell: Pos, why: &'static str) {
        self.log_skip(cell, why);
        self.job().skipped.insert(cell, why);
        self.chase = None;
    }

    /// Why cells were given up, for the report.
    fn skip_reasons(&mut self) -> String {
        let mut n: BTreeMap<&str, u32> = BTreeMap::new();
        for why in self.job().skipped.values() {
            *n.entry(why).or_default() += 1;
        }
        n.iter()
            .map(|(w, n)| format!("{n} {w}"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Go to the base for `need`. False when there is no base to go to or it has none of it.
    fn job_fetch(&mut self, need: Vec<(String, u32)>) -> bool {
        let has_base = self
            .base
            .as_ref()
            .is_some_and(|b| b.1.has_tools() || b.1.has_scaffold());
        let need: Vec<(String, u32)> = need
            .into_iter()
            .filter(|(k, _)| !self.job().unavailable.contains(k))
            .collect();
        if !has_base || need.is_empty() {
            return false;
        }
        let names: Vec<&str> = need.iter().map(|n| n.0.as_str()).collect();
        let reason = format!("material {}", names.join(","));
        self.job_need = need;
        self.job().fetching = true;
        self.start_trip(reason);
        true
    }

    /// Blocks to fill holes with: the project's keep blocks, else dirt and cobblestone.
    fn filler_need(&self) -> Vec<(String, u32)> {
        let keep = self
            .base
            .as_ref()
            .map(|b| b.1.keep.clone())
            .unwrap_or_default();
        let mut need: Vec<(String, u32)> = keep
            .into_iter()
            .filter(|(k, _)| registry::find_block_by_name(k).is_some())
            .map(|(k, n)| (k, n.max(128)))
            .collect();
        if need.is_empty() {
            need = vec![("dirt".to_owned(), 256), ("cobblestone".to_owned(), 256)];
        }
        need
    }

    /// One tick of a job lease that is not digging. False: not such a job.
    pub(super) async fn step_job_lease(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let (kind, expires, quiet, no_names) = {
            let l = self.active_lease.as_ref().unwrap();
            (
                l.kind.clone(),
                l.assignment.expires_ms,
                l.started_tick.max(l.progress_tick),
                l.mine_blocks.is_empty(),
            )
        };
        if let Some(why) = self.job().refuse.take() {
            self.finish_job(tx, "FAILED", why).await?;
            return Ok(true);
        }
        match kind.as_str() {
            "SCRIPT" => {
                self.finish_job(tx, "FAILED", "Engine workers do not run scripts".into())
                    .await?;
                return Ok(true);
            }
            "MINE" if no_names => {
                self.finish_job(
                    tx,
                    "FAILED",
                    "MINE needs explicit bounds and block names".into(),
                )
                .await?;
                return Ok(true);
            }
            "FILL_WATER" | "DRAIN" | "FLOOD" | "SCHEM_BUILD" | "DUMP" | "RESTOCK" => {}
            _ => return Ok(false),
        }
        if now_ms() >= expires {
            self.pending_break = None;
            self.stepper.clear_path();
            return Ok(true);
        }
        if self.job().fetching {
            // back from the base: what it had none of is not asked for again
            for (k, _) in self.job_need.clone() {
                if self.inv.count_kind(&k) == 0 {
                    self.job().unavailable.insert(k);
                }
            }
            self.job().fetching = false;
        }
        if self.tick_num > quiet + QUIET_TICKS {
            self.finish_job(tx, "DEFERRED", "no progress in 5 minutes".into())
                .await?;
            return Ok(true);
        }
        if self.tick_num % 200 == 0 && self.tick_num > quiet + 400 {
            // 20 s without progress: what it is at
            let j = &self.active_lease.as_ref().unwrap().job;
            crate::ledger::emit(
                json!({"event":"job_waits","worker":self.name,"kind":kind,"left":j.left,"said":j.said,"pos":self.pose.xyz,
                    "path_target":self.path_target,"has_path":self.stepper.has_path(),"clicked":format!("{:?}", j.clicked),
                    "climb":format!("{:?}", j.climb),"wait_until":j.wait_until,"later":j.later.len(),"skipped":j.skipped.len(),
                    "own_placed":self.world.own_placed.iter().take(8).collect::<Vec<_>>(),"pending_places":self.pending_places.len(),
                    "tick":self.tick_num,"buckets":self.inv.count_item_named("water_bucket")}),
            );
        }
        match kind.as_str() {
            "DUMP" | "RESTOCK" => self.step_logistics(tx, kind == "DUMP").await?,
            "SCHEM_BUILD" => self.step_schem(tx).await?,
            _ => {
                let boxes = self.active_lease.as_ref().unwrap().boxes.clone();
                if let Some(c) = self.far_box(&boxes) {
                    self.step_travel(tx, c).await?;
                } else if kind == "FLOOD" {
                    self.step_flood(tx, &boxes).await?;
                } else {
                    self.step_fill(tx, &boxes, kind == "DRAIN").await?;
                }
            }
        }
        Ok(true)
    }

    /// The first box to travel to: one not loaded, or all of them far away.
    fn far_box(&mut self, boxes: &[Box3]) -> Option<Pos> {
        // done but for its own pillars, some of them 29 off: sent back at 20, it walked to and fro for good (S1 End portal)
        if self.job().calm_since.is_some() && boxes.iter().all(|b| self.world.is_box_loaded(b)) {
            return None;
        }
        let (px, pz) = (self.pose.xyz[0], self.pose.xyz[2]);
        let dist = |b: &Box3| {
            let dx = (f64::from(b.x) - px)
                .max(px - f64::from(b.east + 1))
                .max(0.0);
            let dz = (f64::from(b.z) - pz)
                .max(pz - f64::from(b.south + 1))
                .max(0.0);
            dx.hypot(dz)
        };
        let near = boxes.iter().map(dist).fold(f64::MAX, f64::min);
        let l = self.active_lease.as_mut().unwrap();
        l.travelling = near > if l.travelling { 12.0 } else { 20.0 };
        let b = if l.travelling {
            boxes.first()
        } else {
            boxes.iter().find(|b| !self.world.is_box_loaded(b))
        }?;
        let (x, z) = ((b.x + b.east).div_euclid(2), (b.z + b.south).div_euclid(2));
        // over ground: aimed at a section 40 down, the way led through the caves on the way there, and their mobs
        let ground = (b.top..320)
            .rev()
            .find(|&y| self.world.is_solid(x, y, z) || self.world.is_fluid(x, y, z));
        Some((
            x,
            ground.unwrap_or(self.pose.block_pos().1).max(b.top) + 1,
            z,
        ))
    }

    /// Walk to where `ok` holds for the eye; the fallbacks (pillar, steps) when no path leads there. True when the
    /// target is to be given up.
    async fn job_walk(
        &mut self,
        tx: &mut WireWriter,
        target: Pos,
        ok: impl Fn(&World, [f64; 3], Pos) -> bool,
    ) -> Result<bool> {
        let (now, at) = (self.tick_num, self.pose.block_pos());
        let j = self.job();
        let since = match j.walk_at {
            Some((x, z, t)) if (x, z) == (at.0, at.2) => t,
            _ => {
                j.walk_at = Some((at.0, at.2, now));
                now
            }
        };
        if self.stepper.has_path() && self.path_target == Some(target) {
            if now <= since + 60 {
                return Ok(false);
            }
            // three seconds in one column: the path does not fit (it jumped at a wall for good); look again
            self.job().walk_at = None;
            self.stepper.clear_path();
            self.path_target = None;
            return Ok(false);
        }
        // (mid-jump the feet read a block high: a path from there starts with a step it cannot make)
        if (self.stepper.on_ground || self.stepper.in_water)
            && (self.path_target != Some(target) || now >= self.repath_cooldown_until)
        {
            let start = nearest_standable(&self.world, self.grounded_block_pos());
            let near = |x: i32, y: i32, z: i32| {
                (x - target.0).abs() <= 5 && (y - target.1).abs() <= 6 && (z - target.2).abs() <= 5
            };
            let eye = |c: Pos| {
                [
                    f64::from(c.0) + 0.5,
                    f64::from(c.1) + 1.62,
                    f64::from(c.2) + 0.5,
                ]
            };
            let path = movement::find_path(
                &self.world,
                start,
                |x, y, z| near(x, y, z) && ok(&self.world, eye((x, y, z)), (x, y, z)),
                |x, y, z| {
                    ((x - target.0).abs() + (y - target.1).abs() + (z - target.2).abs() - 5).max(0)
                        * 10
                },
                path_budget(start, target, TRAVEL_NODES),
            );
            self.repath_cooldown_until = self.tick_num + 40;
            if let Some(p) = path {
                let end = p.last().copied().unwrap_or(start);
                if near(end.0, end.1, end.2) && ok(&self.world, eye(end), end) {
                    // (an empty path: in the right cell, but not at its middle)
                    self.path_target = Some(target);
                    self.stepper
                        .set_path(if p.is_empty() { vec![end] } else { p });
                    self.chase = None;
                    return Ok(false);
                }
            }
        }
        // near, but nowhere to see it from (over a wall): up a pillar, outside the job's area
        let here = self.grounded_block_pos();
        let beside = (here.0 - target.0).abs() <= 4 && (here.2 - target.2).abs() <= 4;
        let area = self.job().area.clone();
        if beside
            && here.1 < target.1 + 4
            && !in_any_box(&area, here.0, here.1, here.2)
            && self.inv.has_placeable_block(None)
        {
            let since = match self.job().climb {
                Some((c, t)) if c == target => t,
                _ => self.tick_num,
            };
            self.job().climb = Some((target, since));
            self.repath_cooldown_until = self.repath_cooldown_until.min(self.tick_num + 5);
            self.unstick_toward(tx, [here.0, here.1 + 3, here.2], true, false)
                .await?;
            return Ok(self.tick_num > since + 400);
        }
        self.chase_out_of_reach(tx, target).await
    }

    // ------------------------------------------------------------------------------- DUMP and RESTOCK

    async fn step_logistics(&mut self, tx: &mut WireWriter, dump: bool) -> Result<()> {
        let Some(base) = self.base.as_ref().map(|b| b.1.clone()) else {
            return self
                .finish_job(tx, "FAILED", "the project has no base".into())
                .await;
        };
        let keep = self.trip_keep(&base);
        let missing: Vec<String> = base
            .want
            .iter()
            .chain(&base.keep)
            .filter(|(k, n)| {
                let have = self.inv.count_kind(k);
                have == 0 || (crate::inventory::tool_category(k).is_none() && have < (n / 4).max(1))
            })
            .map(|(k, _)| k.clone())
            .collect();
        let went = self.job().calm_since.is_some();
        if dump {
            if !self.inv.has_trip_dumpable(&keep) {
                return self
                    .finish_job(tx, "DONE", "nothing left to put away".into())
                    .await;
            }
            if base.dump.0.is_empty() && base.dump.1.is_empty() {
                return self
                    .finish_job(
                        tx,
                        "FAILED",
                        "the project has no dump chest or dump area".into(),
                    )
                    .await;
            }
            if went {
                return self
                    .finish_job(
                        tx,
                        "DEFERRED",
                        "the dump chests are full or out of reach".into(),
                    )
                    .await;
            }
        } else {
            if !base.has_tools() && !base.has_scaffold() {
                return self
                    .finish_job(
                        tx,
                        "FAILED",
                        "the project has no chest or area to restock from".into(),
                    )
                    .await;
            }
            if went {
                return if missing.is_empty() {
                    self.finish_job(tx, "DONE", "restocked".into()).await
                } else {
                    self.finish_job(
                        tx,
                        "DEFERRED",
                        format!("supplies short: the chests have no {}", missing.join(", ")),
                    )
                    .await
                };
            }
        }
        let now = self.tick_num;
        self.job().calm_since = Some(now);
        self.start_trip(if dump { "dump task" } else { "restock task" }.into());
        let trip = self.trip.as_mut().unwrap();
        trip.only = Some(if dump {
            TripPart::Dump
        } else {
            TripPart::Restock
        });
        trip.stage = u8::from(!dump);
        Ok(())
    }

    // ------------------------------------------------------------------------------ FILL_WATER and DRAIN

    /// `FILL_WATER` turns every fluid cell into a block (the task's own when it names one). `DRAIN` plugs the sources
    /// and lets the rest run dry; what keeps flowing in from outside is plugged too.
    async fn step_fill(&mut self, tx: &mut WireWriter, boxes: &[Box3], drain: bool) -> Result<()> {
        let now = self.tick_num;
        let block = self
            .active_lease
            .as_ref()
            .unwrap()
            .block
            .clone()
            .filter(|b| !drain && !b.trim().is_empty());
        let stick = self.chase.map(|c| c.0);
        let water = self.job().fills("water");
        if !drain && self.job().was.is_none() {
            let l = self.active_lease.as_ref().unwrap();
            let key = (l.job_id.clone(), l.chunk_key.clone());
            let before = fill::before(&key);
            if water {
                let sea = fill::Sea::look(&self.world, boxes, now, before.as_deref());
                self.job().sea = Some(Box::new(sea));
                self.job().level = fill::level(&self.world, boxes);
            }
            let j = &self.active_lease.as_ref().unwrap().job;
            // (a job for a flooded cave has no open water: there it is what is to be filled)
            let stay = water
                && !j.with_caves
                && (j.sea.as_ref().is_some_and(|s| !s.is_empty())
                    || fill::open_water(&self.world, &j.area));
            let mut caves = HashSet::new();
            let mut was = before.as_ref().map(|b| b.was.clone()).unwrap_or_default();
            for b in boxes {
                for y in b.y..=b.top {
                    for z in b.z..=b.south {
                        for x in b.x..=b.east {
                            let c = (x, y, z);
                            if self.world.is_fluid(x, y, z)
                                && j.fills(fluid_name(&self.world, c))
                                && !j.sea.as_ref().is_some_and(|s| s.covers(c))
                            {
                                if stay
                                    && !was.contains(&c)
                                    && !j.sea.as_ref().is_some_and(|s| s.has(c))
                                    && self.world.is_water(x, y, z)
                                    && j.in_cave(&self.world, c)
                                {
                                    caves.insert(c);
                                    continue;
                                }
                                was.insert(c);
                            }
                        }
                    }
                }
            }
            let ran = before.map_or_else(
                || {
                    j.sea
                        .iter()
                        .flat_map(|s| s.cells())
                        .chain(&was)
                        .copied()
                        .filter(|c| fill::runs(&self.world, *c))
                        .collect()
                },
                |b| b.ran.clone(),
            );
            fill::remember(key, j.sea.as_deref(), &was, &ran);
            let diggable = j
                .sea
                .as_ref()
                .filter(|s| !s.is_empty() && was.iter().all(|w| s.has(*w)))
                .map(|s| s.cells().iter().copied().collect());
            self.job().diggable = diggable;
            self.job().caves = stay.then_some(caves);
            self.job().was = Some(was);
            self.job().ran = ran;
        }
        if !drain && water && !self.job().reopened.is_empty() {
            let j = self.job();
            let level = j.level;
            if let Some(sea) = j.sea.as_mut() {
                for &c in &j.reopened {
                    sea.also(c, level.unwrap_or(c.1).max(c.1));
                }
            }
            let more = std::mem::take(&mut j.reopened);
            if let Some(was) = j.was.as_mut() {
                was.extend(more);
            }
        }
        if !drain && water && self.step_sea(tx, boxes, block.as_deref()).await? {
            // (out of blocks with none in the chests it gave the section back: there is no job any more. That crashed the bot)
            if let Some(l) = &mut self.active_lease {
                l.job.calm_since = None;
            }
            return Ok(());
        }
        let calm = self.job().calm_since;
        // (the holes it has to close outside its section too)
        let mut around = boxes.to_vec();
        if let Some(was) = self.job().was.as_ref() {
            around.extend(
                was.iter()
                    .filter(|c| !in_any_box(boxes, c.0, c.1, c.2))
                    .map(|c| Box3 {
                        x: c.0,
                        y: c.1,
                        z: c.2,
                        east: c.0,
                        top: c.1,
                        south: c.2,
                    }),
            );
        }
        let pick_of = |sources: bool, holes: bool| {
            let j = &self.active_lease.as_ref().unwrap().job;
            next_fluid(
                &self.world,
                if holes { &around } else { boxes },
                &self.pose,
                stick,
                sources,
                j.was.as_ref().filter(|_| holes),
                |c| {
                    j.fills(fluid_name(&self.world, c))
                        && !j.sea.as_ref().is_some_and(|s| s.covers(c))
                        && !j.leaves(&self.world, c)
                },
                |c| !j.skipped.contains_key(&c) && j.later.get(&c).is_none_or(|t| *t <= now),
            )
        };
        let pick = |sources: bool| pick_of(sources, false);
        let (mut target, mut left) = pick(drain);
        let mut only_air = false;
        if !drain && left == 0 {
            // the fluid is gone: what was dug open on the way is closed
            (target, left) = pick_of(false, true);
            only_air = left > 0;
            // on its way to a hole it goes there first, and closes the way behind it after. (The way it had just dug was the
            // nearest hole: it filled that and dug it open again, six times, and gave the cells up as refused: pool-09)
            let j = &self.active_lease.as_ref().unwrap().job;
            let open = |c: &Pos| {
                !self.world.is_solid(c.0, c.1, c.2)
                    && j.was.as_ref().is_some_and(|w| w.contains(c))
                    && !j.skipped.contains_key(c)
                    && j.later.get(c).is_none_or(|t| *t <= now)
            };
            if let Some(c) = j
                .shaft
                .filter(|c| target.is_some() && !self.dry.cells.is_empty() && open(c))
            {
                target = Some(c);
            }
        }
        if drain && left == 0 {
            // the sources are gone: 10 s for the flow to dry up
            let flow = pick(false);
            if flow.1 > 0 {
                let since = calm.unwrap_or(now);
                self.job().calm_since = Some(since);
                if now < since + 200 {
                    return Ok(());
                }
                (target, left) = flow;
            }
        }
        // (a pocket of air it cannot get at is no water: two bots stood shut in beside one for 5 minutes each. S1 End Portal)
        let on_way = !self.dry.cells.is_empty() && now < self.dry.tick + 200;
        if only_air && holes_stay(&mut self.job().fewer, left, now, on_way) {
            let j = &self.active_lease.as_ref().unwrap().job;
            let dry = fill::dried(&self.world, &j.ran)
                .filter(|c| {
                    !j.sea.as_ref().is_some_and(|s| s.has(*c))
                        && !j.skipped.contains_key(c)
                        && j.later.get(c).is_none_or(|t| *t <= now)
                })
                .count();
            return self.holes_left(tx, left.saturating_sub(dry)).await;
        }
        if left > 0 && !only_air {
            // (fluid to fill again: the time for its own blocks starts anew after it)
            self.job().fewer.remove("own");
        }
        if left == 0 {
            self.job().fewer.remove("holes");
            // the last clicks are answered and the fluid around has settled
            let since = calm.unwrap_or(now);
            self.job().calm_since = Some(since);
            if !drain {
                // the blocks that closed a shaft behind the bot stay
                let mut own = std::mem::take(&mut self.world.own_placed);
                // (nor is one taken out that stands where there was water)
                let j = &self.active_lease.as_ref().unwrap().job;
                // (nor a step in the sea of another section: it is part of the fill there)
                let step = |c: Pos| j.in_job(c) && j.level.is_some_and(|l| c.1 <= l);
                own.retain(|&c| {
                    !walled(&self.world, c)
                        && !step(c)
                        && !j.sea.as_ref().is_some_and(|s| s.has(c))
                        && !j.was.as_ref().is_some_and(|w| w.contains(&c))
                });
                self.world.own_placed = own;
            }
            if let Some(c) = self.next_teardown() {
                // (which one is near changes as it walks: it went to and fro in a cave under them for 6 minutes. S1 End Portal)
                let own = self.world.own_placed.len();
                if drain || !self.no_fewer("own", own, now, TEAR_TICKS) {
                    return self.job_dig(tx, c).await;
                }
                self.world.own_placed.clear();
                self.chase = None;
                self.stepper.clear_path();
            }
            if now >= since + 20 && now >= self.settle_until_tick {
                let l = self.active_lease.as_ref().unwrap();
                let missing = l.job.sea.as_ref().map_or(0, |s| s.missing(&self.world));
                if !drain && missing > 0 {
                    if self.job().sea.as_mut().is_some_and(|s| s.once_more(now)) {
                        self.job().calm_since = None;
                        return Ok(());
                    }
                    let l = self.active_lease.as_ref().unwrap();
                    let wet = l.job.sea.as_ref().map_or(0, |s| s.wet(&self.world));
                    if wet > 0 {
                        return self
                            .finish_sea(tx, format!("{wet} cell(s) of the open water left"))
                            .await;
                    }
                    // (what is left stays known to the next bot: it had been told of nothing, found its section full and was done
                    // in two seconds, with 50 cells of the shafts beside it open)
                    let dry = l.job.sea.as_ref().map_or(0, |s| {
                        fill::dried(&self.world, &l.job.ran)
                            .filter(|c| s.has(*c))
                            .count()
                    });
                    let missing = missing.saturating_sub(dry);
                    if missing <= FEW_HOLES {
                        let key = (l.job_id.clone(), l.chunk_key.clone());
                        fill::forget(&key);
                    }
                    return self.holes_left(tx, missing).await;
                }
                fill::forget(&(l.job_id.clone(), l.chunk_key.clone()));
                return self
                    .finish_job(tx, "DONE", if drain { "drained" } else { "filled" }.into())
                    .await;
            }
            return Ok(());
        }
        if !drain {
            self.job().calm_since = None;
        }
        self.job_left(left);
        let Some(cell) = target else {
            if self.job().later.values().any(|t| *t > now) || !self.pending_places.is_empty() {
                return Ok(());
            }
            let why = self.skip_reasons();
            // (from the section beside, not filled yet, into a cave with no wall there: three bots looked at that one cell, and
            // the section failed. S1 Airport)
            let j = &self.active_lease.as_ref().unwrap().job;
            let only_runs = |c: Pos| {
                !self.world.is_fluid(c.0, c.1, c.2)
                    || !j.fills(fluid_name(&self.world, c))
                    || j.sea.as_ref().is_some_and(|s| s.covers(c))
                    || j.leaves(&self.world, c)
                    || runs_through(&self.world, c)
            };
            if !drain
                && !turned_down(&j.skipped)
                && j.sea.as_ref().is_none_or(|s| {
                    s.cells().iter().all(|&c| {
                        self.world.is_solid(c.0, c.1, c.2) || runs_through(&self.world, c)
                    })
                })
                && cells(boxes).all(only_runs)
            {
                return self
                    .finish_job(
                        tx,
                        "DONE",
                        format!("filled, {left} cell(s) of running water dry up with their spring"),
                    )
                    .await;
            }
            crate::ledger::emit(
                json!({"event":"fill_left","worker":self.name,"cells":cells(boxes).filter(|&c| !only_runs(c)).take(4).map(|c| (c, self.world.block_name(c.0, c.1, c.2), self.world.is_fluid_source(c.0, c.1, c.2))).collect::<Vec<_>>(),
                "sea":j.sea.as_ref().map(|s| s.cells().iter().filter(|c| !self.world.is_solid(c.0, c.1, c.2)).take(4).copied().collect::<Vec<_>>())}),
            );
            return self
                .finish_job(
                    tx,
                    "DEFERRED",
                    format!(
                        "{left} fluid cell(s) left: {}",
                        if why.is_empty() {
                            "nothing to build against"
                        } else {
                            &why
                        }
                    ),
                )
                .await;
        };
        let cell = if drain {
            cell
        } else {
            self.rock_target(boxes, cell)
        };
        if let Some(me) = self.shuts_in(cell) {
            // a bot is under water there, and this is its way to air: that bot first
            if me {
                self.go_to_air();
            }
            self.job().later.insert(cell, now + 40);
            return Ok(());
        }
        if self.job().tries.get(&cell).is_some_and(|t| *t > 1) && self.hit_in_cell(tx, cell).await?
        {
            return Ok(());
        }
        let r = self
            .try_place_block_opts(tx, cell, block.as_deref(), block.is_some())
            .await?;
        self.job().said = format!(
            "{cell:?} {:?} {left} left: {r:?}, shaft {:?}",
            self.world.block_name(cell.0, cell.1, cell.2),
            self.job().shaft
        );
        match r {
            PlaceOutcome::Placed => {
                // (a fill stays: the clear's teardown of this bot's own pillars must not open it again)
                self.world.own_placed.remove(&cell);
                self.settle_until_tick = now + 4;
                let tries = self.job().tries.entry(cell).or_default();
                *tries += 1;
                let tries = *tries;
                if tries > 1 {
                    // (somebody stands in it: a moment for them to go)
                    self.job().later.insert(cell, now + 20);
                }
                if tries > MAX_TRIES {
                    self.job_skip(cell, REFUSED);
                }
            }
            PlaceOutcome::TooFar => {
                let on_foot = self.job().on_foot == Some(cell);
                let shaft = if on_foot {
                    None
                } else {
                    self.step_shaft(tx, cell).await?
                };
                let given_up = match shaft {
                    Some(over) => over,
                    None => self.chase_out_of_reach(tx, cell).await?,
                };
                let here = self.grounded_block_pos();
                let moved = |c: Pos| {
                    (c.0 - here.0)
                        .abs()
                        .max((c.1 - here.1).abs())
                        .max((c.2 - here.2).abs())
                        > 2
                };
                if given_up && self.job().hung.insert(cell) && !drain {
                    // no way on foot: one it builds, over a gap too. (One cell of water stood in a cup of dirt over the pit
                    // the job had dug, 8 blocks from its rim: S1 End Portal, three bots looked at it from there)
                    self.job().shaft = Some(cell);
                    let area = self.job().area.clone();
                    self.dry = DryWay {
                        area,
                        shut: std::mem::take(&mut self.dry.shut),
                        tick: now,
                        ..DryWay::default()
                    };
                } else if given_up
                    && !drain
                    && !on_foot
                    && !self.world.is_lava(cell.0, cell.1, cell.2)
                    && self.job().stuck_at.is_none_or(moved)
                {
                    // (nobody swims through lava: the bot dug the floor beside the pool instead, water checks lava-02 and 03)
                    // no dry way at all: through the water. (From a ledge in a flooded cave it gave up 55 cells in two
                    // seconds and never took a step: S1 Airport)
                    self.job().on_foot = Some(cell);
                    self.chase = None;
                } else if given_up {
                    if on_foot {
                        self.job().stuck_at = Some(here);
                    }
                    self.job_skip(cell, "out of reach");
                }
            }
            PlaceOutcome::NoSupport => {
                // (with water all round it, it has one once the cells beside it are filled)
                let tries = self.job().tries.entry(cell).or_default();
                *tries += 1;
                if *tries > 3 * MAX_TRIES {
                    self.job_skip(cell, "locked or without support");
                } else {
                    self.job().later.insert(cell, now + 60);
                }
            }
            PlaceOutcome::NeedJumpWait => {
                // floating in the cell it wants to fill: another one first, and out of this one
                let feet = self.grounded_block_pos();
                let roof = (feet.0, feet.1 + 2, feet.2);
                if !drain
                    && self.stepper.on_ground
                    && !self.world.is_fluid(cell.0, cell.1, cell.2)
                    && self.world.is_solid(roof.0, roof.1, roof.2)
                {
                    // in the low way it dug there is no room for the jump: the other holes in reach first, the farthest
                    // before the nearer, then up through the fill, which closes the way behind it
                    let eye = [self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]];
                    let at = self.pose.xyz;
                    let holes = self.job().was.clone().unwrap_or_default();
                    let far = |c: &Pos| dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2);
                    let other = holes
                        .iter()
                        .filter(|c| {
                            !self.world.is_solid(c.0, c.1, c.2)
                                && !body_in(at, **c)
                                && far(c) <= dig_reach()
                        })
                        .filter(|c| !self.pending_places.iter().any(|p| p.target == **c))
                        .filter(|c| {
                            self.world
                                .find_place_support(c.0, c.1, c.2)
                                .is_some_and(|(s, _)| far(&s) <= dig_reach())
                        })
                        .max_by(|a, b| far(a).total_cmp(&far(b)).then(a.cmp(b)))
                        .copied();
                    if let Some(c) = other {
                        if matches!(
                            self.try_place_block_opts(tx, c, block.as_deref(), block.is_some())
                                .await?,
                            PlaceOutcome::Placed
                        ) {
                            self.world.own_placed.remove(&c);
                        }
                        return Ok(());
                    }
                    let dry = [(0, 1, 0), (1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1)]
                        .iter()
                        .all(|d| {
                            !self
                                .world
                                .is_fluid(roof.0 + d.0, roof.1 + d.1, roof.2 + d.2)
                        });
                    // (rock of the area too, as on every way it digs. The bot stood under it, waiting to jump, until its
                    // section was taken back, and the next one could not fill the cell it stood in: S1 End Portal)
                    let ours = in_any_box(&self.dry.area, roof.0, roof.1, roof.2)
                        && !self.world.is_kept(roof.0, roof.1, roof.2);
                    if dry && (holes.contains(&roof) || ours) {
                        return self.job_dig(tx, roof).await;
                    }
                    self.job().later.insert(cell, now + 60);
                    self.step_aside();
                    return Ok(());
                }
                // (in a dry hole it is the jump that puts the block under its feet)
                let over = (cell.0, cell.2) == (feet.0, feet.2)
                    && cell.1 > feet.1
                    && !self.world.is_solid(feet.0, feet.1, feet.2);
                if !drain && !self.stepper.in_water && over {
                    // (over the cell it stands in no jump is high enough: the one under its feet first)
                    self.climb(tx).await?;
                } else if self.stepper.in_water
                    && !drain
                    && walled(&self.world, self.pose.block_pos())
                {
                    // (afloat in a hole one wide there is no jump and no stepping aside: up with the fill)
                    self.climb(tx).await?;
                } else if self.stepper.in_water
                    || !self.stepper.on_ground && self.world.is_fluid(cell.0, cell.1, cell.2)
                {
                    self.job().later.insert(cell, now + 60);
                    self.step_aside();
                }
            }
            PlaceOutcome::NoBlocks if self.fetch_drop_for_blocks() => {}
            PlaceOutcome::NoBlocks if !drain && self.far_off() => {
                return self
                    .hand_over(tx, block.as_deref().unwrap_or("blocks"), left)
                    .await;
            }
            PlaceOutcome::NoBlocks => {
                let need = match &block {
                    Some(b) => vec![(
                        b.strip_prefix("minecraft:").unwrap_or(b).to_owned(),
                        self.load_of(left.min(1280)),
                    )],
                    None => self.filler_need(),
                };
                if !self.job_fetch(need) {
                    let what = block.unwrap_or_else(|| "blocks".into());
                    return self
                        .finish_job(
                            tx,
                            "DEFERRED",
                            format!("supplies short: out of {what}, {left} fluid cell(s) left"),
                        )
                        .await;
                }
            }
            PlaceOutcome::Cooldown => {}
        }
        Ok(())
    }

    /// Water under rock is closed from the top: the highest cell in reach first, else the cell the bot is digging down
    /// to, else the top of `cell`'s column. Bottom up, the bot had to get to the floor of a flooded cave, and the way it
    /// tried led down through the lake beside it (S1 Airport: nine drowned at one pocket). Water under the sky: `cell`.
    fn rock_target(&mut self, boxes: &[Box3], cell: Pos) -> Pos {
        self.may_dig_out();
        let now = self.tick_num;
        let eye = [self.pose.xyz[0], self.pose.xyz[1] + 1.62, self.pose.xyz[2]];
        let j = &self.active_lease.as_ref().unwrap().job;
        let usable = |c: Pos| {
            !j.skipped.contains_key(&c)
                && j.later.get(&c).is_none_or(|t| *t <= now)
                && self.world.is_fluid(c.0, c.1, c.2)
                && !j.leaves(&self.world, c)
        };
        let near = cells(boxes)
            .filter(|&c| {
                dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= 7.0
                    && usable(c)
                    && !body_in(self.pose.xyz, c)
            })
            .filter(|c| {
                self.world
                    .find_place_support(c.0, c.1, c.2)
                    .is_some_and(|(s, _)| {
                        dist_to_block(eye[0], eye[1], eye[2], s.0, s.1, s.2) <= dig_reach()
                    })
            })
            .filter(|&c| under_rock(&self.world, c).is_some())
            .max_by_key(|c| (c.1, *c));
        if let Some(c) = near {
            return c;
        }
        // (the top of a cave lake has air over it and water round it: nothing to build against, and no way was planned there)
        let held = |c: Pos| usable(c) && self.world.find_place_support(c.0, c.1, c.2).is_some();
        // (a hole left in the fill holds no fluid: its way was planned anew every tick, and the bot never took a step)
        let hole = |c: Pos| {
            c == cell
                && !j.skipped.contains_key(&c)
                && !self.world.is_solid(c.0, c.1, c.2)
                && self.world.find_place_support(c.0, c.1, c.2).is_some()
        };
        if let Some(c) = j.shaft.filter(|&c| held(c) || hole(c)) {
            return c;
        }
        // (in a hole in the ground the way to water under the sky is dug too)
        let top = under_rock(&self.world, cell);
        let next = match top.filter(|&c| held(c) && in_any_box(&j.area, c.0, c.1, c.2)) {
            Some(c) => Some(c),
            None => {
                (top.is_some() || walled(&self.world, self.grounded_block_pos())).then_some(cell)
            }
        };
        let area = j.area.clone();
        self.job().shaft = next;
        self.dry = DryWay {
            area,
            shut: std::mem::take(&mut self.dry.shut),
            tick: now,
            ..DryWay::default()
        };
        next.unwrap_or(cell)
    }

    /// To water under rock: along a dry way, dug where it must be. None: this is no such cell. True: there is no such way.
    async fn step_shaft(&mut self, tx: &mut WireWriter, cell: Pos) -> Result<Option<bool>> {
        if self.job().shaft != Some(cell) {
            return Ok(None);
        }
        let Some((sup, _)) = self.world.find_place_support(cell.0, cell.1, cell.2) else {
            return Ok(None);
        };
        let here = self.grounded_block_pos();
        // work under rock is done from the dry side (in shallow running water the eyes are over it: the air says so)
        if self.air_supply < 280
            && self.world.is_water(here.0, here.1 + 1, here.2)
            && self.go_to_air()
        {
            return Ok(Some(false));
        }
        if self.follow_way(tx).await? {
            return Ok(Some(false));
        }
        if self.dry.tries > 8 {
            return Ok(Some(true));
        }
        let (start, pillar) = self.way_start(here);
        let reach = if self.mob_in_cell(cell).is_some() {
            HIT_REACH
        } else {
            dig_reach() - 0.4
        };
        let bridge = self.job().hung.contains(&cell);
        let plan = |from: Pos| {
            way_to_water(
                &self.world,
                &self.dry.area,
                self,
                from,
                cell,
                sup,
                reach,
                pillar,
                bridge,
            )
        };
        // (afloat or in a jump there was no way from where it was, but one from the floor two below: the bot gave up every
        // cell of a flooded cave, one a second. S1 Airport)
        let way = plan(start).or_else(|| {
            if self.stepper.on_ground && !self.stepper.in_water {
                None
            } else {
                column_ends(&self.world, start)
                    .into_iter()
                    .find_map(|(from, mut rise)| {
                        rise.extend(plan(from)?);
                        Some(rise)
                    })
            }
        });
        Ok(Some(!self.take_way(way, [cell.0, cell.1, cell.2], here)))
    }

    /// Under water: the way to air, at once. False when there is none, or the head is out already.
    fn go_to_air(&mut self) -> bool {
        if self.to_air && self.stepper.has_path() {
            return true;
        }
        let way =
            movement::path_to_air(&self.world, self.pose.block_pos()).filter(|w| !w.is_empty());
        if let Some(way) = way {
            self.stepper.set_path(way);
            self.path_target = None;
            self.to_air = true;
            return true;
        }
        false
    }

    fn way_start(&self, here: Pos) -> (Pos, bool) {
        let start = if self.world.is_solid(here.0, here.1, here.2) {
            nearest_standable(&self.world, here)
        } else {
            here
        };
        (start, self.inv.has_placeable_block(None))
    }

    fn take_way(&mut self, way: Option<Vec<Pos>>, to: [i32; 3], here: Pos) -> bool {
        crate::ledger::emit(
            json!({"event":"dry_way","worker":self.name,"cell":to,"here":[here.0,here.1,here.2],
            "steps":way.as_ref().map(Vec::len),"to":way.as_ref().and_then(|w| w.last()).map(|c| [c.0,c.1,c.2])}),
        );
        self.dry.tries += 1;
        self.dry.tick = self.tick_num;
        let Some(way) = way else { return false };
        self.stepper.clear_path();
        if way.is_empty() {
            // in the right cell, but at its edge
            self.stepper.set_path(vec![here]);
            self.path_target = None;
        }
        self.dry.cells = way.into();
        true
    }

    /// The area of its job is where it may dig a way out.
    pub(super) fn may_dig_out(&mut self) {
        if self.dry.area.is_empty() {
            self.dry.area = self.job().area.clone();
        }
    }

    /// Down under rock where the bot dug itself in, with no way to walk out: it digs one. True while it does. (Bots that
    /// went for more dirt from the bottom of a shaft stood there until the trip ran out: S1 Airport.)
    /// Whether the bot stands in the area a job digs dry, not on its open ground.
    pub(super) fn shut_in(&self) -> bool {
        let here = self.grounded_block_pos();
        in_any_box(&self.dry.area, here.0, here.1, here.2)
            && !in_the_open(&self.world, &self.dry.area, here)
    }

    pub(super) async fn step_way_out(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let here = self.grounded_block_pos();
        let now = self.tick_num;
        if !self.dry.out {
            if now < self.dry.look
                || ![-8, 0, 8].iter().any(|dx| {
                    [-8, 0, 8]
                        .iter()
                        .any(|dz| in_any_box(&self.dry.area, here.0 + dx, here.1, here.2 + dz))
                })
            {
                return Ok(false);
            }
            self.dry.look = now + 40;
            if in_the_open(&self.world, &self.dry.area, here) {
                return Ok(false);
            }
            let world = &self.world;
            let open = |x, y, z| in_the_open(world, &self.dry.area, (x, y, z));
            let walk = movement::find_path(
                world,
                nearest_standable(world, here),
                open,
                |_, _, _| 0,
                TRAVEL_NODES,
            );
            if walk.is_some_and(|w| w.last().is_none_or(|c| open(c.0, c.1, c.2))) {
                return Ok(false);
            }
            self.dry.out = true;
            self.dry.work = None;
            self.dry.tries = 0;
            self.dry.cells.clear();
        }
        if in_the_open(&self.world, &self.dry.area, here)
            && (self.stepper.on_ground || self.stepper.in_water)
        {
            self.dry.out = false;
            self.dry.cells.clear();
            return Ok(false);
        }
        if now < self.dry.up {
            if self.straight_up(tx, here).await? {
                return Ok(true);
            }
            self.dry.up = 0;
        }
        if self.follow_way(tx).await? {
            return Ok(true);
        }
        let (start, pillar) = self.way_start(here);
        let plan = |from: Pos| way_out(&self.world, &self.dry.area, self, from, pillar);
        let way = plan(start).or_else(|| {
            if self.stepper.on_ground && !self.stepper.in_water {
                None
            } else {
                column_ends(&self.world, start)
                    .into_iter()
                    .find_map(|(from, mut rise)| {
                        rise.extend(plan(from)?);
                        Some(rise)
                    })
            }
        });
        // (in a water hole two wide the fill had closed over, with water behind every block: five bots went round in it
        // until their trips ran out. S1 Airport)
        if way.is_none() && self.stepper.in_water && self.can_go_up(here) {
            crate::ledger::emit(
                json!({"event":"straight_up","worker":self.name,"pos":self.pose.xyz,"trip":self.trip.is_some()}),
            );
            self.stepper.clear_path();
            self.dry.up = now + 1200;
            return self.straight_up(tx, here).await;
        }
        if self.dry.tries > 8 || !self.take_way(way, [here.0, here.1 + 160, here.2], here) {
            self.dry.out = false;
            self.dry.look = now + 400;
            return Ok(false);
        }
        Ok(true)
    }

    /// The block over its head may be dug although it is wet: in the job's area, and no lava behind it.
    fn can_go_up(&self, here: Pos) -> bool {
        let roof = (here.0, here.1 + 2, here.2);
        may_dig_wet(&self.world, &self.dry.area, roof)
    }

    /// Up its own column: the block over its head dug, one under its feet. False: that is not to be dug.
    async fn straight_up(&mut self, tx: &mut WireWriter, here: Pos) -> Result<bool> {
        let roof = (here.0, here.1 + 2, here.2);
        if !self.world.is_solid(roof.0, roof.1, roof.2) {
            self.climb(tx).await?;
            return Ok(true);
        }
        if !self.can_go_up(here) {
            return Ok(false);
        }
        self.dig_up(tx, roof).await?;
        Ok(true)
    }

    /// The next step of the planned way. False when there is none from here.
    async fn follow_way(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let now = self.tick_num;
        let here = self.grounded_block_pos();
        let steady = self.stepper.on_ground || self.stepper.in_water;
        if self.dry.cells.front() == Some(&here) && steady {
            self.dry.cells.pop_front();
            self.dry.tick = now;
        }
        if now > self.dry.tick + 300 {
            self.dry.cells.clear();
        }
        let next = self.dry.cells.front().copied();
        let near = |n: &Pos| {
            (n.0 - here.0).abs() + (n.2 - here.2).abs() <= 1 && (-4..=1).contains(&(n.1 - here.1))
        };
        let Some(n) = next.filter(near) else {
            return Ok(!steady);
        };
        // the block begun is finished first (afloat, the feet's cell changes with every wave, and the block to dig with it:
        // each dig broke off the other)
        let begun = self.pending_break.as_ref().map(|p| p.pos).filter(|p| {
            self.world.is_solid(p.0, p.1, p.2)
                && (p.0 - here.0).abs() + (p.2 - here.2).abs() <= 1
                && (-1..=3).contains(&(p.1 - here.1))
        });
        if let Some(c) = begun {
            self.dig_way(tx, c).await?;
            return Ok(true);
        }
        if (n.0, n.2) == (here.0, here.2)
            && n.1 > here.1
            && !self.world.is_water(here.0, here.1, here.2)
        {
            // up: a block under the feet, in the air too
            let over = (here.0, here.1 + 2, here.2);
            if self.world.is_solid(over.0, over.1, over.2) {
                self.dig_way(tx, over).await?;
                return Ok(true);
            }
            // (24 blocks under one bot were refused in half a minute, and it went on until its section was over: sea-01)
            // (only what was refused: with those it took counted too, no bot got up from a cell any more in which it had put a
            // block seven times. S1 End Portal, three of 16 bots)
            let tries = self.refused_here(here);
            if let Some((id, name)) = self.mob_in_cell(here).filter(|_| tries > 1) {
                self.strike(tx, id, name, here).await?;
                return Ok(true);
            }
            if tries > MAX_TRIES {
                self.dry.cells.clear();
                return Ok(true);
            }
            match self.try_place_block_opts(tx, here, None, false).await? {
                PlaceOutcome::NoBlocks | PlaceOutcome::NoSupport => self.dry.cells.clear(),
                _ => {}
            }
            return Ok(true);
        }
        if !steady || self.stepper.has_path() {
            return Ok(true);
        }
        let mut dig = Vec::new();
        if (n.0, n.2) == (here.0, here.2) {
            if n.1 < here.1 {
                dig.push((here.0, here.1 - 1, here.2));
            } else {
                // (afloat under a roof: a bot swam against one for four and a half minutes. S1 Airport)
                dig.push((here.0, here.1 + 2, here.2));
            }
        } else {
            if n.1 > here.1 {
                dig.push((here.0, here.1 + 2, here.2));
            }
            let y = n.1.max(here.1);
            dig.extend([(n.0, y + 1, n.2), (n.0, y, n.2)]);
        }
        let step = (n.0, n.1 - 1, n.2);
        if let Some(&c) = dig.iter().find(|c| self.world.is_solid(c.0, c.1, c.2)) {
            self.dig_way(tx, c).await?;
        } else if (n.0, n.2) != (here.0, here.2)
            && self.world.is_passable(step.0, step.1, step.2)
            && !self.world.is_fluid(n.0, n.1, n.2)
            && !self.world.is_fluid(step.0, step.1, step.2)
        {
            // a step against the wall, on the way down it
            if matches!(
                self.try_place_block_opts(tx, step, None, false).await?,
                PlaceOutcome::NoBlocks | PlaceOutcome::NoSupport | PlaceOutcome::TooFar
            ) {
                self.dry.cells.clear();
            }
        } else if self
            .pending_places
            .iter()
            .any(|p| p.target == step || p.target == (here.0, here.1 - 1, here.2))
        {
            // not onto a step the server has not answered for: refused by a server far behind, it was air, and the bot fell
            // to the bottom of the pit
        } else {
            self.stepper.set_path(vec![n]);
            self.path_target = None;
        }
        Ok(true)
    }

    /// The bot stands on `under`, high up, with nothing below it: a block goes under that one, and with `under` dug the bot
    /// comes down by one and nothing stays behind. True while the block is on its way; the server has taken it when it is
    /// solid and no longer pending.
    pub(super) async fn step_lower(&mut self, tx: &mut WireWriter, under: Pos) -> Result<bool> {
        let below = (under.0, under.1 - 1, under.2);
        if self.pending_places.iter().any(|p| p.target == below) {
            return Ok(true);
        }
        let tries = match self.dry.lower {
            Some((c, n)) if c == under => n + 1,
            _ => 0,
        };
        self.dry.lower = Some((under, tries));
        if tries > 100 {
            return Ok(false);
        }
        Ok(!matches!(
            self.try_place_block_opts(tx, below, None, false).await?,
            PlaceOutcome::NoBlocks | PlaceOutcome::NoSupport | PlaceOutcome::TooFar
        ))
    }

    /// The block under its feet, while it comes down with it (`step_lower`).
    pub(super) fn lowering(&self) -> Option<Pos> {
        let here = self.pose.block_pos();
        self.dry
            .lower
            .map(|l| l.0)
            .filter(|u| *u == (here.0, here.1 - 1, here.2) && self.world.is_solid(u.0, u.1, u.2))
    }

    /// Waiting for work on a block with nothing under it: down to the ground, block by block. True while it does.
    /// (Nobody dug the block from under it, and the section it was in failed: S1 Airport.)
    pub(super) async fn step_off_island(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let here = self.grounded_block_pos();
        let under = (here.0, here.1 - 1, here.2);
        if !self.stepper.on_ground || self.stepper.has_path() || self.tick_num < self.dry.look {
            return Ok(false);
        }
        self.come_down(tx, under).await
    }

    /// The same for one with work it has no way to. (It had dug away all round the block it stood on, 16 over the floor of the
    /// pit, and gave up one block of its section after the other for 4 minutes. S1 Airport)
    pub(super) async fn step_off_work_island(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let here = self.grounded_block_pos();
        let under = (here.0, here.1 - 1, here.2);
        if !on_the_way_down(self.dry.off, under) && !self.dry.none {
            return Ok(false);
        }
        if !self.stepper.on_ground {
            return Ok(on_the_way_down(self.dry.off, under));
        }
        self.stepper.clear_path();
        self.path_target = None;
        let down = self.come_down(tx, under).await?;
        if !down {
            self.dry.off = None;
            self.dry.none = false;
        }
        Ok(down)
    }

    async fn come_down(&mut self, tx: &mut WireWriter, under: Pos) -> Result<bool> {
        if open_cost(&self.world, &self.dry.area, self, under).is_none_or(|c| c == 0) {
            return Ok(false);
        }
        if super::would_fall(&self.world, self.pose.xyz, under, super::NO_HARM) {
            if self.step_lower(tx, under).await? {
                self.dry.off = Some(under);
                return Ok(true);
            }
            self.dry.look = self.tick_num + 200;
            self.dry.lower = None;
            return Ok(false);
        }
        if self.dry.off != Some(under) {
            return Ok(false);
        }
        if !self
            .pending_places
            .iter()
            .any(|p| p.target == (under.0, under.1 - 1, under.2))
        {
            self.dig_way(tx, under).await?;
        }
        Ok(true)
    }

    /// Clear work that is out of reach with no way to walk: the bot is afloat behind the wall round the pit, or at the
    /// pit's bottom under water that has to be closed 10 higher up. True while it is on its way to where `sup` is in reach.
    pub(super) async fn step_work_way(&mut self, tx: &mut WireWriter, sup: Pos) -> Result<bool> {
        if self
            .active_lease
            .as_ref()
            .is_some_and(|l| l.tunnel.is_some())
        {
            return Ok(false);
        }
        if self.dry.work != Some(sup) {
            self.dry.work = Some(sup);
            self.dry.cells.clear();
            self.dry.tries = 0;
        }
        // (given up: not a word more, in the air either. The pillar that comes next jumped, this waited for it to land, and the
        // bot jumped on the spot for 50 minutes without putting a block down. S1 End Portal)
        if self.dry.cells.is_empty() && (self.dry.tries > 4 || self.tick_num < self.dry.look) {
            return Ok(false);
        }
        if self.follow_way(tx).await? {
            return Ok(true);
        }
        if self.dry.tries > 4 {
            self.dry.cells.clear();
            return Ok(false);
        }
        let here = self.grounded_block_pos();
        let (start, pillar) = self.way_start(here);
        let way = way_to_work(&self.world, &self.dry.area, self, start, sup, pillar);
        self.dry.none = way.is_none();
        if !self.take_way(way, [sup.0, sup.1, sup.2], here) {
            self.dry.look = self.tick_num + 100;
            return Ok(false);
        }
        Ok(true)
    }

    /// Not on open ground from which it walks off.
    pub(super) fn under_cover(&self) -> bool {
        !in_the_open(&self.world, &self.dry.area, self.grounded_block_pos())
    }

    /// `step_work_way` has given up on where it was to go.
    pub(super) fn no_work_way(&self) -> bool {
        self.dry.tries > 4
    }

    /// The way under way for clear work, a tick further. False when there is none.
    pub(super) async fn step_on_work_way(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let Some(sup) = self
            .dry
            .work
            .filter(|_| !self.dry.cells.is_empty() && !self.dry.out)
        else {
            return Ok(false);
        };
        self.step_work_way(tx, sup).await
    }

    /// Where clear work may dig its own way.
    pub(super) fn set_way_area(&mut self, area: Vec<Box3>) {
        if self.dry.area != area {
            self.dry = DryWay {
                area,
                ..DryWay::default()
            };
        }
    }

    /// One block out of a `dry_way`; one that will not go is kept off the next way.
    async fn dig_way(&mut self, tx: &mut WireWriter, c: Pos) -> Result<()> {
        if self.drops_a_bot(c) {
            return Ok(());
        }
        if matches!(
            self.drive_break(tx, c).await?,
            DigResult::Unbreakable | DigResult::Wet | DigResult::OutOfReach
        ) {
            self.dry.shut.insert(c);
            self.dry.cells.clear();
        }
        Ok(())
    }

    /// A block in `c` takes a bot with its head under water its last way to air. True: this bot, false: another one.
    fn shuts_in(&mut self, c: Pos) -> Option<bool> {
        let before = self
            .world
            .get_block(c.0, c.1, c.2)
            .filter(|_| self.world.is_water(c.0, c.1, c.2))?;
        let me = self.pose.xyz;
        let mut wet: Vec<(bool, Pos)> = vec![(true, self.pose.block_pos())];
        if let Ok(all) = bot_positions().lock() {
            wet.extend(all.iter().filter(|(n, _)| **n != self.name).map(|(_, p)| {
                (
                    false,
                    (
                        p[0].floor() as i32,
                        p[1].floor() as i32,
                        p[2].floor() as i32,
                    ),
                )
            }));
        }
        wet.retain(|(_, p)| {
            (f64::from(p.0) - me[0]).abs() < 24.0
                && (f64::from(p.2) - me[2]).abs() < 24.0
                && self.world.is_water(p.0, p.1 + 1, p.2)
        });
        // (one that has no way as it is loses none)
        wet.retain(|w| movement::path_to_air(&self.world, w.1).is_some());
        if wet.is_empty() {
            return None;
        }
        self.world.set_block(
            c.0,
            c.1,
            c.2,
            registry::find_block_by_name("dirt").map_or(1, |b| b.start_id),
        );
        let shut = wet
            .into_iter()
            .find(|w| movement::path_to_air(&self.world, w.1).is_none())
            .map(|w| w.0);
        self.world.set_block(c.0, c.1, c.2, before);
        shut
    }

    /// A mob in `c`: the server puts no block there. A fish in the last water of a hole kept it open.
    pub(super) fn mob_in_cell(&self, c: Pos) -> Option<(i32, &'static str)> {
        self.entities
            .by_id
            .values()
            .find(|e| {
                let at = |i: usize, c: i32, half: f64| {
                    (e.xyz[i] - f64::from(c) - 0.5).abs() < 0.5 + half
                };
                (e.is_hostile || crate::entities::is_fish(e.name))
                    && at(0, c.0, 0.4)
                    && at(2, c.2, 0.4)
                    && (-0.8..1.0).contains(&(e.xyz[1] - f64::from(c.1)))
            })
            .map(|e| (e.id, e.name))
    }

    /// Hit the mob in `c`, from near enough. True while there is one and the bot is at it.
    pub(super) async fn hit_in_cell(&mut self, tx: &mut WireWriter, c: Pos) -> Result<bool> {
        let Some((id, name)) = self.mob_in_cell(c) else {
            return Ok(false);
        };
        let p = self.pose.xyz;
        if dist_to_block(p[0], p[1] + 1.62, p[2], c.0, c.1, c.2) > HIT_REACH + 0.3 {
            // (a fish stayed in a cell the bot had no way to: it stood 5 blocks off for 4 minutes, until its section was taken
            // back. After 20 s another cell)
            let now = self.tick_num;
            if let Some(m) = given_up_on(&mut self.job().mob_at, c, now) {
                crate::ledger::emit(
                    json!({"event":"mob_in_cell","worker":self.name,"mob":name,"cell":[c.0,c.1,c.2],"pos":p,"ticks":m}),
                );
                self.job().later.insert(c, now + 400);
                self.job().shaft = None;
                return Ok(true);
            }
            if self.job().shaft != Some(c) {
                self.job().shaft = Some(c);
                self.dry.cells.clear();
                self.dry.tries = 0;
            }
            if self.step_shaft(tx, c).await? == Some(true) {
                self.job_skip(c, "a mob in it");
            }
        } else {
            self.strike(tx, id, name, c).await?;
        }
        Ok(true)
    }

    /// A blow at the mob in `c`, when the last one is long enough ago.
    async fn strike(&mut self, tx: &mut WireWriter, id: i32, name: &str, c: Pos) -> Result<()> {
        if self.tick_num < self.lease_attack_tick + 13 {
            return Ok(());
        }
        if let Some(weapon) = self.inv.best_weapon() {
            self.select_slot_choice(tx, weapon).await?;
        }
        crate::ledger::emit(
            json!({"event":"hit_in_cell","worker":self.name,"mob":name,"cell":[c.0,c.1,c.2]}),
        );
        tx.send(SB_ATTACK, &encode_attack(id)).await?;
        tx.send(SB_PUNCH, &[]).await?;
        self.lease_attack_tick = self.tick_num;
        Ok(())
    }

    /// Out of the water to the nearest dry ground, for a bot with nothing to do: floating in a hole it kept the last cell
    /// of a fill from being filled.
    pub(super) fn leave_water(&mut self) {
        if !self.stepper.in_water || self.stepper.has_path() || self.tick_num % 20 != 0 {
            return;
        }
        let world = &self.world;
        let dry = |x, y, z| movement::is_standable_dry(world, x, y, z) && !world.is_fluid(x, y, z);
        let start = nearest_standable(world, self.pose.block_pos());
        if let Some(way) = movement::find_path(world, start, dry, |_, _, _| 0, TRAVEL_NODES) {
            self.stepper.set_path(way);
            self.path_target = None;
        }
    }

    /// The cell holds what the schematic wants there. (A pillar block in the neighbour's wall that was the right one:
    /// the neighbour's section counted it as built, and it must not be taken down again.)
    fn as_planned(&self, c: Pos) -> bool {
        let want = self
            .world
            .built
            .as_ref()
            .and_then(|p| p.cells.get(&c).copied());
        want.zip(self.world.get_block(c.0, c.1, c.2))
            .is_some_and(|(want, state)| schem::same(state, want))
    }

    /// No fluid left, but holes of air the bot does not get at: a few are no matter, more are for the next one.
    async fn holes_left(&mut self, tx: &mut WireWriter, n: usize) -> Result<()> {
        let outcome = if n <= FEW_HOLES { "DONE" } else { "DEFERRED" };
        self.finish_job(tx, outcome, format!("filled, {n} hole(s) of air left"))
            .await
    }

    /// `n` has not gone down for that long.
    fn no_fewer(&mut self, of: &'static str, n: usize, now: u64, ticks: u64) -> bool {
        no_fewer(&mut self.job().fewer, of, n, now, ticks)
    }

    /// The highest pillar or step this bot built nearby: taken down when the work is done.
    fn next_teardown(&self) -> Option<Pos> {
        let feet = self.pose.block_pos();
        let j = &self.active_lease.as_ref()?.job;
        self.world
            .own_placed
            .iter()
            .filter(|c| {
                !j.skipped.contains_key(c)
                    && self.world.is_solid(c.0, c.1, c.2)
                    && !self.world.is_kept(c.0, c.1, c.2)
                    && !self.as_planned(**c)
                    && (c.0 - feet.0).abs() <= 24
                    && (c.2 - feet.2).abs() <= 24
            })
            .max_by_key(|c| (c.1, **c))
            .copied()
    }

    /// To the nearest cell beside this one the bot can stand in.
    fn step_aside(&mut self) {
        if self.stepper.has_path() {
            return;
        }
        let f = self.pose.block_pos();
        let next = [1, 0, -1].into_iter().find_map(|dy| {
            [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .map(|(dx, dz)| (f.0 + dx, f.1 + dy, f.2 + dz))
                .find(|c| is_standable(&self.world, c.0, c.1, c.2))
        });
        if let Some(c) = next {
            self.stepper.set_path(vec![c]);
            self.path_target = None;
        }
    }

    // ------------------------------------------------------------------------------------------- FLOOD

    /// Close the area's open sides and floor with blocks, then fill it with water sources from the bottom up: every
    /// second cell by bucket, the ones between fill themselves. Locked land and protected areas stay as they are: no water
    /// is poured there or where it would run in, and none is taken from there.
    async fn step_flood(&mut self, tx: &mut WireWriter, boxes: &[Box3]) -> Result<()> {
        let now = self.tick_num;
        if now < self.job().wait_until {
            return Ok(());
        }
        let area = self.job().area.clone();
        // this bot's own pillars in the area are no part of it
        let mine = self
            .world
            .own_placed
            .iter()
            .find(|c| in_any_box(&area, c.0, c.1, c.2) && self.world.is_solid(c.0, c.1, c.2))
            .copied();
        if let Some(c) = mine.filter(|c| !self.job().skipped.contains_key(c)) {
            return self.job_dig(tx, c).await;
        }
        if let Some(c) = runs_into_protected(&self.world, boxes, &area) {
            let why = format!(
                "no water poured: it would run into locked or protected land at {} {} {}",
                c.0, c.1, c.2
            );
            return self.finish_job(tx, "DEFERRED", why).await;
        }
        let holes = leaks(&self.world, boxes, &area);
        if !holes.is_empty() {
            return self.step_seal(tx, holes).await;
        }
        let layer = flood_layer(&self.world, boxes);
        if layer.is_empty() {
            if let Some(c) = self.next_teardown() {
                return self.job_dig(tx, c).await;
            }
            if self.job().calm_since.get_or_insert(now).saturating_add(20) <= now {
                let dry = cells(boxes).filter(|c| to_flood(&self.world, *c)).count();
                if dry > 0 {
                    return self
                        .finish_job(
                            tx,
                            "DEFERRED",
                            format!("{dry} cell(s) not flooded: locked or protected land"),
                        )
                        .await;
                }
                return self.finish_job(tx, "DONE", "flooded".into()).await;
            }
            return Ok(());
        }
        self.job().calm_since = None;
        // the layers count from the top one, so a finished layer is progress however wide the next one is
        let top = boxes.iter().map(|b| b.top).max().unwrap_or(0);
        self.job_left((top - layer[0].1) as usize * 100_000 + layer.len());

        let me = self.pose.xyz;
        let dist = |c: &Pos| {
            (f64::from(c.0) + 0.5 - me[0]).powi(2) + (f64::from(c.2) + 0.5 - me[2]).powi(2)
        };
        let j = &self.active_lease.as_ref().unwrap().job;
        let open: Vec<Pos> = layer
            .iter()
            .copied()
            .filter(|c| !j.skipped.contains_key(c))
            .collect();
        // over water only the cells along the walls have something to pour against: the water spreads in from there
        let walls: Vec<Pos> = open
            .iter()
            .copied()
            .filter(|c| can_pour(&self.world, *c))
            .collect();
        let even: Vec<Pos> = walls
            .iter()
            .copied()
            .filter(|c| (c.0 + c.2).rem_euclid(2) == 0)
            .collect();
        // (the ones between: two seconds to fill by themselves, then by bucket as well)
        let spread = open.iter().any(|c| self.world.is_water(c.0, c.1, c.2));
        let still = self.stall_job(open.len());
        if (even.is_empty() && spread && still < 40)
            || (walls.is_empty() && !open.is_empty() && still < 200)
        {
            return Ok(());
        }
        let cand = if even.is_empty() { &walls } else { &even };
        let Some(cell) = cand
            .iter()
            .copied()
            .min_by(|a, b| dist(a).total_cmp(&dist(b)).then(a.cmp(b)))
        else {
            let (n, mut why) = (layer.len(), self.skip_reasons());
            if why.is_empty() {
                why = "no wall to pour against".into();
            }
            return self
                .finish_job(
                    tx,
                    "DEFERRED",
                    format!("{n} cell(s) of layer {} not flooded: {why}", layer[0].1),
                )
                .await;
        };
        // a plant in the cell is dug out first
        if !self.world.is_air(cell.0, cell.1, cell.2)
            && !self.world.is_fluid(cell.0, cell.1, cell.2)
        {
            return self.job_dig(tx, cell).await;
        }
        if let Some(full) = self.inv.find_item_named("water_bucket") {
            let eye = [me[0], me[1] + 1.62, me[2]];
            if let Some(aim) = pour_aim(&self.world, eye, cell) {
                self.stepper.clear_path();
                if !self.use_bucket(tx, full, eye, aim).await? {
                    return Ok(());
                }
                let tries = self.job().tries.entry(cell).or_default();
                *tries += 1;
                if *tries > MAX_TRIES {
                    self.job_skip(cell, "refused the water");
                }
            } else if self
                .job_walk(tx, cell, |w, eye, _| pour_aim(w, eye, cell).is_some())
                .await?
            {
                self.job_skip(cell, "out of sight or reach");
            }
            return Ok(());
        }
        // empty buckets are filled where the water comes back
        if let Some(empty) = self.inv.find_item_named("bucket") {
            let f = self.pose.block_pos();
            let mut wells: Vec<Pos> = Vec::new();
            for y in f.1 - 6..=f.1 + 3 {
                for z in f.2 - 20..=f.2 + 20 {
                    for x in f.0 - 20..=f.0 + 20 {
                        if refills(&self.world, (x, y, z))
                            && !self.world.is_protected(x, y, z)
                            && self.world.is_air(x, y + 1, z)
                            && !self.job().skipped.contains_key(&(x, y, z))
                        {
                            wells.push((x, y, z));
                        }
                    }
                }
            }
            let stick = self.chase.map(|c| c.0).filter(|c| wells.contains(c));
            if let Some(well) =
                stick.or_else(|| wells.into_iter().min_by(|a, b| dist(a).total_cmp(&dist(b))))
            {
                let eye = [me[0], me[1] + 1.62, me[2]];
                if let Some(aim) = scoop_aim(&self.world, eye, well) {
                    self.stepper.clear_path();
                    if !self.use_bucket(tx, empty, eye, aim).await? {
                        return Ok(());
                    }
                    let tries = self.job().tries.entry(well).or_default();
                    *tries += 1;
                    if *tries > 200 {
                        self.job_skip(well, "water source(s) that cannot be scooped");
                    }
                } else if self
                    .job_walk(tx, well, |w, eye, _| scoop_aim(w, eye, well).is_some())
                    .await?
                {
                    self.job_skip(well, "water source(s) out of reach");
                }
                return Ok(());
            }
        }
        // the poured cells need a second or two to join up into a source that refills
        let (poured, water) = (
            self.job().wait_until,
            layer.iter().any(|c| self.world.is_water(c.0, c.1, c.2)),
        );
        if water && poured > 0 && now < poured + 60 && self.inv.find_item_named("bucket").is_some()
        {
            return Ok(());
        }
        if !self.job_fetch(vec![("water_bucket".to_owned(), 2)]) {
            return self
                .finish_job(
                    tx,
                    "DEFERRED",
                    "supplies short: no full bucket and no water source nearby".into(),
                )
                .await;
        }
        Ok(())
    }

    /// Ticks since the number of open cells last changed.
    fn stall_job(&mut self, open: usize) -> u64 {
        let key = (open as i32, i32::MIN, 0);
        match self.job().clicked {
            Some((k, _, since)) if k == key => self.tick_num - since,
            _ => {
                let now = self.tick_num;
                self.job().clicked = Some((key, 0, now));
                0
            }
        }
    }

    async fn use_bucket(
        &mut self,
        tx: &mut WireWriter,
        slot: SlotChoice,
        eye: [f64; 3],
        aim: [f64; 3],
    ) -> Result<bool> {
        // the server aims from where the last tick's packet put the bot: still falling or walking, the ray went
        // somewhere else and the water landed in the wrong cell
        let (at, now) = (self.pose.xyz, self.tick_num);
        let (was, since) = self.job().steady.unwrap_or(([f64::NAN; 3], now));
        let still = (0..3).all(|i| (at[i] - was[i]).abs() < 0.02);
        // (a current keeps pushing: click after a second anyway)
        if !still && now < since + 20 {
            self.job().steady = Some((at, since));
            return Ok(false);
        }
        self.job().steady = None;
        self.select_slot_choice(tx, slot).await?;
        let (yaw, pitch) = look_at(eye[0], eye[1], eye[2], aim[0], aim[1], aim[2]);
        self.pose.angles = [yaw, pitch];
        self.block_seq += 1;
        if self.trace_clicks {
            crate::ledger::emit(
                json!({"event":"bucket_click","worker":self.name,"full":self.inv.count_item_named("water_bucket"),"aim":aim,"pos":self.pose.xyz}),
            );
        }
        tx.send(SB_USE_ITEM, &encode_use_item(0, self.block_seq, yaw, pitch))
            .await?;
        // the answer (the water and the changed bucket) comes within a few ticks
        self.job().wait_until = self.tick_num + 8;
        Ok(true)
    }

    async fn step_seal(&mut self, tx: &mut WireWriter, holes: Vec<Pos>) -> Result<()> {
        let now = self.tick_num;
        self.job_left(usize::MAX / 2 + holes.len());
        let me = self.pose.xyz;
        let j = &self.active_lease.as_ref().unwrap().job;
        let next = holes
            .iter()
            .copied()
            .filter(|c| {
                !j.skipped.contains_key(c)
                    && j.later.get(c).is_none_or(|t| *t <= now)
                    && self.world.find_place_support(c.0, c.1, c.2).is_some()
            })
            .min_by_key(|c| {
                ((f64::from(c.0) - me[0]).powi(2)
                    + (f64::from(c.1) - me[1]).powi(2)
                    + (f64::from(c.2) - me[2]).powi(2)) as i64
            });
        let Some(c) = next else {
            if j.later.values().any(|t| *t > now) || !self.pending_places.is_empty() {
                return Ok(());
            }
            let why = self.skip_reasons();
            return self
                .finish_job(
                    tx,
                    "DEFERRED",
                    format!(
                        "the area is open at {} place(s), no water poured: {why}",
                        holes.len()
                    ),
                )
                .await;
        };
        if !self.world.is_air(c.0, c.1, c.2)
            && !self.world.is_fluid(c.0, c.1, c.2)
            && !grows_over(self.world.block_name(c.0, c.1, c.2).unwrap_or(""))
        {
            return self.job_dig(tx, c).await;
        }
        match self.try_place_block(tx, c, None).await? {
            PlaceOutcome::Placed => {
                self.world.own_placed.remove(&c);
                let tries = self.job().tries.entry(c).or_default();
                *tries += 1;
                if *tries > MAX_TRIES {
                    self.job_skip(c, "refused by the server");
                }
            }
            PlaceOutcome::TooFar => {
                if self.chase_out_of_reach(tx, c).await? {
                    self.job_skip(c, "out of reach");
                }
            }
            PlaceOutcome::NoSupport => self.job_skip(c, "locked"),
            PlaceOutcome::NeedJumpWait => {
                self.job().later.insert(c, now + 60);
                self.step_aside();
            }
            PlaceOutcome::NoBlocks if self.fetch_drop_for_blocks() => {}
            PlaceOutcome::NoBlocks => {
                let need = self.filler_need();
                if !self.job_fetch(need) {
                    return self
                        .finish_job(
                            tx,
                            "DEFERRED",
                            "supplies short: no blocks to close the area's sides".into(),
                        )
                        .await;
                }
            }
            PlaceOutcome::Cooldown => {}
        }
        Ok(())
    }

    /// One tick of digging `cell` out, wherever it is.
    async fn job_dig(&mut self, tx: &mut WireWriter, cell: Pos) -> Result<()> {
        match self.drive_break(tx, cell).await? {
            DigResult::Breaking => self.last_dig_tick = self.tick_num,
            DigResult::Done => {
                self.last_dig_tick = self.tick_num;
                self.world.own_placed.remove(&cell);
                self.job_progress();
            }
            DigResult::Wet => self.job_skip(cell, "beside a fluid"),
            DigResult::Unbreakable => self.job_skip(cell, "kept or unbreakable"),
            DigResult::OutOfReach => {
                if self.chase_out_of_reach(tx, cell).await? {
                    self.job_skip(cell, "out of reach");
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------------------------- SCHEM_BUILD

    async fn step_schem(&mut self, tx: &mut WireWriter) -> Result<()> {
        let now = self.tick_num;
        let cells = match self.job().cells.clone() {
            Some(c) => c,
            None => {
                let l = self.active_lease.as_ref().unwrap();
                let plan = self
                    .project_cache
                    .get(&l.project_hash)
                    .context("the project is gone")
                    .and_then(|p| shared_plan(&l.project_hash, p, l.job.placement.as_deref()));
                let plan = match plan {
                    Ok(p) => p,
                    Err(e) => return self.finish_job(tx, "FAILED", format!("{e:#}")).await,
                };
                let mut cells: Vec<(Pos, u32)> = plan
                    .cells
                    .iter()
                    .filter(|(p, _)| in_any_box(&l.boxes, p.0, p.1, p.2))
                    .map(|(p, s)| (*p, *s))
                    .collect();
                cells.sort_unstable_by_key(|(p, _)| (p.1, p.2, p.0));
                if !plan.notes.is_empty() {
                    crate::ledger::emit(
                        json!({"event":"schem_notes","worker":self.name,"notes":plan.notes}),
                    );
                }
                self.world.built = Some(plan);
                let cells = Arc::new(cells);
                self.job().cells = Some(cells.clone());
                cells
            }
        };
        if self.job().leaving.is_none() {
            self.world.let_out = false;
        }
        let Some(&(first, _)) = cells.first() else {
            return self
                .finish_job(
                    tx,
                    "DONE",
                    "nothing of the schematic in this section".into(),
                )
                .await;
        };
        // answers to the last click first
        if let Some((cell, seq, at)) = self.job().clicked {
            if self.acked_seq < seq && now < at + 100 {
                return Ok(());
            }
            self.set_sneak(tx, false).await?;
            self.job().clicked = None;
            let is = self.world.get_block(cell.0, cell.1, cell.2).unwrap_or(0);
            if self
                .world
                .built
                .as_ref()
                .and_then(|p| p.cells.get(&cell))
                .is_some_and(|w| schem::same(is, *w))
            {
                self.job().tries.remove(&cell);
                self.job_progress();
            }
        }
        if now < self.job().wait_until {
            return Ok(());
        }
        let (px, pz) = (self.pose.xyz[0], self.pose.xyz[2]);
        let far = |c: Pos| (f64::from(c.0) + 0.5 - px).hypot(f64::from(c.2) + 0.5 - pz);

        // what is left, over the whole section
        let mode = self.job().schem_mode.clone();
        let mut dig: Vec<Pos> = Vec::new();
        let mut place: Vec<(Pos, u32)> = Vec::new();
        let (mut foreign, mut cannot, mut unloaded) = (0, 0, None);
        let mut foreign_at = None;
        for &(c, want) in cells.iter() {
            let Some(state) = self.world.get_block(c.0, c.1, c.2) else {
                if !self.world.chunks.contains_key(&(c.0 >> 4, c.2 >> 4)) {
                    unloaded = Some(c);
                    break;
                }
                // over or under the world
                cannot += usize::from(!registry::block_info(want).is_air());
                continue;
            };
            let j = &self.active_lease.as_ref().unwrap().job;
            let ours = j.placed.contains(&c) || self.world.own_placed.contains(&c);
            match cell_work(state, want, &mode, ours) {
                CellWork::Fine => {}
                CellWork::Dig => dig.push(c),
                CellWork::Place => place.push((c, want)),
                CellWork::Foreign => {
                    foreign += 1;
                    foreign_at.get_or_insert((c, state, want));
                }
                CellWork::CannotBuild => cannot += 1,
            }
        }
        if let Some(c) = unloaded {
            return self.step_travel(tx, (c.0, first.1, c.2)).await;
        }
        let left = dig.len() + place.len();
        if left > 0 && self.job().leaving.is_some() {
            // on its way out through the build: the hole is closed from outside
            let built = self.world.built.clone().context("no schematic")?;
            if self.walled_in(tx, &built).await? {
                return Ok(());
            }
        }
        if left > 0 {
            self.job_left(left);
        }
        // (a dig under way goes on)
        if let Some(pb) = self
            .pending_break
            .as_ref()
            .map(|p| p.pos)
            .filter(|p| dig.contains(p))
        {
            return self.job_dig(tx, pb).await;
        }
        let j = &self.active_lease.as_ref().unwrap().job;
        let open = |c: &Pos| !j.skipped.contains_key(c) && j.later.get(c).is_none_or(|t| *t <= now);
        let near =
            |c: &Pos| (f64::from(c.0) + 0.5 - px).powi(2) + (f64::from(c.2) + 0.5 - pz).powi(2);

        // exact mode digs from the top, the rest as it comes: wrong blocks before new ones
        let next_dig = dig
            .iter()
            .copied()
            .filter(|c| open(c))
            .min_by(|a, b| b.1.cmp(&a.1).then(near(a).total_cmp(&near(b))));
        if let Some(c) = next_dig {
            if far(c) > 20.0 {
                return self.step_travel(tx, c).await;
            }
            return self.job_dig(tx, c).await;
        }

        // the lowest block that has something to stand on and is in the bot's pack; what hangs on others last
        let mut carried: HashMap<String, bool> = HashMap::new();
        let mut need: BTreeMap<String, u32> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut best: Option<((bool, i32, i64), Pos, u32)> = None;
        let mut hanging: Option<((i32, i64), Pos, Pos)> = None;
        let mut stuck: Vec<Pos> = Vec::new();
        let plan = self.world.built.clone().context("no schematic")?;
        for (c, want) in place.iter().filter(|(c, _)| open(c)) {
            let item = schem::item_for(*want).unwrap_or_default();
            let have = *carried
                .entry(item.clone())
                .or_insert_with(|| self.inv.find_item_named(&item).is_some());
            let n = need.entry(item.clone()).or_insert_with(|| {
                order.push(item.clone());
                0
            });
            *n += 1;
            if !have {
                continue;
            }
            let rank = (schem::is_attached(*want), c.1, near(c) as i64);
            if best.as_ref().is_some_and(|b| b.0 <= rank) {
                continue;
            }
            if !open_clicks(&self.world, *c, *want).is_empty() {
                best = Some((rank, *c, *want));
            } else if best.is_none() && hanging.is_none_or(|h| (rank.1, rank.2) < h.0) {
                match scaffold_cell(&self.world, &plan, *c, *want) {
                    Some(s) => hanging = Some(((rank.1, rank.2), *c, s)),
                    None => stuck.push(*c),
                }
            }
        }
        if let Some((_, c, want)) = best {
            if far(c) > 20.0 {
                return self.step_travel(tx, c).await;
            }
            return self.schem_place(tx, c, want).await;
        }
        if let Some((_, c, under)) = hanging {
            if far(c) > 20.0 {
                return self.step_travel(tx, c).await;
            }
            return self.schem_scaffold(tx, c, under).await;
        }
        // the server's word on the blocks just placed comes before anything is given up or finished
        if self.pending_places.iter().any(|p| p.ahead_of.is_some()) {
            return Ok(());
        }
        for c in stuck {
            self.job_skip(c, "with nothing to build against");
        }
        // out of what is needed: a trip for as much as fits
        let mut slots = self.inv.free_player_slots().saturating_sub(4).clamp(4, 24);
        let mut ask = Vec::new();
        for item in order {
            let n = need[&item].min(slots * 64);
            if n > 0 && !self.job().unavailable.contains(&item) {
                slots -= n.div_ceil(64);
                ask.push((item, n));
            }
        }
        if !ask.is_empty() && self.job_fetch(ask) {
            return Ok(());
        }
        if self.job().later.values().any(|t| *t > now) {
            return Ok(());
        }
        if !self.job().skipped.is_empty() && !self.job().retried {
            // the blocks around may have come since: every cell given up once more
            let j = self.job();
            j.retried = true;
            j.skipped.clear();
            j.tries.clear();
            return Ok(());
        }
        // the build stands: down with this bot's own pillars and steps, top first
        if let Some(c) = self.next_teardown() {
            return self.job_dig(tx, c).await;
        }
        if left == 0 && self.walled_in(tx, &plan).await? {
            return Ok(());
        }
        let missing: Vec<String> = need.into_iter().map(|(k, n)| format!("{n} {k}")).collect();
        let mut notes = Vec::new();
        if foreign > 0 {
            notes.push(format!("{foreign} other block(s) left standing"));
            if let Some((c, is, want)) = foreign_at {
                let j = self.job();
                let placed = j.placed.contains(&c);
                crate::ledger::emit(
                    json!({"event":"other_block","worker":self.name,"cell":c,"is":registry::block_info(is).name,"state":is,
                    "want":registry::block_info(want).name,"placed":placed}),
                );
            }
        }
        if cannot > 0 {
            notes.push(format!("{cannot} cell(s) no bot can place"));
        }
        if left == 0 {
            notes.insert(0, "built".into());
            return self.finish_job(tx, "DONE", notes.join(", ")).await;
        }
        if !missing.is_empty() {
            notes.insert(0, format!("missing {}", missing.join(", ")));
        }
        let why = self.skip_reasons();
        let short = if why.is_empty() {
            "supplies short: "
        } else {
            ""
        };
        if !why.is_empty() {
            notes.insert(0, why);
        }
        self.finish_job(
            tx,
            "DEFERRED",
            format!("{short}{left} block(s) left: {}", notes.join(", ")),
        )
        .await
    }

    /// The bot digs its way out through this cell of the build: it is this section's to close again, also when it
    /// belongs to a neighbour's (finished, nobody came back to it and the wall kept a hole).
    pub(super) fn opens_build(&mut self, c: Pos) {
        if self.active_lease.is_none() || !self.as_planned(c) {
            return;
        }
        let Some(want) = self
            .world
            .built
            .as_ref()
            .and_then(|p| p.cells.get(&c).copied())
        else {
            return;
        };
        if let Some(cells) = &mut self.job().cells {
            if !cells.iter().any(|(p, _)| *p == c) {
                let cells = Arc::make_mut(cells);
                cells.push((c, want));
                cells.sort_unstable_by_key(|(p, _)| (p.1, p.2, p.0));
            }
        }
    }

    /// The build closed round the bot: it digs a way out through it, and puts the blocks back from outside. True while
    /// that goes on (30 s at most, natural walls are not the build's).
    async fn walled_in(&mut self, tx: &mut WireWriter, plan: &schem::Plan) -> Result<bool> {
        let now = self.tick_num;
        let since = *self.job().leaving.get_or_insert(now);
        let feet = self.pose.block_pos();
        let covered = (1..=24).any(|d| plan.cells.contains_key(&(feet.0, feet.1 + d, feet.2)));
        if !covered || now > since + 600 {
            self.world.let_out = false;
            if let Some(pb) = self.pending_break.take() {
                self.maybe_abort_break(tx, pb.pos).await?;
            }
            return Ok(false);
        }
        if self.stepper.has_path() {
            return Ok(true);
        }
        let start = nearest_standable(&self.world, feet);
        let out =
            |x: i32, y: i32, z: i32| (0..=24).all(|d| !plan.cells.contains_key(&(x, y + d, z)));
        let path = movement::find_path(&self.world, start, out, |_, _, _| 0, 6000);
        if let Some(p) = path.filter(|p| p.last().is_some_and(|c| out(c.0, c.1, c.2))) {
            self.world.let_out = false;
            self.stepper.set_path(p);
            self.path_target = None;
            return Ok(true);
        }
        // the nearest side of the build
        let away = (1..=48).find_map(|d| {
            [(d, 0), (-d, 0), (0, d), (0, -d)]
                .into_iter()
                .map(|(x, z)| (feet.0 + x, feet.1, feet.2 + z))
                .find(|c| out(c.0, c.1, c.2))
        });
        let Some(c) = away else { return Ok(false) };
        self.world.let_out = true;
        self.unstick_toward(tx, [c.0, c.1, c.2], false, false)
            .await?;
        Ok(true)
    }

    /// One click for a schematic block: from where the bot reaches the block it clicks on and does not stand in the
    /// new one, looking the way the wanted state needs.
    async fn schem_place(&mut self, tx: &mut WireWriter, cell: Pos, want: u32) -> Result<()> {
        if self.tick_num < self.place_cooldown_until {
            return Ok(());
        }
        let clicks = open_clicks(&self.world, cell, want);
        let tries = self.job().tries.get(&cell).copied().unwrap_or(0);
        if tries as usize >= clicks.len() + 3 {
            self.job_skip(cell, "refused or turned the wrong way");
            return Ok(());
        }
        let (click, sup) = clicks[tries as usize % clicks.len()];
        let solid = !registry::block_info(want).is_passable();
        if solid
            && self.cell_taken(cell)
            && self
                .job()
                .waited
                .entry(cell)
                .and_modify(|n| *n += 1)
                .or_insert(1)
                <= &mut 30
        {
            // half a minute at most: the position of a bot that left is an old one
            let until = self.tick_num + 20;
            self.job().later.insert(cell, until);
            return Ok(());
        }
        let reach =
            |eye: [f64; 3]| dist_to_block(eye[0], eye[1], eye[2], sup.0, sup.1, sup.2) <= 4.3;
        let me = self.pose.xyz;
        let eye = [me[0], me[1] + 1.62, me[2]];
        if !reach(eye) || (solid && body_in(me, cell)) {
            let ok = |_: &World, eye: [f64; 3], f: Pos| {
                reach(eye) && f != cell && (f.0, f.1 + 1, f.2) != cell
            };
            if self.job_walk(tx, cell, ok).await? {
                self.job_skip(cell, "out of reach");
            }
            return Ok(());
        }
        let item = schem::item_for(want).unwrap_or_default();
        let Some(slot) = self.inv.find_item_named(&item) else {
            return Ok(());
        };
        self.stepper.clear_path();
        self.chase = None;
        let sneak = self
            .world
            .block_name(sup.0, sup.1, sup.2)
            .is_some_and(schem::opens);
        self.set_sneak(tx, sneak).await?;
        self.select_slot_choice(tx, slot).await?;
        let cursor = match click.face {
            Direction::Up => [0.5f32, 1.0, 0.5],
            Direction::Down => [0.5, 0.0, 0.5],
            Direction::North => [0.5, click.y, 0.0],
            Direction::South => [0.5, click.y, 1.0],
            Direction::West => [0.0, click.y, 0.5],
            Direction::East => [1.0, click.y, 0.5],
        };
        self.pose.angles = click.look.unwrap_or_else(|| {
            let (yaw, pitch) = look_at(
                eye[0],
                eye[1],
                eye[2],
                f64::from(sup.0) + f64::from(cursor[0]),
                f64::from(sup.1) + f64::from(cursor[1]),
                f64::from(sup.2) + f64::from(cursor[2]),
            );
            [yaw, pitch]
        });
        // the block turns by where the server saw the player look last
        tx.send(
            SB_MOVE_PLAYER_ROT,
            &encode_move_rot(&self.pose, self.stepper.on_ground, false),
        )
        .await?;
        self.sent_rot = Some(self.pose.angles);
        self.block_seq += 1;
        tx.send(
            SB_USE_ITEM_ON,
            &encode_use_item_on(
                0,
                sup.0,
                sup.1,
                sup.2,
                click.face,
                cursor,
                false,
                false,
                self.block_seq,
            ),
        )
        .await?;
        tx.send(SB_PUNCH, &[]).await?;
        let (seq, now) = (self.block_seq, self.tick_num);
        self.world.own_placed.remove(&cell);
        let on = self.world.get_block(sup.0, sup.1, sup.2).unwrap_or(0);
        if self.trace_clicks {
            crate::ledger::emit(
                json!({"event":"build_click","worker":self.name,"seq":self.block_seq,"target":cell,"support":sup,"face":format!("{:?}", click.face),
                "y":click.y,"on":registry::block_info(on).name,"item":item,"held":self.inv.held_hotbar,"want":want,"pos":self.pose.xyz}),
            );
        }
        let j = self.job();
        j.placed.insert(cell);
        *j.tries.entry(cell).or_default() += 1;
        // a plain block counts as built at once (see try_place_block_opts): the server says if it became another one,
        // and it is dug and placed again. Doors, beds and what hangs on others wait for the server.
        let name = registry::block_info(want).name;
        let plain = solid
            && !name.ends_with("_door")
            && !name.ends_with("_bed")
            && !schem::is_attached(want);
        let before = self.world.get_block(cell.0, cell.1, cell.2);
        if let (true, Some(before)) = (fast() && plain, before) {
            let hotbar = self.inv.held_hotbar;
            if let Some(item) = self.inv.consume_one_hotbar(hotbar) {
                self.last_place_tick = now;
                self.world.set_block(cell.0, cell.1, cell.2, want);
                self.pending_places.push(PendingPlace {
                    seq,
                    target: cell,
                    hotbar,
                    item,
                    sent_tick: now,
                    ahead_of: Some(before),
                });
                self.acted_now = true;
                return Ok(());
            }
        }
        self.place_cooldown_until = now + 3;
        self.job().clicked = Some((cell, seq, now));
        Ok(())
    }

    /// A block of the schematic hangs in the air: a filler block at `c`, see scaffold_cell.
    async fn schem_scaffold(&mut self, tx: &mut WireWriter, cell: Pos, c: Pos) -> Result<()> {
        match self.try_place_block(tx, c, None).await? {
            PlaceOutcome::Placed => {
                let tries = self.job().tries.entry(c).or_default();
                *tries += 1;
                if *tries > MAX_TRIES {
                    self.job_skip(cell, "with a scaffold the server refuses");
                } else {
                    self.job_progress();
                }
            }
            PlaceOutcome::TooFar => {
                if self.chase_out_of_reach(tx, c).await? {
                    self.job_skip(cell, "out of reach");
                }
            }
            PlaceOutcome::NoSupport => self.job_skip(cell, "with nothing to build against"),
            PlaceOutcome::NeedJumpWait | PlaceOutcome::Cooldown => {}
            PlaceOutcome::NoBlocks => {
                let need = self.filler_need();
                if !self.job_fetch(need) {
                    self.job_skip(cell, "in the air, with no blocks for a scaffold");
                }
            }
        }
        Ok(())
    }
}

/// `n` of these has not gone down for that long. Each kind has its own clock: with one for both, a bot under its own fill opened
/// the block over its head to get at a step it had left, closed it again, and so on until its section was over (S1 End Portal).
fn no_fewer(
    fewer: &mut std::collections::HashMap<&'static str, (usize, u64)>,
    of: &'static str,
    n: usize,
    now: u64,
    ticks: u64,
) -> bool {
    match fewer.get(of) {
        Some(&(best, since)) if n >= best => now > since + ticks,
        _ => {
            fewer.insert(of, (n, now));
            false
        }
    }
}

/// The `n` holes of air left in a fill are given up. `on_way`: the bot gets on along a way to one. (Three bots in turn had just
/// found a way of 15 and 28 steps to the last 11 when their time was up, and the section failed. S1 End Portal)
fn holes_stay(
    fewer: &mut std::collections::HashMap<&'static str, (usize, u64)>,
    n: usize,
    now: u64,
    on_way: bool,
) -> bool {
    no_fewer(
        fewer,
        "holes",
        n,
        now,
        if on_way { WAY_TICKS } else { AIR_TICKS },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bot_on_its_way_to_the_last_holes_gets_there() {
        let mut fewer = std::collections::HashMap::new();
        assert!(!holes_stay(&mut fewer, 11, 0, false));
        assert!(!holes_stay(&mut fewer, 11, 600, false));
        // the way is found in the last moment; the first hole filled starts the clock anew
        assert!(!holes_stay(&mut fewer, 11, 610, true) && !holes_stay(&mut fewer, 11, 1400, true));
        assert!(
            !holes_stay(&mut fewer, 10, 1500, false) && !holes_stay(&mut fewer, 10, 2100, false)
        );
        assert!(holes_stay(&mut fewer, 10, 2101, false));
        // no way takes for ever
        assert!(holes_stay(&mut fewer, 10, 4501, true));
    }

    #[test]
    fn a_hole_opened_and_closed_again_does_not_stop_the_clock_of_its_own_blocks() {
        let mut fewer = std::collections::HashMap::new();
        let mut gave_up = None;
        for round in 0..20 {
            let now = round * 60;
            assert!(!no_fewer(&mut fewer, "holes", 1, now, 600));
            fewer.remove("holes");
            if no_fewer(&mut fewer, "own", 3, now + 30, 400) {
                gave_up = Some(now + 30);
                break;
            }
        }
        assert_eq!(gave_up, Some(450));
        // one less: more time
        assert!(
            !no_fewer(&mut fewer, "own", 2, 460, 400) && !no_fewer(&mut fewer, "own", 2, 860, 400)
        );
    }

    #[tokio::test]
    async fn a_way_given_up_is_no_reason_to_wait_in_the_air() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let _server = listener.accept().await.unwrap();
        let mut wire = WireWriter {
            compression: None,
            enc: None,
            tx: client.into_split().1,
        };
        let mut bot = crate::worker::tests::a_bot("jumper");
        bot.world = flat();
        // at the top of its jump, on the way up to a block 9 higher
        bot.pose.xyz = [4.5, 65.2, 4.5];
        bot.stepper.on_ground = false;
        let sup = (4, 73, 4);
        bot.dry.work = Some(sup);
        bot.dry.tries = 5;
        assert!(!bot.step_work_way(&mut wire, sup).await.unwrap());
        bot.dry.tries = 0;
        bot.dry.look = bot.tick_num + 50;
        assert!(!bot.step_work_way(&mut wire, sup).await.unwrap());
        // with a way still to be looked for it waits until it is down
        bot.dry.look = 0;
        assert!(bot.step_work_way(&mut wire, sup).await.unwrap());
    }

    #[test]
    fn only_refused_blocks_count_and_not_for_good() {
        let mut bot = crate::worker::tests::a_bot("refused_at");
        let c = (1, 64, 1);
        for n in 1..=7 {
            let k = bot.refused_here(c);
            bot.refused_at.insert(c, (k + 1, bot.tick_num));
            assert_eq!(bot.refused_here(c), n);
            bot.tick_num += 20;
        }
        bot.tick_num += 600;
        assert_eq!(bot.refused_here(c), 0);
    }

    /// The way out of a shaft is also taken on a trip, without a section: `job()` there ends the bot.
    #[test]
    fn the_way_out_needs_no_section() {
        let src = include_str!("jobs.rs");
        for f in [
            "async fn follow_way(",
            "async fn step_way_out(",
            "async fn straight_up(",
            "async fn dig_way(",
            "fn take_way(",
        ] {
            let body = src
                .split(f)
                .nth(1)
                .unwrap()
                .split("\n    }")
                .next()
                .unwrap();
            assert!(!body.contains("self.job()"), "{f}");
        }
    }

    #[test]
    fn a_fill_takes_the_fluids_it_is_told() {
        let job = |p: serde_json::Value| JobState::default().with_fluids("FILL_WATER", Some(&p));
        let plain = JobState::default().with_fluids("FILL_WATER", None);
        assert!(plain.fills("water") && !plain.fills("lava"));
        assert!(
            job(serde_json::json!(["minecraft:lava"])).fills("lava")
                && !job(serde_json::json!("lava")).fills("water")
        );
        assert!(job(serde_json::json!([])).fills("water"));
        assert!(JobState::default().with_fluids("DRAIN", None).fills("lava"));
    }

    fn state(name: &str, props: &[(&str, &str)]) -> u32 {
        registry::state_id(name, props.iter().copied()).unwrap()
    }

    /// Air over a stone floor at y 63 (chunks -1..=1).
    fn flat() -> World {
        let mut w = World::default();
        for cx in -1..=1 {
            for cz in -1..=1 {
                let sections = vec![crate::world::SectionStorage::Uniform(0); 8];
                w.chunks
                    .insert((cx, cz), crate::world::ChunkColumn { min_y: 0, sections });
            }
        }
        let stone = state("stone", &[]);
        for x in -16..32 {
            for z in -16..32 {
                w.set_block(x, 63, z, stone);
            }
        }
        w
    }

    #[test]
    fn a_schematic_cell_is_left_dug_or_placed_by_mode() {
        let (air, stone, dirt) = (0, state("stone", &[]), state("dirt", &[]));
        assert_eq!(cell_work(air, stone, "add", false), CellWork::Place);
        assert_eq!(cell_work(stone, stone, "add", false), CellWork::Fine);
        assert_eq!(cell_work(dirt, stone, "add", false), CellWork::Foreign);
        assert_eq!(cell_work(dirt, stone, "add", true), CellWork::Dig);
        assert_eq!(cell_work(dirt, stone, "fix", false), CellWork::Dig);
        assert_eq!(cell_work(dirt, air, "fix", false), CellWork::Fine);
        assert_eq!(cell_work(dirt, air, "exact", false), CellWork::Dig);
        assert_eq!(
            cell_work(air, state("water", &[]), "add", false),
            CellWork::CannotBuild
        );
        let (half, full) = (
            state("oak_slab", &[("type", "bottom")]),
            schem::norm(state("oak_slab", &[("type", "double")])),
        );
        assert_eq!(cell_work(half, full, "add", false), CellWork::Place);
        // the second slab goes on the open side of the first
        let mut w = flat();
        for (t, face) in [("bottom", Direction::Up), ("top", Direction::Down)] {
            w.set_block(1, 66, 1, state("oak_slab", &[("type", t)]));
            let clicks = open_clicks(&w, (1, 66, 1), full);
            assert!(
                clicks.len() == 1
                    && clicks[0].0.face as u8 == face as u8
                    && clicks[0].1 == (1, 66, 1),
                "{t}"
            );
        }
    }

    #[test]
    fn a_refused_cell_is_no_water_that_dries_up() {
        assert!(
            !turned_down(&HashMap::new())
                && !turned_down(&HashMap::from([((1, 2, 3), "out of reach")]))
        );
        assert!(turned_down(&HashMap::from([
            ((1, 2, 3), "out of reach"),
            ((1, 2, 4), REFUSED)
        ])));
    }

    #[test]
    fn it_comes_down_from_its_block_until_it_is_somewhere_else() {
        assert!(
            on_the_way_down(Some((4, 36, 4)), (4, 36, 4))
                && on_the_way_down(Some((4, 36, 4)), (4, 35, 4))
        );
        assert!(
            !on_the_way_down(Some((4, 36, 4)), (4, 30, 4))
                && !on_the_way_down(Some((4, 36, 4)), (5, 36, 4))
                && !on_the_way_down(None, (4, 36, 4))
        );
    }

    #[test]
    fn beside_the_water_is_open_ground_and_under_rock_is_not() {
        let mut w = flat();
        let area = [Box3::new(0, 50, 0, 7, 63, 7).unwrap()];
        assert!(in_the_open(&w, &area, (-3, 64, 3)));
        let stone = state("stone", &[]);
        for x in -16..0 {
            for z in -8..12 {
                w.set_block(x, 70, z, stone);
            }
        }
        assert!(!in_the_open(&w, &area, (-3, 64, 3)));
    }

    #[test]
    fn leaks_are_the_open_cells_round_the_whole_area_only() {
        let mut w = flat();
        let area = vec![Box3::new(0, 64, 0, 3, 64, 1).unwrap()];
        let section = vec![Box3::new(0, 64, 0, 1, 64, 1).unwrap()];
        let l = leaks(&w, &section, &area);
        // west two, north two, south two; the east side is the area's other section, the floor is stone
        assert_eq!(l.len(), 6);
        assert!(!l.contains(&(2, 64, 0)));
        w.set_block(0, 63, 0, 0);
        assert!(leaks(&w, &section, &area).contains(&(0, 63, 0)));
    }

    #[test]
    fn water_in_a_cup_over_a_pit_is_reached_by_a_bridge() {
        let mut w = super::super::tests::world_with_floor();
        let stone = crate::registry::find_block_by_name("stone")
            .unwrap()
            .start_id as u32;
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id as u32;
        // a rim at y 63 for z 0..3, then a pit too deep to climb down, and the cup 9 off
        for x in 0..16 {
            for z in 0..16 {
                for y in 0..64 {
                    w.set_block(x, y, z, if z <= 3 { stone } else { 0 });
                }
            }
        }
        let cup = (8, 60, 12);
        for c in [
            (8, 59, 12),
            (7, 60, 12),
            (9, 60, 12),
            (8, 60, 11),
            (8, 60, 13),
        ] {
            w.set_block(c.0, c.1, c.2, stone);
        }
        w.set_block(cup.0, cup.1, cup.2, water);
        let area = [Box3::from_bounds([0, 0, 4, 15, 70, 15])];
        let (none, sup) = (
            HashSet::new(),
            w.find_place_support(cup.0, cup.1, cup.2).unwrap().0,
        );
        let way = way_to_water(&w, &area, &none, (2, 64, 2), cup, sup, 4.1, true, true)
            .expect("over the gap");
        // every step is on ground, or on a block that has the one before to hold on to
        let mut at = (2, 64, 2);
        for c in way {
            assert!(
                (c.0 - at.0).abs() + (c.2 - at.2).abs() <= 1 && (c.1 - at.1).abs() <= 4,
                "{at:?} -> {c:?}"
            );
            at = c;
        }
        assert!(
            way_to_water(&w, &area, &none, (2, 64, 2), cup, sup, 4.1, false, true).is_none(),
            "nothing to build with"
        );
    }

    #[test]
    fn a_way_begins_at_the_ends_of_the_column() {
        let mut w = super::super::tests::world_with_floor();
        for y in 60..80 {
            w.set_block(4, y, 4, 0);
        }
        w.set_block(4, 60, 4, state("stone", &[]));
        // in a jump over the floor
        assert_eq!(column_ends(&w, (4, 63, 4)), vec![((4, 61, 4), vec![])]);
        // too high over it
        assert!(column_ends(&w, (4, 66, 4)).is_empty());
        // afloat under the top of the water
        for y in 61..70 {
            w.set_block(4, y, 4, state("water", &[("level", "0")]));
        }
        assert_eq!(
            column_ends(&w, (4, 67, 4)),
            vec![((4, 69, 4), vec![(4, 68, 4), (4, 69, 4)])]
        );
    }

    #[test]
    fn a_wet_roof_is_dug_but_not_under_lava() {
        let mut w = super::super::tests::world_with_floor();
        let area = [Box3::from_bounds([0, 60, 0, 15, 80, 15])];
        w.set_block(4, 66, 4, state("stone", &[]));
        w.set_block(5, 66, 4, state("water", &[("level", "0")]));
        assert!(may_dig_wet(&w, &area, (4, 66, 4)));
        assert!(
            !may_dig_wet(&w, &[Box3::from_bounds([8, 60, 0, 15, 80, 15])], (4, 66, 4)),
            "not outside the job"
        );
        w.set_block(4, 67, 4, state("lava", &[("level", "0")]));
        assert!(!may_dig_wet(&w, &area, (4, 66, 4)));
    }

    #[test]
    fn running_water_with_nothing_beside_it_is_no_cell_to_fill() {
        let mut w = super::super::tests::world_with_floor();
        for (x, y, z) in cells(&[Box3::from_bounds([2, 68, 2, 6, 72, 6])]).collect::<Vec<_>>() {
            w.set_block(x, y, z, 0);
        }
        w.set_block(4, 70, 4, state("water", &[("level", "8")]));
        assert!(runs_through(&w, (4, 70, 4)));
        w.set_block(4, 70, 4, state("water", &[("level", "0")]));
        assert!(!runs_through(&w, (4, 70, 4)), "a spring is filled");
        w.set_block(4, 70, 4, state("water", &[("level", "8")]));
        w.set_block(3, 70, 4, state("stone", &[]));
        assert!(!runs_through(&w, (4, 70, 4)), "a block holds there");
    }

    #[test]
    fn water_under_rock_is_reached_by_a_dry_way() {
        let (stone, water) = (state("stone", &[]), state("water", &[("level", "0")]));
        let mut w = flat();
        let fill = |w: &mut World, b: Box3, s: u32| {
            for (x, y, z) in cells(&[b]) {
                w.set_block(x, y, z, s);
            }
        };
        fill(&mut w, Box3::new(-8, 40, -8, 12, 63, 12).unwrap(), stone);
        fill(&mut w, Box3::new(0, 48, 0, 4, 50, 4).unwrap(), water);
        // a lake beside it, joined to nothing
        fill(&mut w, Box3::new(7, 45, -8, 12, 63, 12).unwrap(), water);
        assert_eq!(under_rock(&w, (2, 48, 2)), Some((2, 50, 2)));
        assert_eq!(under_rock(&w, (9, 48, 2)), None);
        let area = [Box3::new(-8, 40, -8, 12, 70, 12).unwrap()];
        let none = HashSet::new();
        let (target, sup) = ((2, 50, 2), (2, 51, 2));
        let way =
            way_to_water(&w, &area, &none, (2, 64, 2), target, sup, 4.1, true, false).unwrap();
        assert!(
            way.last().unwrap().1 <= 54 && way.iter().all(|c| !w.is_fluid(c.0, c.1 + 1, c.2)),
            "{way:?}"
        );
        // nothing outside the job's area is dug
        let far = [Box3::new(40, 40, 40, 41, 70, 41).unwrap()];
        assert_eq!(
            way_to_water(&w, &far, &none, (2, 64, 2), target, sup, 4.1, true, false),
            None
        );
        // from the bottom of a closed hole up again and over to the next water; without blocks it digs steps
        w.set_block(-6, 44, -6, 0);
        w.set_block(-6, 45, -6, 0);
        for pillar in [true, false] {
            assert!(
                way_to_water(
                    &w,
                    &area,
                    &none,
                    (-6, 44, -6),
                    target,
                    sup,
                    4.1,
                    pillar,
                    false
                )
                .is_some()
            );
            let out = way_out(&w, &area, &none, (-6, 44, -6), pillar).unwrap();
            assert!(
                in_the_open(&w, &area, *out.last().unwrap()) && out.last().unwrap().1 >= 64,
                "{out:?}"
            );
        }
    }

    #[test]
    fn hanging_gravel_that_holds_a_pond_back_is_left_alone() {
        let (stone, water, gravel) = (
            state("stone", &[]),
            state("water", &[("level", "0")]),
            state("gravel", &[]),
        );
        let mut w = flat();
        for c in cells(&[Box3::new(-8, 40, -8, 8, 63, 8).unwrap()]) {
            w.set_block(c.0, c.1, c.2, stone);
        }
        // a cave, gravel hanging over it three deep, a pond behind the last of it
        for z in 0..3 {
            w.set_block(0, 49, z, 0);
            w.set_block(0, 50, z, gravel);
        }
        w.set_block(0, 50, 3, water);
        let (area, none) = ([Box3::new(-8, 40, -8, 8, 70, 8).unwrap()], HashSet::new());
        assert_eq!(open_cost(&w, &area, &none, (0, 50, 0)), None);
        // the rock beside it brings it down too, and so does a block placed there
        assert_eq!(open_cost(&w, &area, &none, (0, 50, -1)), None);
        w.set_block(0, 50, -1, 0);
        assert!(w.loosens_fluid((0, 50, -1), false));
        // with rock under it, it stays where it is
        for z in 0..3 {
            w.set_block(0, 49, z, stone);
        }
        assert!(
            open_cost(&w, &area, &none, (0, 50, 0)).is_some()
                && !w.loosens_fluid((0, 50, -1), false)
        );
        // and nothing but itself comes down without a pond
        w.set_block(0, 49, 0, 0);
        assert!(open_cost(&w, &area, &none, (0, 50, 0)).is_some());
    }

    #[test]
    fn a_block_beside_water_is_not_counted_with_what_can_be_dug_now() {
        let (stone, water, dirt) = (
            state("stone", &[]),
            state("water", &[("level", "0")]),
            state("dirt", &[]),
        );
        let mut w = flat();
        let boxes = [Box3::new(-8, 40, -8, 8, 47, 8).unwrap()];
        for c in cells(&[Box3::new(-9, 39, -9, 9, 47, 9).unwrap()]) {
            w.set_block(
                c.0,
                c.1,
                c.2,
                if boxes[0].covers(c.0, c.1, c.2) {
                    0
                } else {
                    stone
                },
            );
        }
        // the foot of its own pillar, and a last block of rock with water behind it
        w.set_block(0, 40, 0, dirt);
        w.set_block(8, 41, 0, stone);
        w.set_block(9, 41, 0, water);
        let (own, none) = (HashSet::from([(0, 40, 0)]), HashSet::new());
        assert!(only_own_dry(&w, &boxes, &none, &own));
        // the same with the foot gone, and not once the water is closed
        w.set_block(0, 40, 0, 0);
        assert!(only_own_dry(&w, &boxes, &none, &own));
        w.set_block(9, 41, 0, dirt);
        assert!(!only_own_dry(&w, &boxes, &none, &own));
    }

    #[test]
    fn out_of_an_open_pit_and_over_its_wall() {
        let (stone, water) = (state("stone", &[]), state("water", &[("level", "0")]));
        let mut w = flat();
        let set = |w: &mut World, b: Box3, s: u32| {
            for (x, y, z) in cells(&[b]) {
                w.set_block(x, y, z, s);
            }
        };
        // a pit 43 deep and 30 wide, a lake behind its wall to the south
        set(&mut w, Box3::new(-15, 19, -15, 15, 63, 15).unwrap(), stone);
        set(&mut w, Box3::new(-14, 20, -14, 14, 63, 14).unwrap(), 0);
        set(&mut w, Box3::new(-15, 45, 16, 15, 62, 20).unwrap(), water);
        set(&mut w, Box3::new(-15, 63, 15, 15, 63, 20).unwrap(), 0);
        let (area, none) = (
            [Box3::new(-14, 20, -14, 14, 70, 14).unwrap()],
            HashSet::new(),
        );
        let out = way_out(&w, &area, &none, (0, 20, 0), true).unwrap();
        assert!(in_the_open(&w, &area, *out.last().unwrap()), "{out:?}");
        // (its far end is not loaded, and the rim here is 6 higher than the lowest)
        // from far off: over ground, whether the place is loaded or not, and up out of a cave
        assert_eq!(
            super::super::over_ground(&w, (0, 64, 15), (-400, 32, 0)),
            64
        );
        assert_eq!(
            super::super::over_ground(&w, (25, 30, 25), (-400, 32, 0)),
            64
        );
        assert_eq!(super::super::over_ground(&w, (0, 20, 0), (25, 32, 25)), 64);
        let long = [Box3::new(-120, 20, -14, 14, 139, 14).unwrap()];
        set(&mut w, Box3::new(-4, 64, 15, 4, 69, 15).unwrap(), stone);
        let far = way_out(&w, &long, &none, (0, 20, 14), true).unwrap();
        assert!(far.len() < 65, "{far:?}");
        set(&mut w, Box3::new(-4, 64, 15, 4, 69, 15).unwrap(), 0);
        // water to close 40 up, from the bottom: a pillar beside it
        let up = way_to_work(&w, &area, &none, (0, 20, 0), (0, 60, 16), true).unwrap();
        assert!(up.last().unwrap().1 >= 54, "{up:?}");
        // (a fence in the way is dug or gone round, never stood on)
        let fence = state("oak_fence", &[]);
        w.set_block(0, 20, 14, fence);
        assert!(!movement::is_standable(&w, 0, 21, 14));
        let way = way_out(&w, &area, &none, (0, 20, 13), true).unwrap();
        assert!(
            way.iter()
                .all(|c| !w.info(c.0, c.1 - 1, c.2).is_some_and(|b| b.tall)),
            "{way:?}"
        );
        w.set_block(0, 20, 14, 0);
        // a step on that wall is all a bot on it stands on
        w.set_block(0, 50, 14, stone);
        assert!(super::super::would_fall(
            &w,
            [0.5, 51.0, 14.5],
            (0, 50, 14),
            20.0
        ));
        assert!(
            !super::super::would_fall(&w, [0.5, 51.0, 14.9], (0, 50, 14), 20.0),
            "the wall holds it"
        );
        assert!(!super::super::would_fall(
            &w,
            [0.5, 51.0, 14.5],
            (0, 50, 13),
            20.0
        ));
        let off = way_to_work(&w, &area, &none, (0, 51, 14), (0, 50, 14), true).unwrap();
        assert_ne!(
            (off.last().unwrap().0, off.last().unwrap().2),
            (0, 14),
            "{off:?}"
        );
        w.set_block(0, 49, 14, stone);
        assert!(
            !super::super::would_fall(&w, [0.5, 51.0, 14.5], (0, 50, 14), 20.0),
            "a pillar goes down block by block"
        );
        assert!(!super::super::dug_from_under(
            &w,
            [0.5, 51.0, 14.5],
            (0, 50, 14),
            true
        ));
        w.set_block(0, 50, 14, 0);
        assert!(
            super::super::dug_from_under(&w, [0.5, 51.0, 14.5], (0, 49, 14), true),
            "not two in one tick"
        );
        w.set_block(0, 50, 14, stone);
        w.set_block(0, 49, 14, 0);
        w.set_block(0, 39, 14, stone);
        assert!(
            !super::super::would_fall(&w, [0.5, 51.0, 14.5], (0, 50, 14), 20.0),
            "11 down it gets over"
        );
        assert!(
            super::super::would_fall(&w, [0.5, 51.0, 14.5], (0, 50, 14), 10.0),
            "not with half its health"
        );
        w.set_block(0, 39, 14, 0);
        w.set_block(0, 50, 14, 0);
        // down the sheer wall from its rim, on blocks set against it
        let down = way_to_work(&w, &area, &none, (0, 63, 15), (3, 19, 13), true).unwrap();
        assert!(
            down.last().unwrap().1 <= 24 && down.windows(2).all(|s| s[0].1 - s[1].1 <= 4),
            "{down:?}"
        );
        assert_eq!(
            way_to_work(&w, &area, &none, (0, 63, 15), (3, 19, 13), false),
            None
        );
        // afloat in the lake, the block to dig on the other side of the wall: over it, 4 down
        set(&mut w, Box3::new(-14, 20, 10, 14, 58, 14).unwrap(), stone);
        let over = way_to_work(&w, &area, &none, (0, 62, 16), (2, 55, 12), false).unwrap();
        let end = *over.last().unwrap();
        assert!((55..=59).contains(&end.1) && end.2 <= 14, "{over:?}");
    }

    #[test]
    fn a_notch_in_the_rim_is_not_the_open() {
        let mut w = flat();
        for (x, y, z) in cells(&[Box3::new(-15, 40, -15, 15, 70, 15).unwrap()]) {
            w.set_block(x, y, z, state("dirt", &[]));
        }
        // the pit, and in its south rim a notch two wide and two deep
        for (x, y, z) in cells(&[
            Box3::new(-15, 41, -15, 15, 70, 0).unwrap(),
            Box3::new(0, 69, 1, 1, 70, 1).unwrap(),
        ]) {
            w.set_block(x, y, z, 0);
        }
        let (area, none) = (
            [Box3::new(-15, 41, -15, 15, 80, 0).unwrap()],
            HashSet::new(),
        );
        assert!(!in_the_open(&w, &area, (0, 69, 1)));
        assert!(in_the_open(&w, &area, (0, 71, 2)));
        for start in [(0, 69, 1), (0, 41, 0)] {
            let out = way_out(&w, &area, &none, start, true).unwrap();
            assert!(
                in_the_open(&w, &area, *out.last().unwrap()) && out.last().unwrap().1 >= 70,
                "{out:?}"
            );
        }
    }

    #[test]
    fn floods_the_lowest_open_layer() {
        let mut w = flat();
        let b = vec![Box3::new(0, 64, 0, 1, 65, 0).unwrap()];
        assert_eq!(flood_layer(&w, &b), vec![(0, 64, 0), (1, 64, 0)]);
        for x in 0..=1 {
            w.set_block(x, 64, 0, state("water", &[("level", "0")]));
        }
        assert_eq!(flood_layer(&w, &b), vec![(0, 65, 0), (1, 65, 0)]);
    }

    #[test]
    fn a_flood_keeps_off_protected_land() {
        let mut w = flat();
        let area = vec![Box3::new(0, 64, 0, 9, 65, 0).unwrap()];
        // all of it protected: nothing to pour, nothing to close
        w.kept_boxes = vec![Box3::new(-2, i32::MIN, -2, 12, i32::MAX, 2).unwrap()];
        assert!(flood_layer(&w, &area).is_empty());
        assert!(leaks(&w, &area, &area).is_empty());
        assert_eq!(runs_into_protected(&w, &area, &area), None);
        // a part of it: water poured beside it would run in
        w.kept_boxes = vec![Box3::new(5, 60, -2, 12, 70, 2).unwrap()];
        assert_eq!(
            flood_layer(&w, &area),
            (0..5).map(|x| (x, 64, 0)).collect::<Vec<_>>()
        );
        assert_eq!(runs_into_protected(&w, &area, &area).map(|c| c.0), Some(5));
        // from another section of the area too, as far as water runs
        let section = |east| vec![Box3::new(0, 64, 0, east, 64, 0).unwrap()];
        w.kept_boxes = vec![Box3::new(9, 60, -2, 12, 70, 2).unwrap()];
        assert!(runs_into_protected(&w, &section(2), &area).is_some());
        assert!(runs_into_protected(&w, &section(1), &area).is_none());
        // behind a wall the rest can be flooded
        w.kept_boxes = vec![Box3::new(5, 60, -2, 12, 70, 2).unwrap()];
        for y in 64..=65 {
            w.set_block(4, y, 0, state("stone", &[]));
        }
        assert_eq!(runs_into_protected(&w, &area, &area), None);
        assert_eq!(flood_layer(&w, &area).len(), 4);
        // protected land under the area
        w.set_block(0, 63, 0, 0);
        w.kept_boxes = vec![Box3::new(0, 60, 0, 0, 63, 0).unwrap()];
        assert_eq!(runs_into_protected(&w, &area, &area), Some((0, 63, 0)));
    }

    #[test]
    fn a_bucket_is_aimed_at_a_face_in_sight() {
        let mut w = flat();
        let eye = [2.5, 65.62, 0.5];
        let aim = pour_aim(&w, eye, (0, 64, 0)).unwrap();
        assert!(
            (aim[1] - 63.98).abs() < 0.01,
            "the floor under the cell: {aim:?}"
        );
        // behind a wall
        for y in 64..68 {
            for z in -3..4 {
                w.set_block(1, y, z, state("stone", &[]));
            }
        }
        assert!(pour_aim(&w, eye, (0, 64, 0)).is_none());
    }

    #[test]
    fn a_well_has_two_sources_beside_it() {
        let mut w = flat();
        let water = state("water", &[("level", "0")]);
        w.set_block(0, 64, 0, water);
        w.set_block(1, 64, 0, water);
        assert!(!refills(&w, (0, 64, 0)));
        w.set_block(-1, 64, 0, water);
        assert!(refills(&w, (0, 64, 0)));
        assert!(scoop_aim(&w, [0.5, 67.0, 2.5], (0, 64, 0)).is_some());
    }

    #[test]
    fn a_block_in_the_air_has_no_click_until_something_is_beside_it() {
        let mut w = flat();
        let stone = state("stone", &[]);
        assert_eq!(open_clicks(&w, (0, 64, 0), stone)[0].1, (0, 63, 0));
        assert!(open_clicks(&w, (0, 66, 0), stone).is_empty());
        w.set_block(1, 66, 0, stone);
        assert_eq!(open_clicks(&w, (0, 66, 0), stone).len(), 1);
        // sand would fall
        let plan = schem::Plan::default();
        assert_eq!(
            scaffold_cell(&w, &plan, (5, 66, 0), stone),
            Some((5, 64, 0))
        );
        assert_eq!(
            scaffold_cell(&w, &plan, (5, 66, 0), state("oak_log", &[("axis", "z")]))
                .map(|c| (c.0, c.1)),
            Some((5, 64))
        );
        assert!(open_clicks(&w, (0, 66, 0), state("sand", &[])).is_empty());
    }

    #[test]
    fn a_mob_out_of_reach_is_left_alone_after_20_seconds() {
        let mut at = None;
        assert_eq!(given_up_on(&mut at, (0, 60, 0), 1000), None);
        assert_eq!(given_up_on(&mut at, (0, 60, 0), 1400), None);
        assert_eq!(given_up_on(&mut at, (0, 60, 0), 1401), Some(401));
        // the next time from the start, and for another cell too
        assert_eq!(given_up_on(&mut at, (0, 60, 0), 1402), None);
        assert_eq!(given_up_on(&mut at, (5, 60, 0), 1900), None);
        assert_eq!(given_up_on(&mut at, (5, 60, 0), 2000), None);
    }

    #[test]
    fn a_built_block_is_kept_and_a_wrong_one_is_not() {
        let mut w = flat();
        let stone = state("stone", &[]);
        let mut plan = schem::Plan::default();
        plan.cells.insert((0, 64, 0), stone);
        w.built = Some(Arc::new(plan));
        w.set_block(0, 64, 0, stone);
        assert!(w.is_unbreakable(0, 64, 0) && !w.is_unbreakable(1, 63, 0));
        w.set_block(0, 64, 0, state("dirt", &[]));
        assert!(!w.is_unbreakable(0, 64, 0));
    }
}
