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
    /// (each: not before this tick, and how often there was none; u64::MAX: not any more)
    unavailable: HashMap<String, (u64, u32)>,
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
    /// Those of them that take water and end up closed in on all sides (see buried).
    buried: Option<Arc<Vec<(Pos, u32)>>>,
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
    /// That came to its end (out, or out of time).
    left_off: bool,
    /// Where a pillar is to lift the bot for a cell of a schematic: the cell, the feet at the top, since when.
    perch: Option<(Pos, Pos, u64)>,
    /// No such place for this cell since then.
    no_perch: Option<(Pos, u64)>,
    /// The way to the perch that needs blocks placed or dug: for which cell, the steps left, since when the first is tried.
    trail: Option<(Pos, std::collections::VecDeque<Step>, u64)>,
    /// When to look for such a way again, and how many were made for a cell.
    trail_at: u64,
    trails: HashMap<Pos, u32>,
    /// Cells that took no filler.
    no_fill: HashSet<Pos>,
    /// The build stands and the fillers come down; fillers placed since.
    tearing: bool,
    /// Fillers in cells of a neighbour's section, and the block each of them holds.
    borrowed: HashMap<Pos, Pos>,
    /// They came down once before the fluids.
    poured: bool,
    /// The block it is on its way to set, turn or fill.
    finishing: Option<Pos>,
    /// Cells left for something else after a minute without progress.
    left_once: HashSet<Pos>,
    /// Ticks spent on getting a step of its own out before the block over it goes in (15 s each at most).
    unburied: HashMap<Pos, u32>,
    /// All but the TNT stands, is filled and set: that goes in now.
    armed: bool,
    fillers_late: u32,
    /// Through the build to fillers it closed in: those come down before it is closed again. How often that was done.
    open: bool,
    opened: u32,
    /// The planned block under the bot's own feet goes in first, with a jump: the way out of a hole in the build.
    rise: Option<Pos>,
    /// The cell a filler goes in while the bot is in the air over it.
    lift: Option<Pos>,
    /// The next search for a way up onto the build.
    climbs_at: u64,
    /// The bot dug itself out of the finished part of the build this often, and is at it.
    let_free: u32,
    /// When it last looked for a way through the build beyond its limits: every 30 s once more. (After its eighth way out two
    /// bots stood in the middle of a register for five minutes each time.)
    through_at: u64,
    freeing: bool,
    /// Where a block lands when a click on a slab (to double it) comes too late or with another item in hand: over the
    /// slab. Since when it watches the cell.
    spills: Vec<(Pos, u64)>,
    /// Where the trail out through the build ends.
    way_out: Option<Pos>,
    /// Where the trail to the ground round the chests ends, since when the bot has no other way there, the next search.
    home: Option<Pos>,
    home_since: Option<u64>,
    home_at: u64,
    /// Fluids to pour before the build closes over them, and when that was last looked at.
    early: Vec<Pos>,
    early_at: u64,
    /// The cell it is pouring into: the nearest one changed with every step, and the bot ran to and fro between two.
    pouring: Option<Pos>,
    /// No perch (last looked for at that tick): down its own pillar to the end first (true), or up. And from when on up.
    hole: Option<(u64, bool)>,
    /// How often it began to dig this block without another between.
    begun: Option<(Pos, u32)>,
    hole_up_at: u64,
    /// Another bot's fillers stand in the section's cells since then: it waits for them to go.
    foreign_since: Option<u64>,
    /// Since when it waits for another bot to get off its last fillers.
    carried_since: Option<u64>,
    /// Buckets filled again out of poured water.
    scooped: u32,
    /// Clicks with an empty bucket since it last had a full one.
    scoop_misses: u32,
    /// Since when it has a pool round it and no water in it to aim at.
    well_since: Option<u64>,
    /// Fillers put beside a dry source's cell to pour against, with that cell: they stay until it is poured.
    props: HashMap<Pos, Pos>,
    /// Its section stands: what is left to do is in others' sections (blocks and holes handed on), and its own is not looked
    /// at again.
    section_done: bool,
    /// Blocks and holes in others' sections that it has seen in order: no reason to go back there when they are out of sight.
    seen_fine: HashSet<Pos>,
    /// The kinds of blocks its section still takes, when it last set out for the chests.
    wants: HashSet<String>,
    /// Lava and water sources still to pour in its section, and waterlogged blocks to fill.
    pours: (u32, u32),
    /// The fewest fillers it had since it began to take them down.
    fillers_min: Option<usize>,
    /// The filler it takes down now, and those that are gone.
    tears: Option<Pos>,
    torn: HashSet<Pos>,
    /// The fluid cell it opened the build for, since when: that is filled before the hole is closed.
    opens_for: Option<(Pos, u64)>,
    /// Blocks of the build it took out to get by, still to be put back: from the next step of the trail on, see close_behind.
    behind: Vec<Pos>,
    /// How often it took a step of its own out of a cell of the build in passing, see spent_step.
    tidied: HashMap<Pos, u32>,
    /// How often a fluid with the build about to close over it was put off, see put_off.
    put_off: HashMap<Pos, u32>,
    /// What it was at lately, for the log.
    did: std::collections::VecDeque<String>,
    /// Holes it has taken on before their time, as the last bot.
    pub(super) retook: HashSet<Pos>,
    /// Cells it has put right in its last look over the build, each once.
    amended: HashSet<Pos>,
    /// The columns still to look over, and since when it has got to no new one.
    tour: Option<(HashMap<(i32, i32), Vec<Pos>>, u64)>,
    /// Cells of others it took a filler out of, told to all.
    uncovers: HashSet<Pos>,
    surveyed: bool,
    /// Its time is up, it only gets out of the build.
    time_up: bool,
    /// The far destinations it has set out for: each has its own three minutes.
    went_to: HashSet<Pos>,
    /// How often a block was built in this cell: one that is broken again each time is given up.
    built_times: HashMap<Pos, u32>,
    /// The cell in a chunk not loaded that it travels to: it gets there before it looks for the next.
    toward: Option<Pos>,
    /// The look held for a block that turns by the head, since this tick.
    aimed: Option<([f32; 2], u64)>,
    /// What came of a click where another state was wanted.
    seen_wrong: HashMap<Pos, u32>,
    /// Fillers in cells of the build the bot rose on: dug once nothing else is left to place.
    steps: HashSet<Pos>,
    /// See way_in: where that ends, and when it looks again.
    inward: Option<Pos>,
    inward_at: u64,
    /// The one filler it stands on, high over nothing: when it was at it last, and since when.
    stranded: Option<(Pos, u64, u64)>,
    stranded_at: u64,
    /// The copper bulbs of the whole plan, as they should be.
    bulbs: Option<Vec<(Pos, u32)>>,
    /// Old fillers far from here that it goes and takes down.
    pub(super) fetched: HashSet<Pos>,
    /// The cells given up got their second chance.
    retried: bool,
    /// How often a block that stood was touched again: clicked to its setting, or taken out and placed anew.
    touched: HashMap<Pos, u32>,
    /// What the bot is at, for the report of a job that stands still.
    doing: String,
    /// How it gets to where it can do that.
    way: String,
    /// Water waits for the blocks round it since this tick.
    dry_since: Option<u64>,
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
    pub(super) fn doing(&self) -> &str {
        &self.doing
    }

    pub(super) fn way(&self) -> &str {
        &self.way
    }

    /// The next steps of its trail, for the log.
    pub(super) fn next_steps(&self) -> Vec<String> {
        self.trail
            .iter()
            .flat_map(|t| t.1.iter().take(4))
            .map(|s| format!("{:?} put {:?} dig {:?}", s.to, s.put, s.dig))
            .collect()
    }

    /// See wants.
    pub(super) fn wants(&self) -> &HashSet<String> {
        &self.wants
    }

    /// Whether the job is to see to this cell.
    pub(super) fn has_cell(&self, c: Pos) -> bool {
        self.cells
            .as_ref()
            .is_some_and(|cells| cells.iter().any(|(p, _)| *p == c))
    }

    /// Whether the job sets out for this place for the first time.
    pub(super) fn sets_out(&mut self, c: Pos) -> bool {
        self.went_to.insert(c)
    }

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
    /// A fluid source to pour.
    Pour,
    /// Another block stands there and the mode leaves it.
    Foreign,
    /// Not something a bot can place: a fluid, or a block without an item.
    CannotBuild,
}

pub(super) fn grows_over(name: &str) -> bool {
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

/// A note block that stands where the schematic has one with another note.
fn out_of_tune(world: &World, plan: &schem::Plan, c: Pos) -> bool {
    plan.finish
        .get(&c)
        .zip(world.get_block(c.0, c.1, c.2))
        .is_some_and(|(want, is)| {
            registry::block_info(is).name == "note_block"
                && registry::block_info(*want).name == "note_block"
                && matches!(schem::finish(is, *want, |_| 0), schem::Finish::Click(..))
        })
}

/// A cell of a finished section at the last look: a block to put in (Some(true)), one that has no business there if it did
/// not stand there before the build (Some(false)), or in order.
fn amend(is: u32, want: u32, mode: &str) -> Option<bool> {
    if registry::block_info(want).is_air() {
        return registry::block_info(is).is_solid().then_some(false);
    }
    match cell_work(is, want, mode, false) {
        CellWork::Place => Some(true),
        CellWork::Dig | CellWork::Foreign => Some(false),
        _ => None,
    }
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
    if schem::source(want).is_some() {
        // (a source or a bubble column of the same fluid)
        let there = schem::source(world_state) == schem::source(want);
        return if there {
            CellWork::Fine
        } else if is.is_air() || is.is_fluid() {
            CellWork::Pour
        // (obsidian: the water beside it got at the lava)
        } else if ours
            || is.name == "obsidian" && schem::source(want) == Some("lava_bucket")
            || grows_over(is.name)
            || matches!(mode, "fix" | "exact")
        {
            CellWork::Dig
        } else {
            CellWork::Foreign
        };
    }
    if w.is_fluid() {
        // it runs there from the sources by itself
        return if is.is_solid() && (ours || matches!(mode, "fix" | "exact")) {
            CellWork::Dig
        } else {
            CellWork::Fine
        };
    }
    if schem::item_for(want).is_none() {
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

/// Where to aim an empty bucket so it takes the water of `c`: the first source or block on the ray must be that cell.
/// (Flowing water does not stop an empty bucket. Taken for a lid on the sources under it, it sent a bot 90 blocks down for
/// every few buckets of a shaft full of water.)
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
        let flows = b.is_fluid() && !b.is_solid() && !world.is_fluid_source(at[0], at[1], at[2]);
        (!b.is_air() && !over && !flows).then_some((at[0], at[1], at[2]))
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
                        spot: [0.5; 2],
                    },
                    cell,
                )
            })
            .collect();
    }
    if registry::block_info(want).is_falling() && !world.is_solid(cell.0, cell.1 - 1, cell.2) {
        return Vec::new();
    }
    let name = registry::block_info(want).name;
    let full = world
        .built
        .as_ref()
        .and_then(|p| p.finish.get(&cell).copied());
    let clicks = match full {
        Some(f) if name.ends_with("rail") => schem::rail_clicks(f),
        _ => schem::clicks(want),
    };
    let mut open: Vec<(schem::Click, Pos)> = clicks
        .iter()
        .filter_map(|c| click_support(world, cell, c.face).map(|s| (*c, s)))
        .collect();
    if open.is_empty() {
        open.extend(clicks.iter().filter_map(|c| {
            let n = schem::step(c.face);
            let sup = (cell.0 - n.0, cell.1 - n.1, cell.2 - n.2);
            world
                .block_name(sup.0, sup.1, sup.2)
                .is_some_and(|b| schem::takes_click(b, want))
                .then_some((*c, sup))
        }));
    }
    if let Some(half) = schem::slab_type(want) {
        // a click on the side of a slab at the height of its open half makes a double one of it
        open.retain(|(c, s)| {
            let on = world.get_block(s.0, s.1, s.2).unwrap_or(0);
            let same = registry::block_info(on).start_id == registry::block_info(want).start_id;
            let opposite = matches!(
                (schem::slab_type(on), half),
                (Some("bottom"), "top") | (Some("top"), "bottom" | "double")
            );
            let onto = matches!(
                (schem::slab_type(on), c.face),
                (Some("bottom"), Direction::Up) | (Some("top"), Direction::Down)
            );
            !(same && (onto || opposite && !matches!(c.face, Direction::Up | Direction::Down)))
        });
    }
    if schem::is_chest(name) {
        // sneaking, a click on a chest's side makes one chest of the two, and any other click a single one
        let half = full
            .and_then(schem::other_half)
            .map(|o| (cell.0 + o.0, cell.1, cell.2 + o.2));
        let joins = half.is_some_and(|h| {
            world
                .get_block(h.0, h.1, h.2)
                .zip(full)
                .is_some_and(|(s, f)| {
                    schem::finish(schem::norm(f), f, |_| s) == schem::Finish::Again
                })
        });
        let beside =
            |s: &Pos| s.1 == cell.1 && world.block_name(s.0, s.1, s.2).is_some_and(schem::is_chest);
        open.retain(|(_, s)| if joins { Some(*s) == half } else { !beside(s) });
    }
    open
}

/// Where to aim a bucket at a block that takes the water into itself: a face of it in sight.
fn soak_aim(world: &World, eye: [f64; 3], c: Pos) -> Option<[f64; 3]> {
    use Direction::*;
    [Up, North, South, West, East, Down]
        .into_iter()
        .find_map(|face| {
            let n = schem::step(face);
            let at =
                |base: i32, n: i32, past: f64| f64::from(base) + 0.5 + f64::from(n) * (0.5 + past);
            let (out, inside) = (
                [
                    at(c.0, n.0, 0.001),
                    at(c.1, n.1, 0.001),
                    at(c.2, n.2, 0.001),
                ],
                [at(c.0, n.0, -0.1), at(c.1, n.1, -0.1), at(c.2, n.2, -0.1)],
            );
            let d2 = (0..3).map(|i| (out[i] - eye[i]).powi(2)).sum::<f64>();
            let front = (eye[0] - out[0]) * f64::from(n.0)
                + (eye[1] - out[1]) * f64::from(n.1)
                + (eye[2] - out[2]) * f64::from(n.2);
            (d2 <= 4.3 * 4.3 && front > 0.05 && sees(world, eye, out)).then_some(inside)
        })
}

/// A place to stand for a cell of a schematic: the feet at `top`, on a pillar from the free cell `ground` up.
struct Perch {
    cost: i32,
    top: Pos,
    ground: i32,
}

/// The places from which `ok` holds, the cheapest first: in columns with no block of the build, planned or standing, from
/// the ground to over the bot's head.
fn perches(
    world: &World,
    plan: &schem::Plan,
    feet: Pos,
    target: Pos,
    own: &HashSet<Pos>,
    ok: impl Fn(&World, [f64; 3], Pos) -> bool,
) -> Vec<Perch> {
    let open = |x: i32, y: i32, z: i32| {
        // (the pillar it is on goes down again)
        let pillar = (x, z) == (feet.0, feet.2) && y < feet.1 && own.contains(&(x, y, z));
        (pillar || world.is_passable(x, y, z) && !world.is_fluid(x, y, z))
            && plan
                .cells
                .get(&(x, y, z))
                .is_none_or(|s| registry::block_info(*s).is_air())
    };
    let mut out = Vec::new();
    for x in target.0 - 5..=target.0 + 5 {
        for z in target.2 - 5..=target.2 + 5 {
            // from the top down: where the free cells end is the ground
            let here = (x, z) == (feet.0, feet.2);
            let mut y = target.1 + 4;
            while y > target.1 - 48 {
                if !open(x, y, z) || !open(x, y + 1, z) {
                    y -= 1;
                    continue;
                }
                let head = y;
                while open(x, y - 1, z) && y > target.1 - 48 {
                    y -= 1;
                }
                let ground = y;
                // (free cells over a ceiling are another place)
                let here = here && ground <= feet.1 && feet.1 <= head;
                if world.holds(x, ground - 1, z) {
                    let walk = (x - feet.0).abs() + (z - feet.2).abs();
                    let eye =
                        |h: i32| [f64::from(x) + 0.5, f64::from(h) + 1.62, f64::from(z) + 0.5];
                    let best = (ground..=head)
                        .filter(|h| ok(world, eye(*h), (x, *h, z)))
                        .map(|h| Perch {
                            cost: if here {
                                (h - feet.1).abs()
                            } else {
                                2 * (h - ground) + walk + (ground - feet.1).abs()
                            },
                            top: (x, h, z),
                            ground,
                        })
                        .min_by_key(|p| p.cost);
                    out.extend(best);
                }
                y -= 2;
            }
        }
    }
    out.sort_by_key(|p| (p.cost, p.top));
    out
}

/// One step of a way through a build: to these feet, after a filler is placed or one of the bot's own is dug.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Step {
    to: Pos,
    put: Option<Pos>,
    dig: Option<Pos>,
    /// A second block to dig: the way leads through a wall.
    dig2: Option<Pos>,
}

/// What `trail` may do.
struct TrailRules<'a> {
    own: &'a HashSet<Pos>,
    no_fill: &'a HashSet<Pos>,
    /// Blocks it may fall.
    deep: i32,
    put: bool,
    /// The section: a filler may go into cells of it that are still to be built.
    boxes: &'a [Box3],
    /// Through the finished build, which is closed again afterwards.
    through: bool,
}

/// The cheapest way to feet that are `ok`: walking, over and up on fillers (only in cells the build leaves free, dry
/// ones), down the bot's own pillars, and down over an edge if it must.
fn trail(
    world: &World,
    plan: &schem::Plan,
    start: Pos,
    rules: &TrailRules,
    ok: impl Fn(Pos) -> bool,
    h: impl Fn(Pos) -> i32,
    budget: usize,
) -> Option<Vec<Step>> {
    use std::cmp::Reverse;
    let body = |x: i32, y: i32, z: i32| movement::is_open_for_body(world, x, y, z);
    let wet_plan = |c: Pos| {
        plan.cells
            .get(&c)
            .is_some_and(|s| registry::block_info(*s).is_fluid())
    };
    // what a filler there costs beside the step
    let fill = |c: Pos| {
        let free = plan
            .cells
            .get(&c)
            .is_none_or(|s| registry::block_info(*s).is_air());
        let can = rules.put
            && !rules.no_fill.contains(&c)
            && !world.is_fluid(c.0, c.1, c.2)
            && (free && world.is_passable(c.0, c.1, c.2)
                || world.is_air(c.0, c.1, c.2)
                    && in_any_box(rules.boxes, c.0, c.1, c.2)
                    && !wet_plan(c)
                    && !takes_water(plan, c))
            && !world.touches_fluid_side_or_top(c.0, c.1, c.2)
            && ![(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, 1), (0, 0, -1)]
                .iter()
                .any(|d| wet_plan((c.0 + d.0, c.1 + d.1, c.2 + d.2)));
        can.then_some(if free { 0 } else { 150 })
    };
    // a block of the build that can be taken out and put back
    let gate = |c: Pos| {
        rules.through
            && !rules.no_fill.contains(&c)
            && world.info(c.0, c.1, c.2).is_some_and(|b| b.is_solid() && !b.is_unbreakable() && !b.is_falling() && !schem::opens(b.name))
            && plan.cells.get(&c).is_some_and(|w| world.get_block(c.0, c.1, c.2).is_some_and(|s| schem::same(s, *w)))
            && !world.is_kept_beside_build(c.0, c.1, c.2)
            && !world.touches_fluid_side_or_top(c.0, c.1, c.2)
            // (nor one with water in it: that stays as a source. Out of one leaf on the way to the chests it ran into the lava of
            // a stone farm, and two shafts of it were obsidian)
            && !world.get_block(c.0, c.1, c.2).is_some_and(|s| registry::state_values(s).contains(&("waterlogged", "true")))
            // (nor the floor or a wall of a pool still to be filled)
            && !holds_pool(plan, c)
    };
    // (what stands or hangs on it falls off with it and has to be built again)
    let out_cost = |c: Pos| if holds_others(world, c) { 390 } else { 90 };
    let own = |c: Pos| {
        // (one that would not come out neither: the same way was found again 8521 times)
        rules.own.contains(&c)
            && !rules.no_fill.contains(&c)
            && world.is_solid(c.0, c.1, c.2)
            && !plan.cells.get(&c).is_some_and(|w| {
                world
                    .get_block(c.0, c.1, c.2)
                    .is_some_and(|s| schem::same(s, *w))
            })
    };
    let mut open = std::collections::BinaryHeap::new();
    let mut seen: HashMap<Pos, (i32, Pos, Step)> = HashMap::new();
    seen.insert(
        start,
        (
            0,
            start,
            Step {
                to: start,
                put: None,
                dig: None,
                dig2: None,
            },
        ),
    );
    open.push(Reverse((h(start), 0, start)));
    let mut looked = 0;
    while let Some(Reverse((_, g, at))) = open.pop() {
        if seen[&at].0 < g {
            continue;
        }
        if at != start && ok(at) {
            let mut way = Vec::new();
            let mut c = at;
            while c != start {
                let (_, from, step) = seen[&c];
                way.push(step);
                c = from;
            }
            way.reverse();
            return Some(way);
        }
        looked += 1;
        if looked > budget {
            return None;
        }
        let (x, y, z) = at;
        let mut next: Vec<(i32, Step)> = Vec::new();
        let walk = |to: Pos| Step {
            to,
            put: None,
            dig: None,
            dig2: None,
        };
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let (nx, nz) = (x + dx, z + dz);
            if is_standable(world, nx, y + 1, nz) {
                if body(x, y + 2, z) {
                    next.push((18, walk((nx, y + 1, nz))));
                } else if gate((x, y + 2, z)) {
                    next.push((
                        18 + out_cost((x, y + 2, z)),
                        Step {
                            dig: Some((x, y + 2, z)),
                            ..walk((nx, y + 1, nz))
                        },
                    ));
                }
            }
            // (up on a wall with the build over it: that is opened)
            if world.holds(nx, y, nz) && body(x, y + 2, z) {
                let over: Vec<Pos> = [(nx, y + 1, nz), (nx, y + 2, nz)]
                    .into_iter()
                    .filter(|c| !body(c.0, c.1, c.2))
                    .collect();
                if !over.is_empty() && over.iter().all(|c| gate(*c)) {
                    let cost = 18 + over.iter().map(|c| out_cost(*c)).sum::<i32>();
                    next.push((
                        cost,
                        Step {
                            to: (nx, y + 1, nz),
                            put: None,
                            dig: Some(over[0]),
                            dig2: over.get(1).copied(),
                        },
                    ));
                }
            }
            let shut: Vec<Pos> = [(nx, y, nz), (nx, y + 1, nz)]
                .into_iter()
                .filter(|c| !body(c.0, c.1, c.2))
                .collect();
            if !shut.is_empty() {
                if shut.iter().all(|c| gate(*c)) && world.holds(nx, y - 1, nz) {
                    next.push((
                        10 + shut.iter().map(|c| out_cost(*c)).sum::<i32>(),
                        Step {
                            to: (nx, y, nz),
                            put: None,
                            dig: Some(shut[0]),
                            dig2: shut.get(1).copied(),
                        },
                    ));
                }
                continue;
            }
            if is_standable(world, nx, y, nz) {
                next.push((
                    if world.is_water(nx, y, nz) { 20 } else { 10 },
                    walk((nx, y, nz)),
                ));
                continue;
            }
            if let Some(more) = fill((nx, y - 1, nz)) {
                next.push((
                    60 + more,
                    Step {
                        put: Some((nx, y - 1, nz)),
                        ..walk((nx, y, nz))
                    },
                ));
            }
            for d in 1..=rules.deep.max(3) {
                if !body(nx, y - d, nz) || world.is_water(nx, y - d, nz) && d > 2 {
                    break;
                }
                if is_standable(world, nx, y - d, nz) {
                    next.push((
                        12 + 2 * d + if d > 3 { 200 + 10 * d } else { 0 },
                        walk((nx, y - d, nz)),
                    ));
                    break;
                }
            }
        }
        if world.is_water(x, y, z) {
            next.extend(
                [y + 1, y - 1]
                    .into_iter()
                    .filter(|ny| is_standable(world, x, *ny, z))
                    .map(|ny| (20, walk((x, ny, z)))),
            );
        } else if world.is_water(x, y - 1, z) && seen[&at].2.put != Some((x, y - 1, z)) {
            // (afloat: nothing to set a filler on. It bobbed in the pool for minutes, waiting to land)
        } else if let Some(more) = fill((x, y, z)).filter(|_| body(x, y + 2, z)) {
            next.push((
                50 + more,
                Step {
                    put: Some((x, y, z)),
                    ..walk((x, y + 1, z))
                },
            ));
        } else if let Some(more) = fill((x, y, z)).filter(|_| gate((x, y + 2, z))) {
            next.push((
                50 + more + out_cost((x, y + 2, z)),
                Step {
                    put: Some((x, y, z)),
                    dig: Some((x, y + 2, z)),
                    ..walk((x, y + 1, z))
                },
            ));
        }
        // a plant or a wire of the build where it stands, and shut in: it comes out for a filler and goes in again after
        let sprout = world.info(x, y, z).is_some_and(|b| {
            b.is_passable() && !b.is_air() && !b.is_fluid() && !schem::opens(b.name)
        });
        if sprout
            && rules.put
            && in_any_box(rules.boxes, x, y, z)
            && !rules.no_fill.contains(&at)
            && body(x, y + 2, z)
            && !world.touches_fluid_side_or_top(x, y, z)
        {
            next.push((
                300,
                Step {
                    put: Some(at),
                    dig: Some(at),
                    ..walk((x, y + 1, z))
                },
            ));
        }
        let under = (x, y - 1, z);
        if own(under) || gate(under) {
            if let Some(d) = (1..=rules.deep.max(3))
                .take_while(|d| *d == 1 || body(x, y - d, z))
                .find(|d| world.holds(x, y - d - 1, z))
            {
                let through = if own(under) { 0 } else { out_cost(under) - 10 };
                next.push((
                    25 + through + if d > 3 { 200 + 10 * d } else { 0 },
                    Step {
                        dig: Some(under),
                        ..walk((x, y - d, z))
                    },
                ));
            }
        }
        for (cost, step) in next {
            let g = g + cost;
            if seen.get(&step.to).is_none_or(|s| g < s.0) {
                seen.insert(step.to, (g, at, step));
                open.push(Reverse((g + h(step.to), g, step.to)));
            }
        }
    }
    None
}

/// Whether the bot still needs this cell free on its way: where it stands, over its head, and all its trail goes through.
fn on_the_way(steps: &[Step], feet: Pos, c: Pos) -> bool {
    let mut from = feet;
    for s in steps {
        // (up or over an edge: the higher of the two and its head room, down to the lower)
        let (top, low) = (from.1.max(s.to.1) + 1, from.1.min(s.to.1));
        if [from, s.to].iter().any(|b| (b.0, b.2) == (c.0, c.2)) && (low..=top).contains(&c.1)
            || [s.put, s.dig, s.dig2].contains(&Some(c))
        {
            return true;
        }
        from = s.to;
    }
    (feet.0, feet.2) == (c.0, c.2) && (feet.1..=feet.1 + 1).contains(&c.1)
}

/// How many steps of a trail lie behind a bot at these feet. It goes over several cells in one tick: with only the next
/// step looked at, one that had gone past it waited there until the trail ran out, went back and set out again, for minutes.
fn steps_gone(steps: &std::collections::VecDeque<Step>, feet: Pos) -> usize {
    let walks = steps
        .iter()
        .take_while(|s| s.put.is_none() && s.dig.is_none())
        .count();
    // (the first that has to be dug or built may be done too)
    steps
        .iter()
        .take(walks.max(1))
        .rposition(|s| s.to == feet)
        .map_or(0, |i| i + 1)
}

/// The next step of a trail is one from here. (Led off by something else, a bot went for it in a straight line, over an edge.)
fn on_trail(steps: &std::collections::VecDeque<Step>, feet: Pos) -> bool {
    steps.front().is_some_and(|s| {
        (s.to.0 - feet.0).abs() <= 2 && (s.to.2 - feet.2).abs() <= 2 && s.to.1 <= feet.1 + 2
    })
}

/// Nothing to fall or burn in between these feet and the next cell of a trail to walk to. Its own steps go to the cell beside;
/// after something else in between it is farther off, and a bot walked to it straight over the lava it had just poured.
fn sound_between(world: &World, feet: Pos, to: Pos) -> bool {
    let top = feet.1.max(to.1);
    (feet.0.min(to.0)..=feet.0.max(to.0))
        .flat_map(|x| (feet.2.min(to.2)..=feet.2.max(to.2)).map(move |z| (x, z)))
        .filter(|c| *c != (feet.0, feet.2) && *c != (to.0, to.2))
        .all(|(x, z)| {
            (0..=4)
                .map(|d| top - d)
                .find(|y| {
                    world.is_lava(x, *y, z) || world.is_water(x, *y, z) || world.holds(x, *y, z)
                })
                .is_some_and(|y| !world.is_lava(x, y, z))
        })
}

/// The columns free of the build beside a place to stand up on it, within 16 blocks of `target`, with that place: up a
/// pillar there, and on over the build (into a basin over its wall).
fn climbs(world: &World, plan: &schem::Plan, feet: Pos, target: Pos) -> Vec<(Perch, Pos)> {
    let open = |x: i32, y: i32, z: i32| {
        world.is_passable(x, y, z)
            && !world.is_fluid(x, y, z)
            && plan
                .cells
                .get(&(x, y, z))
                .is_none_or(|s| registry::block_info(*s).is_air())
    };
    let mut out = Vec::new();
    for x in target.0 - 16..=target.0 + 16 {
        for z in target.2 - 16..=target.2 + 16 {
            for h in target.1 - 8..=target.1 + 8 {
                if !open(x, h, z) || !open(x, h + 1, z) {
                    continue;
                }
                let on = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .map(|(dx, dz)| (x + dx, h, z + dz))
                    .into_iter()
                    .find(|c| is_standable(world, c.0, c.1, c.2));
                let Some(on) = on else { continue };
                let mut ground = h;
                while open(x, ground - 1, z) && ground > h - 48 {
                    ground -= 1;
                }
                if h < ground + 2 || !world.holds(x, ground - 1, z) {
                    continue;
                }
                let walk = |a: Pos, b: Pos| (a.0 - b.0).abs() + (a.2 - b.2).abs();
                let cost = 2 * (h - ground)
                    + walk((x, 0, z), feet)
                    + (ground - feet.1).abs()
                    + walk(on, target);
                out.push((
                    Perch {
                        cost,
                        top: (x, h, z),
                        ground,
                    },
                    on,
                ));
            }
        }
    }
    out.sort_by_key(|(p, _)| (p.cost, p.top));
    out
}

/// Something stands on this block or hangs on its side that falls off without it (a wire, a torch, a rail).
fn holds_others(world: &World, c: Pos) -> bool {
    [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
        .iter()
        .any(|d| {
            world
                .info(c.0 + d.0, c.1 + d.1, c.2 + d.2)
                .is_some_and(|b| b.is_passable() && !b.is_air() && !b.is_fluid())
        })
}

/// The same in the plan: wires, torches and the like that go when this block goes.
fn hung_on(plan: &schem::Plan, c: Pos) -> Vec<Pos> {
    [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
        .iter()
        .map(|d| (c.0 + d.0, c.1 + d.1, c.2 + d.2))
        .filter(|p| {
            plan.cells.get(p).is_some_and(|w| {
                let b = registry::block_info(*w);
                b.is_passable() && !b.is_air() && !b.is_fluid()
            })
        })
        .collect()
}

/// (the lids stay open for these: the section is handed in and comes back)
const WAITS_BESIDE: &str = "fluid(s) waiting for blocks beside them";

/// Which of its fillers a bot takes down next: one of the top five layers within 24 blocks with none on top, the nearest.
/// (Always the highest: in a register it went from one side to the other for each, and put up 200 for 250 it took down.)
fn next_down(world: &World, left: &[Pos], feet: Pos, held: Option<Pos>) -> Option<Pos> {
    // one it is on its way to stays the next
    if let Some(h) = held.filter(|h| left.contains(h)) {
        return Some(h);
    }
    let near = |c: &Pos| (c.0 - feet.0).abs() <= 24 && (c.2 - feet.2).abs() <= 24;
    let any_near = left.iter().any(near);
    let of = |c: &&Pos| !any_near || near(c);
    let top = left.iter().filter(of).map(|c| c.1).max()?;
    let all: HashSet<Pos> = left.iter().copied().collect();
    left.iter()
        .filter(of)
        .filter(|c| c.1 > top - 5 && !all.contains(&(c.0, c.1 + 1, c.2)))
        .min_by_key(|c| {
            let off = (c.0 - feet.0).pow(2) + (c.2 - feet.2).pow(2) + (c.1 - feet.1 - 1).pow(2);
            // the end of a bridge before its middle, and what it stands on last
            let beside = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .iter()
                .filter(|d| world.is_solid(c.0 + d.0, c.1, c.2 + d.1))
                .count();
            (
                **c == (feet.0, feet.1 - 1, feet.2),
                off / 4,
                beside,
                std::cmp::Reverse(c.1),
                **c,
            )
        })
        .copied()
}

/// The filler it is on its way to, else the one it is digging.
fn on_with(left: &[Pos], way: Option<Pos>, digs: Option<Pos>) -> Option<Pos> {
    [way, digs].into_iter().flatten().find(|c| left.contains(c))
}

/// Down its pillar or up (true: down): as it began, until it has not looked for a way out for five seconds.
fn up_or_down(before: Option<(u64, bool)>, now: u64, pillar: bool) -> bool {
    before
        .filter(|(at, _)| now <= at + 100)
        .map_or(pillar, |(_, down)| down)
}

/// The block a bot in this column stands on or comes down on next, with more under it than it falls unhurt. (Its feet a block
/// high in a jump, two bots dug the filler they had just jumped from and then the one below, and fell 30.)
fn holds_up(world: &World, feet: Pos, c: Pos) -> bool {
    (c.0, c.2) == (feet.0, feet.2)
        && c.1 < feet.1
        && c.1 >= feet.1 - 3
        && !(c.1 + 1..feet.1).any(|y| world.holds(c.0, y, c.2))
        && !(1..=3).any(|d| world.is_water(c.0, c.1 - d, c.2) || world.holds(c.0, c.1 - d, c.2))
}

/// Another bot, its feet here, is up on this block, or on the pillar that stands on it: that is not taken away under it. (It
/// may be a block or two over it, in its jump.)
fn carries(world: &World, feet: Pos, c: Pos) -> bool {
    if (c.0, c.2) != (feet.0, feet.2) || c.1 >= feet.1 || feet.1 - c.1 > 40 {
        return false;
    }
    // (from the top it comes down block by block: one that had nothing left to do stood on its pillar for good)
    // (five blocks at most, that costs it one heart)
    if c.1 == feet.1 - 1 && (1..=5).any(|d| world.holds(c.0, c.1 - d, c.2)) {
        return false;
    }
    let solid = |y: i32| world.holds(c.0, y, c.2);
    let whole = (c.1 + 1..feet.1 - 2).all(solid);
    // (close to the ground it does no harm)
    let high = !(1..=3).any(|d| {
        world.is_water(c.0, c.1 - d, c.2)
            || (solid(c.1 - d) && !world.own_placed.contains(&(c.0, c.1 - d, c.2)))
    }) || feet.1 - c.1 > 3;
    whole && high
}

/// Dug out from under a bot, this block lets it down no farther than it falls unhurt.
fn safe_down(world: &World, c: Pos) -> bool {
    (1..=3).any(|d| world.is_water(c.0, c.1 - d, c.2) || world.holds(c.0, c.1 - d, c.2))
}

/// Fillers a piston of the build pushed on: from where they were placed to where they are now. (A pillar stood before a
/// row of pistons when the build came to life, and one block of it stayed there for good.)
pub(super) fn pushed(world: &World, plan: &schem::Plan, own: &HashSet<Pos>) -> Vec<(Pos, Pos)> {
    let mut out = Vec::new();
    for &c in own.iter().filter(|c| world.is_air(c.0, c.1, c.2)) {
        for (name, d) in [
            ("east", (1, 0, 0)),
            ("west", (-1, 0, 0)),
            ("south", (0, 0, 1)),
            ("north", (0, 0, -1)),
            ("up", (0, 1, 0)),
            ("down", (0, -1, 0)),
        ] {
            let on = |p: Pos| (p.0 + d.0, p.1 + d.1, p.2 + d.2);
            let piston = world
                .get_block(c.0 - d.0, c.1 - d.1, c.2 - d.2)
                .is_some_and(|s| {
                    matches!(registry::block_info(s).name, "piston" | "sticky_piston")
                        && registry::state_values(s).contains(&("facing", name))
                });
            if !piston {
                continue;
            }
            let mut q = on(c);
            for _ in 0..12 {
                if !own.contains(&q) || !world.is_solid(q.0, q.1, q.2) {
                    break;
                }
                q = on(q);
            }
            let free = plan
                .cells
                .get(&q)
                .is_some_and(|w| registry::block_info(*w).is_air());
            if free && !own.contains(&q) && world.is_solid(q.0, q.1, q.2) {
                out.push((c, q));
                break;
            }
        }
    }
    out
}

/// Where a piston pushed the block of the build that belongs in `c`, if it stands in a cell that stays empty. (Two pistons
/// of a row pushed each other's note blocks over the fillers between them; the row was built again behind the first one.)
fn pushed_on(world: &World, plan: &schem::Plan, c: Pos, want: u32) -> Option<Pos> {
    let name = registry::block_info(want).name;
    [
        ("east", (1, 0, 0)),
        ("west", (-1, 0, 0)),
        ("south", (0, 0, 1)),
        ("north", (0, 0, -1)),
        ("up", (0, 1, 0)),
        ("down", (0, -1, 0)),
    ]
    .into_iter()
    .find_map(|(facing, d)| {
        let q = (c.0 + d.0, c.1 + d.1, c.2 + d.2);
        let empty = plan
            .cells
            .get(&q)
            .is_some_and(|w| registry::block_info(*w).is_air());
        let there = world
            .get_block(q.0, q.1, q.2)
            .is_some_and(|s| registry::block_info(s).name == name);
        let piston = |k: i32| {
            world
                .get_block(c.0 - d.0 * k, c.1 - d.1 * k, c.2 - d.2 * k)
                .is_some_and(|s| {
                    matches!(registry::block_info(s).name, "piston" | "sticky_piston")
                        && registry::state_values(s).contains(&("facing", facing))
                })
        };
        (empty && there && (1..=13).any(piston)).then_some(q)
    })
}

/// Sugar cane with no water beside its ground, there or planned: it cannot stand (a farm cut off over its water).
fn dry_cane(world: &World, plan: &schem::Plan, c: Pos, want: u32) -> bool {
    let cane = |s: u32| registry::block_info(s).name == "sugar_cane";
    if !cane(want) {
        return false;
    }
    let mut y = c.1 - 1;
    while plan.cells.get(&(c.0, y, c.2)).is_some_and(|w| cane(*w)) {
        y -= 1;
    }
    let wet = |w: u32| {
        registry::block_info(w).is_fluid()
            || registry::state_values(w).contains(&("waterlogged", "true"))
    };
    ![(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(x, z)| {
        let p = (c.0 + x, y, c.2 + z);
        world.is_water(p.0, p.1, p.2)
            || world.block_name(p.0, p.1, p.2) == Some("frosted_ice")
            || plan.cells.get(&p).is_some_and(|w| wet(*w))
    })
}

/// Where a filler goes for a bucket to be clicked on: a cell beside `c` that stays free or that water runs into later.
/// (Between fences and slabs only a bucket has no place to go: it would fill the fence.)
fn pour_prop(world: &World, plan: &schem::Plan, c: Pos) -> Option<Pos> {
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .map(|(x, z)| (c.0 + x, c.1, c.2 + z))
        .find(|s| {
            plan.cells.get(s).is_none_or(|w| {
                registry::block_info(*w).is_air()
                    || registry::block_info(*w).is_water() && schem::source(*w).is_none()
            }) && (world.is_air(s.0, s.1, s.2)
                || world.is_water(s.0, s.1, s.2) && !world.is_fluid_source(s.0, s.1, s.2))
                && world.find_place_support(s.0, s.1, s.2).is_some()
        })
}

/// Nothing to land on within 16 blocks under these feet.
fn bottomless(world: &World, c: Pos) -> bool {
    !(0..=16).any(|d| {
        world.is_water(c.0, c.1 - d, c.2)
            || world.holds(c.0, c.1 - d - 1, c.2)
            || world.get_block(c.0, c.1 - d - 1, c.2).is_none()
    })
}

/// What the falls on a way cost in health, all of them. (Two of 15 blocks one after the other: each was fine with full
/// health, and two bots died of the second.)
fn bruises(world: &World, feet: Pos, way: &[Step]) -> i32 {
    let mut at = feet;
    way.iter()
        .map(|s| {
            let deep = at.1 - s.to.1;
            at = s.to;
            if world.is_water(at.0, at.1, at.2) {
                0
            } else {
                (deep - 3).max(0)
            }
        })
        .sum()
}

/// Who steps off here falls into lava.
fn over_lava(world: &World, c: Pos) -> bool {
    (0..=16)
        .map(|d| (c.0, c.1 - d, c.2))
        .find(|p| world.is_lava(p.0, p.1, p.2) || world.holds(p.0, p.1, p.2))
        .is_some_and(|p| world.is_lava(p.0, p.1, p.2))
}

/// The lid of a fluid that is closed in on all sides: once it stands nobody gets a bucket in any more, so it comes after
/// the fluid (a glass tube of water was closed and stayed dry, with the last bots in it).
fn lid(plan: &schem::Plan, c: Pos) -> bool {
    let stands = |p: Pos, fluid: bool| {
        plan.cells.get(&p).is_some_and(|w| {
            let b = registry::block_info(*w);
            b.is_solid() || fluid && b.is_fluid()
        })
    };
    stands(c, false)
        && plan
            .cells
            .get(&(c.0, c.1 - 1, c.2))
            .is_some_and(|w| registry::block_info(*w).is_fluid() && schem::source(*w).is_some())
        && [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .iter()
            .all(|(x, z)| stands((c.0 + x, c.1 - 1, c.2 + z), true))
}

/// A source with walls on all sides and more of the fluid on top: a shaft, into which a bucket reaches four blocks.
fn in_shaft(plan: &schem::Plan, c: Pos) -> bool {
    let source = |p: Pos| plan.cells.get(&p).and_then(|w| schem::source(*w));
    source(c).is_some()
        && source((c.0, c.1 + 1, c.2)) == source(c)
        && [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().all(|(x, z)| {
            plan.cells
                .get(&(c.0 + x, c.1, c.2 + z))
                .is_some_and(|w| registry::block_info(*w).is_solid())
        })
}

/// The wall of a shaft in which a cell two or more below is still dry. (Six shafts of nine lava sources were walled up
/// before the first bucket, and the lower ones were out of reach from anywhere.)
fn walls_up(plan: &schem::Plan, dry: &HashSet<Pos>, c: Pos) -> bool {
    [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(x, z)| {
        (2..=24).map(|d| (c.0 + x, c.1 - d, c.2 + z)).any(|q| {
            dry.contains(&q)
                && in_shaft(plan, q)
                && plan
                    .cells
                    .get(&(q.0, c.1, q.2))
                    .is_some_and(|w| schem::source(*w).is_some())
        })
    })
}

/// A block with water in it, closed in by the build on all sides: it takes its water from the top, before the next block
/// stands on it. (Leaves in two shafts, eight high, stayed dry behind their walls.)
fn buried(plan: &schem::Plan, c: Pos) -> bool {
    takes_water(plan, c)
        && [
            (1, 0, 0),
            (-1, 0, 0),
            (0, 0, 1),
            (0, 0, -1),
            (0, 1, 0),
            (0, -1, 0),
        ]
        .iter()
        .all(|d| {
            plan.cells
                .get(&(c.0 + d.0, c.1 + d.1, c.2 + d.2))
                .is_some_and(|w| registry::block_info(*w).is_solid())
        })
}

/// A source of the plan stands here.
pub(super) fn poured_as_planned(world: &World, plan: &schem::Plan, c: Pos) -> bool {
    let source = |s: u32| schem::source(s);
    plan.cells.get(&c).is_some_and(|w| {
        source(*w).is_some()
            && world
                .get_block(c.0, c.1, c.2)
                .is_some_and(|s| source(s) == source(*w))
    })
}

fn takes_water(plan: &schem::Plan, c: Pos) -> bool {
    plan.finish.get(&c).is_some_and(|w| {
        registry::state_values(*w)
            .iter()
            .any(|p| p.0 == "waterlogged" && p.1 == "true")
    })
}

/// What waits for the water in a buried block: the one on it, and its shaft's walls from two over it up.
fn shuts_dry(plan: &schem::Plan, thirsty: &HashSet<Pos>, c: Pos) -> bool {
    !thirsty.is_empty()
        && (thirsty.contains(&(c.0, c.1 - 1, c.2))
            || [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(x, z)| {
                takes_water(plan, (c.0 + x, c.1, c.2 + z))
                    && (2..=24).any(|d| thirsty.contains(&(c.0 + x, c.1 - d, c.2 + z)))
            }))
}

/// The next block of the build over a fluid's cell (up to 24 over it) is not there yet.
fn roof_to_come(world: &World, plan: &schem::Plan, c: Pos) -> bool {
    let roof = (1..=24).map(|d| (c.0, c.1 + d, c.2)).find(|p| {
        plan.cells
            .get(p)
            .is_some_and(|w| !registry::block_info(*w).is_air())
    });
    roof.is_some_and(|p| {
        !registry::block_info(plan.cells[&p]).is_fluid() && world.is_air(p.0, p.1, p.2)
    })
}

/// The cells one can walk between and to this chest and back (up and down a block at a time).
fn ground_round(world: &World, chest: Pos, budget: usize) -> HashSet<Pos> {
    let mut seen: HashSet<Pos> = HashSet::new();
    let mut next = std::collections::VecDeque::new();
    for x in -2..=2 {
        for z in -2..=2 {
            for y in -2..=1 {
                let c = (chest.0 + x, chest.1 + y, chest.2 + z);
                if is_standable(world, c.0, c.1, c.2) && seen.insert(c) {
                    next.push_back(c);
                }
            }
        }
    }
    while let Some(c) = next.pop_front() {
        if seen.len() >= budget {
            break;
        }
        for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for y in -1..=1 {
                let q = (c.0 + x, c.1 + y, c.2 + z);
                // (room for the head over the lower of the two)
                let head = if y > 0 {
                    (c.0, c.1 + 2, c.2)
                } else {
                    (q.0, c.1 + 1, q.2)
                };
                if is_standable(world, q.0, q.1, q.2)
                    && movement::is_open_for_body(world, head.0, head.1, head.2)
                    && seen.insert(q)
                {
                    next.push_back(q);
                }
            }
        }
    }
    seen
}

/// The way on foot from `feet` to the nearest cell where a pillar can go up: dry, now and in the build, with nothing over it.
/// (Back from the chests through a door of signs, a bot stood at the bottom of a dry water shaft for 45 minutes.)
fn way_to_open(world: &World, plan: &schem::Plan, feet: Pos, budget: usize) -> Option<Vec<Pos>> {
    let empty = |c: Pos| {
        plan.cells
            .get(&c)
            .is_none_or(|w| registry::block_info(*w).is_air())
    };
    let good = |c: Pos| {
        world.is_air(c.0, c.1, c.2)
            && world.holds(c.0, c.1 - 1, c.2)
            && !world.touches_fluid_side_or_top(c.0, c.1, c.2)
            && !world.would_shut_container(c.0, c.1, c.2)
            && (0..=48).all(|d| empty((c.0, c.1 + d, c.2)) && !world.is_solid(c.0, c.1 + d, c.2))
    };
    let mut from: HashMap<Pos, Pos> = HashMap::from([(feet, feet)]);
    let mut next = std::collections::VecDeque::from([feet]);
    while let Some(c) = next.pop_front() {
        if c != feet && good(c) {
            let mut way = vec![c];
            while from[way.last().unwrap()] != *way.last().unwrap() {
                way.push(from[way.last().unwrap()]);
            }
            way.pop();
            way.reverse();
            return Some(way);
        }
        if from.len() >= budget {
            break;
        }
        // (straight on in water first: a way down a shaft that went from side to side took longer than its air lasted)
        for y in [-1, 1] {
            let q = (c.0, c.1 + y, c.2);
            if world.is_water(c.0, c.1, c.2)
                && world.is_water(q.0, q.1, q.2)
                && !from.contains_key(&q)
                && is_standable(world, q.0, q.1, q.2)
            {
                from.insert(q, c);
                next.push_back(q);
            }
        }
        for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for y in -1..=1 {
                let q = (c.0 + x, c.1 + y, c.2 + z);
                let head = if y > 0 {
                    (c.0, c.1 + 2, c.2)
                } else {
                    (q.0, c.1 + 1, q.2)
                };
                if !from.contains_key(&q)
                    && is_standable(world, q.0, q.1, q.2)
                    && movement::is_open_for_body(world, head.0, head.1, head.2)
                {
                    from.insert(q, c);
                    next.push_back(q);
                }
            }
        }
    }
    None
}

/// The schematic's cells in these boxes. (A section's box is as high as numbers go: cell by cell through it never ended.)
fn cells_within<'a>(plan: &'a schem::Plan, boxes: &'a [Box3]) -> impl Iterator<Item = Pos> + 'a {
    plan.cells
        .keys()
        .copied()
        .filter(|c| in_any_box(boxes, c.0, c.1, c.2))
}

/// Floor or wall of a cell with a source.
fn holds_pool(plan: &schem::Plan, c: Pos) -> bool {
    [(0, 1, 0), (1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1)]
        .iter()
        .any(|d| {
            plan.cells
                .get(&(c.0 + d.0, c.1 + d.1, c.2 + d.2))
                .is_some_and(|w| schem::source(*w).is_some())
        })
}

/// What water and lava make of each other, in a build with both: a cobblestone farm is at work while the last blocks go in.
fn farmed(plan: &schem::Plan, name: &str) -> bool {
    let has = |bucket: &str| {
        plan.cells
            .values()
            .any(|w| schem::source(*w) == Some(bucket))
    };
    matches!(name, "cobblestone" | "stone" | "obsidian")
        && has("lava_bucket")
        && has("water_bucket")
}

/// Cells of the build near a fluid's that are not built yet: poured now it would run out, or wash them away.
fn unbuilt_near(world: &World, plan: &schem::Plan, c: Pos) -> bool {
    let open = |p: Pos| {
        world
            .get_block(p.0, p.1, p.2)
            .is_some_and(|s| registry::block_info(s).is_air() || registry::block_info(s).is_fluid())
    };
    // still to come there, and the fluid would run into it. (Not what itself needs the water.)
    let to_come = |p: Pos| {
        !lid(plan, p)
            && open(p)
            && plan.cells.get(&p).is_some_and(|w| {
                let b = registry::block_info(*w);
                !b.is_air()
                    && !b.is_fluid()
                    && b.name != "sugar_cane"
                    && !schem::comes_along(*w)
                    && schem::item_for(*w).is_some()
            })
    };
    let mut seen = HashSet::from([c]);
    let mut next = std::collections::VecDeque::from([(c, 0)]);
    while let Some((p, n)) = next.pop_front() {
        let down = (p.0, p.1 - 1, p.2);
        if to_come(down) {
            return true;
        }
        let falls = open(down)
            && !plan
                .cells
                .get(&down)
                .is_some_and(|w| schem::source(*w).is_some());
        if falls && c.1 - down.1 <= 24 && seen.insert(down) {
            next.push_back((down, 0));
        }
        for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let q = (p.0 + x, p.1, p.2 + z);
            if to_come(q) {
                return true;
            }
            if n < 7 && !falls && open(q) && seen.len() < 600 && seen.insert(q) {
                next.push_back((q, n + 1));
            }
        }
    }
    false
}

/// The faces a block may be placed on.
fn open_faces(want: u32) -> Vec<Direction> {
    if registry::block_info(want).is_falling() {
        return vec![Direction::Up];
    }
    let mut faces = Vec::new();
    for c in schem::clicks(want) {
        if !faces.contains(&c.face) {
            faces.push(c.face);
        }
    }
    faces
}

/// Where a filler block helps a schematic block that has nothing to be clicked onto: beside or under it, on a face the
/// block can go on, or the lowest cell of the column up to there.
fn scaffold_cell(world: &World, plan: &schem::Plan, cell: Pos, want: u32) -> Option<Pos> {
    let planned = |c: &Pos| {
        plan.cells
            .get(c)
            .is_some_and(|s| !registry::block_info(*s).is_air())
    };
    let faces = open_faces(want);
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
        // over it with nothing there to hold a filler (a chain between two chests): from a block beside that one
        if !ok && matches!(face, Direction::Down) {
            let over = (cell.0, cell.1 + 1, cell.2);
            let beside = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .map(|(x, z)| (over.0 + x, over.1, over.2 + z))
                .into_iter()
                .find(|c| {
                    !planned(c)
                        && !planned(&over)
                        && world.is_air(c.0, c.1, c.2)
                        && world.find_place_support(c.0, c.1, c.2).is_some()
                });
            if let Some(c) = beside.filter(|_| best.is_none_or(|b| b.0 > 1)) {
                best = Some((1, c));
            }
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

/// Which block of a schematic comes first: the lowest layer, in it what hangs or stands on others last (but before the next
/// layer, which may shut it in: grass under a floor), then the nearest.
type PlaceRank = (i32, bool, i64);

fn is_tnt(want: u32) -> bool {
    registry::block_info(want).name == "tnt"
}

/// Blocks other than TNT are still to be placed and not given up. (A stone farm went off with its lava shafts half filled.)
fn more_than_tnt(place: &[(Pos, u32)], given_up: impl Fn(&Pos) -> bool) -> bool {
    place.iter().any(|(c, w)| !is_tnt(*w) && !given_up(c))
}

/// When to look into the chests again for what they had none of: after 10, 20 and 40 s, then not any more.
fn next_look(now: u64, times: u32) -> u64 {
    if times > 3 {
        u64::MAX
    } else {
        now + (100 << times)
    }
}

/// The block that belongs here is out on the arm of a sticky piston, which draws it back when its signal goes off. (Its bot
/// took the block down and the piston apart five times, and gave up on both.)
fn held_out(world: &World, plan: &schem::Plan, c: Pos, want: u32, is: u32) -> bool {
    registry::block_info(is).name == "piston_head"
        && registry::block_info(want).name != "piston_head"
        && registry::state_values(is).contains(&("type", "sticky"))
        && pushed_on(world, plan, c, want).is_some()
}

/// A sticky piston holds this block out.
pub(super) fn on_sticky_arm(world: &World, c: Pos) -> bool {
    [
        ("east", (1, 0, 0)),
        ("west", (-1, 0, 0)),
        ("south", (0, 0, 1)),
        ("north", (0, 0, -1)),
        ("up", (0, 1, 0)),
        ("down", (0, -1, 0)),
    ]
    .into_iter()
    .any(|(facing, d)| {
        world
            .get_block(c.0 - d.0, c.1 - d.1, c.2 - d.2)
            .is_some_and(|s| {
                let v = registry::state_values(s);
                registry::block_info(s).name == "piston_head"
                    && v.contains(&("type", "sticky"))
                    && v.contains(&("facing", facing))
            })
    })
}

/// A piston at rest with a redstone block before it: two layers later than its own, when the wires that hold it there are
/// down. (Its signal came on in between, and it pushed the block out of its place.)
fn moves_power(plan: &schem::Plan, c: Pos, want: u32) -> bool {
    if !matches!(registry::block_info(want).name, "piston" | "sticky_piston") {
        return false;
    }
    let values = registry::state_values(want);
    let d = match values.iter().find(|v| v.0 == "facing").map(|v| v.1) {
        Some("north") => (0, 0, -1),
        Some("south") => (0, 0, 1),
        Some("west") => (-1, 0, 0),
        Some("east") => (1, 0, 0),
        Some("up") => (0, 1, 0),
        _ => (0, -1, 0),
    };
    values.contains(&("extended", "false"))
        && plan
            .cells
            .get(&(c.0 + d.0, c.1 + d.1, c.2 + d.2))
            .is_some_and(|w| registry::block_info(*w).name == "redstone_block")
}

/// Where that redstone block goes, if it is not there yet.
fn front_to_come(world: &World, plan: &schem::Plan, c: Pos, want: u32) -> Option<Pos> {
    [
        (1, 0, 0),
        (-1, 0, 0),
        (0, 0, 1),
        (0, 0, -1),
        (0, 1, 0),
        (0, -1, 0),
    ]
    .into_iter()
    .map(|d| (c.0 + d.0, c.1 + d.1, c.2 + d.2))
    .find(|q| {
        plan.cells
            .get(q)
            .is_some_and(|w| registry::block_info(*w).name == "redstone_block")
    })
    .filter(|q| {
        moves_power(plan, c, want) && world.block_name(q.0, q.1, q.2) != Some("redstone_block")
    })
}

/// The cell the bot stands in is the last of its layer: it is the nearest one, and with a second open cell beside it the
/// bot stepped out of the one into the other and back for good.
fn place_rank(me: [f64; 3], c: Pos, want: u32) -> PlaceRank {
    let d2 = (f64::from(c.0) + 0.5 - me[0]).powi(2) + (f64::from(c.2) + 0.5 - me[2]).powi(2);
    (
        c.1 * 2 + i32::from(schem::is_attached(want)),
        !registry::block_info(want).is_passable() && body_in(me, c),
        d2 as i64,
    )
}

/// A state for the log, as the game writes it.
fn describe(state: u32) -> String {
    let props: Vec<String> = registry::state_values(state)
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    format!("{}[{}]", registry::block_info(state).name, props.join(","))
}

/// Half a block taller than a full one: no jump is high enough to put it under the own feet.
fn over_a_jump(name: &str) -> bool {
    name.ends_with("_wall") || name.ends_with("_fence") || name.ends_with("_fence_gate")
}

/// Nothing under the middle of the bot: the cell beside it whose floor holds it, if there is room for it.
fn on_edge(world: &World, xyz: [f64; 3]) -> Option<Pos> {
    let f = (
        xyz[0].floor() as i32,
        xyz[1].floor() as i32,
        xyz[2].floor() as i32,
    );
    if world.holds(f.0, f.1 - 1, f.2) || world.is_water(f.0, f.1, f.2) {
        return None;
    }
    let mut beside: Vec<Pos> = (-1..=1)
        .flat_map(|x| (-1..=1).map(move |z| (f.0 + x, f.1, f.2 + z)))
        .filter(|c| *c != f && body_in(xyz, *c))
        .collect();
    beside.sort_by_key(|c| (c.0 - f.0).abs() + (c.2 - f.2).abs());
    beside
        .into_iter()
        .find(|c| world.holds(c.0, c.1 - 1, c.2) && is_standable(world, c.0, c.1, c.2))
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
        self.hand_on_own_blocks();
        if let Some(key) = self.schem_key().filter(|_| outcome == "DONE") {
            if let Ok(mut all) = super::sections().lock() {
                all.entry(key)
                    .or_default()
                    .done
                    .extend(self.active_lease.as_ref().unwrap().boxes.iter().cloned());
            }
        }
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

    /// So are fewer fillers. (A register's 1,100 were taken down at 80 a minute when the five minutes without a block built
    /// were over.)
    /// (Nor the fewest ever alone: with those of others taken on the number went up, and a bot that had taken 450 down in five
    /// minutes was sent home for doing nothing. Each cell counts once, or up and down again would go on for ever.)
    fn tears_down(&mut self, c: Pos) {
        let n = self.world.own_placed.len();
        self.job().tearing = true;
        if let Some(last) = self.job().tears.replace(c).filter(|l| *l != c) {
            if !self.world.own_placed.contains(&last) && self.job().torn.insert(last) {
                self.job_progress();
            }
        }
        if self.job().fillers_min.is_none_or(|m| n < m) {
            self.job().fillers_min = Some(n);
            self.job_progress();
        }
    }

    /// Fewer cells left than ever before is progress.
    fn job_left(&mut self, left: usize) {
        if self.job().left.is_none_or(|l| left < l) {
            self.job().left = Some(left);
            // (eight ways out through the build for a whole section were used up, and the bot sat in a shaft for good)
            self.job().let_free = 0;
            self.job_progress();
        }
    }

    /// Of these cells what was given up just now is only put off, see put_off.
    fn not_yet(&mut self, before: &HashSet<Pos>, these: Vec<Pos>) {
        for c in these {
            let why = self.job().skipped.get(&c).copied();
            if !before.contains(&c) && why.is_some_and(|w| w.contains("reach")) && self.put_off(c) {
                self.job().skipped.remove(&c);
            }
        }
    }

    /// A block that takes water and has none yet.
    fn is_dry(&self, c: Pos) -> bool {
        self.world.built.as_ref().is_some_and(|p| takes_water(p, c))
            && self.world.get_block(c.0, c.1, c.2).is_some_and(|s| {
                !registry::state_values(s)
                    .iter()
                    .any(|p| p.0 == "waterlogged" && p.1 == "true")
            })
    }

    /// A fluid it does not get to now, with the build about to close over it: three times put off by half a minute, and what
    /// would shut it in waits. (Given up at once, the next leaf went on top, and nobody ever got to it again.) False: enough.
    fn put_off(&mut self, cell: Pos) -> bool {
        let until = self.tick_num + 600;
        let j = self.job();
        let n = j.put_off.entry(cell).or_default();
        *n += 1;
        let on = *n <= 3;
        if on {
            j.later.insert(cell, until);
            (j.trail, j.perch, j.no_perch, j.pouring) = (None, None, None, None);
            crate::ledger::emit(json!({"event":"put_off","worker":self.name,"cell":cell}));
        }
        on
    }

    fn job_skip(&mut self, cell: Pos, why: &'static str) {
        self.log_skip(cell, why);
        self.job().skipped.insert(cell, why);
        // (still to rise on it, a bot gave the same block up 5939 times)
        if self.job().rise == Some(cell) {
            self.job().rise = None;
        }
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
        let need: Vec<(String, u32)> = need.into_iter().filter(|(k, _)| !self.out_of(k)).collect();
        if !has_base || need.is_empty() {
            return false;
        }
        // (already on its way there: begun anew every five seconds, a trip never ran out of time, and a bot without a
        // filler stood on top of a tower for two hours)
        if self.trip.is_some() {
            return false;
        }
        let names: Vec<&str> = need.iter().map(|n| n.0.as_str()).collect();
        let reason = format!("material {}", names.join(","));
        let cells = self.active_lease.as_ref().and_then(|l| l.job.cells.clone());
        let mut wants: HashSet<String> = need
            .iter()
            .chain(&self.filler_need())
            .map(|n| n.0.clone())
            .collect();
        wants.extend(
            cells
                .iter()
                .flat_map(|c| c.iter())
                .filter(|(c, _)| !self.as_planned(*c))
                .filter_map(|(_, w)| schem::item_for(*w)),
        );
        self.job().wants = wants;
        self.job_need = need;
        self.job().fetching = true;
        self.job().leaving = None;
        self.job().trail = None;
        (self.job().home, self.job().home_since) = (None, None);
        self.start_trip(reason);
        true
    }

    /// The chests had none of it, and it is not yet time for the next look.
    fn out_of(&self, kind: &str) -> bool {
        self.active_lease
            .as_ref()
            .and_then(|l| l.job.unavailable.get(kind))
            .is_some_and(|u| u.0 > self.tick_num)
    }

    /// The chests had none of it, but there is going to be another look.
    fn looks_again(&self, kind: &str) -> bool {
        self.active_lease
            .as_ref()
            .and_then(|l| l.job.unavailable.get(kind))
            .is_some_and(|u| u.0 > self.tick_num && u.0 != u64::MAX)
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
        if self.tick_num % 40 == 0 {
            self.follow_pushed_blocks();
            self.forget_dug_blocks();
            self.hand_on_moved_blocks();
            self.hand_on_far_blocks();
            self.tell_own_blocks();
        }
        if now_ms() >= expires {
            self.pending_break = None;
            self.stepper.clear_path();
            return Ok(true);
        }
        if self.job().fetching {
            // back from the base: what it had none of is not asked for again
            // for a while (another bot had emptied the chest a moment before it was filled up again), and the fourth
            // time not at all
            let now = self.tick_num;
            for (k, _) in self.job_need.clone() {
                if self.inv.count_kind(&k) == 0 {
                    let e = self.job().unavailable.entry(k).or_default();
                    e.1 += 1;
                    e.0 = next_look(now, e.1);
                }
            }
            self.job().fetching = false;
            self.job().leaving = None;
        }
        if self.tick_num > quiet + QUIET_TICKS || self.job().time_up {
            // (out of the build first: two bots stayed in it, each in a hole its own size, and the server took no block there
            // from anyone for the rest of the job)
            if let Some(plan) = self.world.built.clone().filter(|_| kind == "SCHEM_BUILD") {
                if !std::mem::replace(&mut self.job().time_up, true) {
                    let j = self.job();
                    (j.leaving, j.left_off, j.way_out, j.trail, j.toward) =
                        (None, false, None, None, None);
                    self.end_trip(tx, "time up").await?;
                    self.stepper.clear_path();
                    self.path_target = None;
                }
                if self.walled_in(tx, &plan).await? {
                    return Ok(true);
                }
            }
            self.finish_job(tx, "DEFERRED", "no progress in 5 minutes".into())
                .await?;
            return Ok(true);
        }
        // (a minute without progress: something else first, whatever keeps it from this one)
        if kind == "SCHEM_BUILD"
            && self.tick_num % 600 == 0
            && self.tick_num > quiet + 1200
            && self.trip.is_none()
        {
            // (each cell once: put off again every 30 s for 30 s, the last one left was never worked on again)
            if let Some(c) = self
                .held()
                .or(self.job().finishing)
                .filter(|c| self.job().left_once.insert(*c))
            {
                let until = self.tick_num + 300;
                crate::ledger::emit(
                    json!({"event":"other_first","worker":self.name,"cell":c,"doing":self.job().doing.clone()}),
                );
                let j = self.job();
                j.later.insert(c, until);
                (j.trail, j.perch, j.finishing) = (None, None, None);
                self.stepper.clear_path();
                self.path_target = None;
            }
        }
        if self.tick_num % 200 == 0 && self.tick_num > quiet + 400 {
            // 20 s without progress: what it is at
            let j = &self.active_lease.as_ref().unwrap().job;
            crate::ledger::emit(
                json!({"event":"job_waits","worker":self.name,"kind":kind,"left":j.left,"said":j.said,"doing":j.doing,"way":j.way,"pos":self.pose.xyz,
                    "path_target":self.path_target,"has_path":self.stepper.has_path(),"clicked":format!("{:?}", j.clicked),
                    "climb":format!("{:?}", j.climb),"let_free":j.let_free,"tearing":j.tearing,"opened":j.opened,"late":j.fillers_late,"wait_until":j.wait_until,"later":j.later.len(),"skipped":j.skipped.len(),
                    "moves":self.moves,"next":self.stepper.waypoints.iter().take(4).collect::<Vec<_>>(),"vy":self.stepper.vy,"ground":self.stepper.on_ground,"pending_places":self.pending_places.len(),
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
        let trail = self.job().trail.as_ref().is_some_and(|w| w.0 == target);
        if !trail
            && (self.stepper.on_ground || self.stepper.in_water)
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
        if self.world.built.is_some() {
            return self.climb_perch(tx, target, ok).await;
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
    pub(super) fn as_planned(&self, c: Pos) -> bool {
        let want = self
            .world
            .built
            .as_ref()
            .and_then(|p| p.cells.get(&c).copied());
        want.zip(self.world.get_block(c.0, c.1, c.2))
            .is_some_and(|(want, state)| schem::same(state, want))
    }

    /// The planned block, and not a note block with the note of another. (Pistons pushed a row of them on by one in a section
    /// that was done: the right block in each place, and one of them with its neighbour's note.)
    pub(super) fn as_wanted(&self, c: Pos) -> bool {
        self.as_planned(c)
            && !self
                .world
                .built
                .as_ref()
                .is_some_and(|p| out_of_tune(&self.world, p, c))
    }

    /// The cell the bot is on its way to: it stays the next one. (By distance alone another was nearer after two steps, and
    /// the bot went to and fro between the two for good.)
    fn held(&self) -> Option<Pos> {
        let j = &self.active_lease.as_ref()?.job;
        self.path_target
            .filter(|_| self.stepper.has_path())
            .or(j.trail.as_ref().map(|w| w.0))
            .or(j.perch.map(|p| p.0))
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
        // (and the one it is digging: afloat, its feet a block higher and lower in turn, another was the nearest every other
        // tick, and it began the same two 2300 times)
        // (its way may lead to something that is no filler, or gone: that is no reason to leave the one it digs)
        let (way, digs) = (self.held(), self.pending_break.as_ref().map(|p| p.pos));
        let others = self.feet_of_others();
        let j = &self.active_lease.as_ref()?.job;
        let left: Vec<Pos> = self
            .world
            .own_placed
            .iter()
            .filter(|c| {
                !j.skipped.contains_key(c)
                    && !j.props.contains_key(c)
                    // (too far off to see: it goes there and looks)
                    && (self.world.is_solid(c.0, c.1, c.2) || j.fetched.contains(c) && !self.world.chunks.contains_key(&(c.0 >> 4, c.2 >> 4)))
                    && !self.world.is_kept(c.0, c.1, c.2)
                    && !self.as_planned(**c)
                    // (its piston draws it back: the bots of the section next door took it away each time)
                    && !on_sticky_arm(&self.world, **c)
                    && !others.iter().any(|f| carries(&self.world, *f, **c))
                    // (the way there may lead farther off)
                    && (way == Some(**c) || (c.0 - feet.0).abs() <= 400 && (c.2 - feet.2).abs() <= 400)
            })
            .copied()
            .collect();
        next_down(&self.world, &left, feet, on_with(&left, way, digs))
    }

    /// A forgotten filler in a cell of a section that is done: the block that belongs there is this section's now.
    fn close_after_old_blocks(&mut self) {
        let own = self.world.own_placed.iter().copied().collect();
        self.close_again(own);
    }

    /// The first look at a section: what stands there now and is no part of the build stays standing, see take_on_strays.
    fn survey(&mut self, plan: &schem::Plan) {
        let Some(key) = self.schem_key() else { return };
        let Some(b) = self
            .active_lease
            .as_ref()
            .and_then(|l| l.boxes.first())
            .map(|b| (b.x, b.top, b.z))
        else {
            return;
        };
        // (in the cells the build leaves free too: the ground, somebody's house)
        let boxes = &self.active_lease.as_ref().unwrap().boxes;
        let mut stood: HashSet<Pos> = HashSet::new();
        for c in cells_within(plan, boxes) {
            if self.world.is_solid(c.0, c.1, c.2)
                && !self.as_planned(c)
                && !self.world.own_placed.contains(&c)
                && !self.fillers_of_others(&[c])
            {
                stood.insert(c);
            }
        }
        if let Ok(mut all) = super::sections().lock() {
            let s = all.entry(key).or_default();
            if !s.stood.contains_key(&b) {
                s.surveyed.extend(boxes.iter().cloned());
                s.stood.insert(b, stood);
            }
        }
    }

    /// Of these cells those with a block of the build's kinds, or a filler, that did not stand there before it: pistons pushed
    /// them on, and no bot knew them for its own any more.
    fn not_there_before(&self, plan: &schem::Plan, these: &[Pos]) -> Vec<Pos> {
        let Some(key) = self.schem_key() else {
            return Vec::new();
        };
        // (only in sections somebody has looked at before they were built)
        let surveyed = super::sections()
            .lock()
            .ok()
            .and_then(|all| all.get(&key).map(|s| s.surveyed.clone()))
            .unwrap_or_default();
        let (new, put_up): (Vec<Pos>, HashSet<Pos>) = match super::sections().lock() {
            Ok(all) => {
                let Some(s) = all.get(&key) else {
                    return Vec::new();
                };
                let new: Vec<Pos> = these
                    .iter()
                    .copied()
                    .filter(|c| !s.stood.values().any(|before| before.contains(c)))
                    .collect();
                let put_up = new
                    .iter()
                    .copied()
                    .filter(|c| s.fillers.contains(c))
                    .collect();
                (new, put_up)
            }
            Err(_) => return Vec::new(),
        };
        let fillers: HashSet<String> = self
            .filler_need()
            .into_iter()
            .map(|n| n.0)
            .chain(["dirt".to_owned(), "cobblestone".to_owned()])
            .collect();
        new.into_iter()
            .filter(|c| in_any_box(&surveyed, c.0, c.1, c.2))
            .filter(|c| !on_sticky_arm(&self.world, *c) && !self.fillers_of_others(&[*c]))
            .filter(|c| {
                let Some(is) = self.world.get_block(c.0, c.1, c.2) else {
                    return false;
                };
                let name = registry::block_info(is).name;
                // (where a source belongs no stone of a farm grows: that is a filler)
                if plan
                    .cells
                    .get(c)
                    .is_some_and(|w| schem::source(*w).is_some())
                    && name != "obsidian"
                {
                    return true;
                }
                (fillers.contains(name)
                    || plan
                        .cells
                        .values()
                        .any(|w| registry::block_info(*w).name == name))
                    && (put_up.contains(c) || !farmed(plan, name))
            })
            .collect()
    }

    fn take_on_strays(&mut self, plan: &schem::Plan, others: &[Pos]) -> bool {
        let new: Vec<Pos> = others
            .iter()
            .copied()
            .filter(|c| !self.job().amended.contains(c))
            .collect();
        if new.is_empty() {
            return false;
        }
        self.job().amended.extend(new.iter().copied());
        let strays = self.not_there_before(plan, &new);
        if strays.is_empty() {
            return false;
        }
        crate::ledger::emit(json!({"event":"strays","worker":self.name,"cells":strays}));
        self.world.own_placed.extend(strays.iter().copied());
        self.close_again(strays);
        true
    }

    /// The last bot at work goes past every section that is done, once, and puts right what is out or too much there. (A
    /// piston pushed a block into a section that was done, with nobody in sight.) False: nothing to look at.
    async fn look_over(&mut self, tx: &mut WireWriter, plan: &schem::Plan) -> Result<bool> {
        let now = self.tick_num;
        let Some(key) = self.schem_key().filter(|_| self.alone()) else {
            return Ok(false);
        };
        if self.job().tour.is_none() {
            let done = super::sections()
                .lock()
                .ok()
                .and_then(|all| all.get(&key).map(|s| s.done.clone()))
                .unwrap_or_default();
            let done: Vec<Box3> = done
                .into_iter()
                .chain(self.active_lease.as_ref().unwrap().boxes.iter().cloned())
                .collect();
            let mut columns: HashMap<(i32, i32), Vec<Pos>> = HashMap::new();
            for c in plan
                .cells
                .keys()
                .filter(|c| in_any_box(&done, c.0, c.1, c.2))
            {
                columns.entry((c.0 >> 4, c.2 >> 4)).or_default().push(*c);
            }
            self.job().tour = Some((columns, now));
        }
        let Some((mut columns, mut since)) = self.job().tour.take() else {
            return Ok(false);
        };
        let seen: Vec<(i32, i32)> = columns
            .keys()
            .filter(|c| self.world.chunks.contains_key(c))
            .copied()
            .take(8)
            .collect();
        let (mut holes, mut much) = (Vec::new(), Vec::new());
        let mode = self.job().schem_mode.clone();
        for k in &seen {
            since = now;
            for c in columns.remove(k).unwrap_or_default() {
                let (Some(is), Some(&want)) =
                    (self.world.get_block(c.0, c.1, c.2), plan.cells.get(&c))
                else {
                    continue;
                };
                let Some(out) =
                    amend(is, want, &mode).or(out_of_tune(&self.world, plan, c).then_some(true))
                else {
                    continue;
                };
                if self.job().amended.contains(&c)
                    || held_out(&self.world, plan, c, want, is)
                    || out && dry_cane(&self.world, plan, c, want)
                {
                    continue;
                }
                if out { &mut holes } else { &mut much }.push(c);
            }
        }
        let next = {
            let looked = super::sections().lock();
            let f = self.pose.block_pos();
            looked.ok().and_then(|mut all| {
                let s = all.entry(key).or_default();
                s.looked.extend(seen.iter().copied());
                columns
                    .keys()
                    .filter(|c| !s.looked.contains(c))
                    .min_by_key(|c| ((c.0 * 16 + 8 - f.0).abs() + (c.1 * 16 + 8 - f.2).abs(), **c))
                    .copied()
            })
        };
        self.job().tour = Some((columns, since));
        let much = self.not_there_before(plan, &much);
        if !holes.is_empty() || !much.is_empty() {
            crate::ledger::emit(
                json!({"event":"amends","worker":self.name,"holes":holes,"much":much}),
            );
            self.job()
                .amended
                .extend(holes.iter().chain(&much).copied());
            self.world.own_placed.extend(much.iter().copied());
            self.close_again(holes.into_iter().chain(much).collect());
            self.job().section_done = true;
            return Ok(true);
        }
        if !seen.is_empty() {
            return Ok(true);
        }
        // (two minutes without a new one: that is all it gets to)
        let Some(k) = next.filter(|_| now < since + 2400) else {
            return Ok(false);
        };
        self.job().doing = format!("look over {k:?}");
        let y = self.pose.block_pos().1;
        self.step_travel(tx, (k.0 * 16 + 8, y, k.1 * 16 + 8))
            .await?;
        Ok(true)
    }

    /// The bulbs of the whole circuit in sight that this section's work, or another's after them, has lit.
    fn take_on_bulbs(&mut self, plan: &schem::Plan) -> bool {
        if self.job().bulbs.is_none() {
            let all = plan
                .finish
                .iter()
                .filter(|(_, w)| registry::block_info(**w).name.ends_with("copper_bulb"))
                .map(|(c, w)| (*c, *w))
                .collect();
            self.job().bulbs = Some(all);
        }
        let me = self.pose.block_pos();
        let j = &self.active_lease.as_ref().unwrap().job;
        let mine = j.cells.clone().unwrap_or_default();
        let lit: Vec<Pos> = j
            .bulbs
            .iter()
            .flatten()
            .filter(|(c, w)| {
                (c.0 - me.0).abs().max((c.2 - me.2).abs()) <= 48
                    && !j.skipped.contains_key(c)
                    && self
                        .world
                        .get_block(c.0, c.1, c.2)
                        .is_some_and(|s| schem::remembers(s, *w))
            })
            .map(|b| b.0)
            .filter(|c| !mine.iter().any(|m| m.0 == *c))
            .collect();
        if lit.is_empty() {
            return false;
        }
        crate::ledger::emit(json!({"event":"bulbs","worker":self.name,"lit":lit}));
        self.close_again(lit);
        true
    }

    /// These cells of the schematic are this section's now, if anything belongs there.
    pub(super) fn close_again(&mut self, these: Vec<Pos>) {
        let Some(plan) = self.world.built.clone() else {
            return;
        };
        let mut more: Vec<(Pos, u32)> = these
            .iter()
            .filter_map(|c| {
                plan.cells
                    .get(c)
                    .filter(|w| !registry::block_info(**w).is_air())
                    .map(|w| (*c, *w))
            })
            .collect();
        for c in &these {
            self.job().seen_fine.remove(c);
        }
        if let Some(cells) = &mut self.job().cells {
            more.retain(|m| !cells.contains(m));
            if !more.is_empty() {
                let cells = Arc::make_mut(cells);
                cells.extend(more);
                cells.sort_unstable_by_key(|(p, _)| (p.1, p.2, p.0));
            }
        }
    }

    /// What this bot dug open of others' sections and has not closed yet: the section went to another bot while it was at the
    /// chests, and the glass it had come through stayed open.
    pub(super) fn left_open(&self) -> Vec<Pos> {
        let Some(l) = self.active_lease.as_ref() else {
            return Vec::new();
        };
        let Some(cells) = l.job.cells.as_ref() else {
            return Vec::new();
        };
        cells
            .iter()
            .map(|c| c.0)
            .filter(|c| !in_any_box(&l.boxes, c.0, c.1, c.2) && !self.as_planned(*c))
            .collect()
    }

    /// Cells of others' sections it could not close: somebody else may, this section is no worse for them.
    fn give_back_outside(&mut self) -> bool {
        let l = self.active_lease.as_mut().unwrap();
        let (boxes, j) = (&l.boxes, &mut l.job);
        let Some(cells) = &mut j.cells else {
            return false;
        };
        let out: Vec<Pos> = cells
            .iter()
            .map(|c| c.0)
            .filter(|c| !in_any_box(boxes, c.0, c.1, c.2) && j.skipped.contains_key(c))
            .collect();
        if out.is_empty() {
            return false;
        }
        Arc::make_mut(cells).retain(|c| !out.contains(&c.0));
        for c in &out {
            j.skipped.remove(c);
        }
        self.leave_open(out);
        true
    }

    /// Own fillers that stay only because another bot stands on them, see next_teardown.
    fn fillers_under_others(&self) -> Vec<Pos> {
        let others = self.feet_of_others();
        let Some(j) = self.active_lease.as_ref().map(|l| &l.job) else {
            return Vec::new();
        };
        let own = self.world.own_placed.iter().copied();
        own.filter(|c| {
            self.world.is_solid(c.0, c.1, c.2)
                && !self.as_planned(*c)
                && !j.skipped.contains_key(c)
                && others.iter().any(|f| carries(&self.world, *f, *c))
        })
        .collect()
    }

    /// Cells handed on open that nobody closed, with no other bot left to do it.
    fn holes_next_door(&self, plan: &schem::Plan) -> usize {
        let Some(key) = self.schem_key().filter(|_| self.alone()) else {
            return 0;
        };
        let mode = &self.active_lease.as_ref().unwrap().job.schem_mode;
        let open: Vec<Pos> = super::opened()
            .lock()
            .ok()
            .and_then(|all| all.get(&key).map(|o| o.keys().copied().collect()))
            .unwrap_or_default();
        open.into_iter()
            .filter(|c| {
                let (Some(is), Some(&want)) =
                    (self.world.get_block(c.0, c.1, c.2), plan.cells.get(c))
                else {
                    return false;
                };
                amend(is, want, mode) == Some(true)
                    && !held_out(&self.world, plan, *c, want, is)
                    && !dry_cane(&self.world, plan, *c, want)
            })
            .count()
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
                if self.world.own_placed.remove(&cell) {
                    self.note_filler(cell, false);
                    if self.trace_clicks {
                        crate::ledger::emit(
                            json!({"event":"own_dug","worker":self.name,"target":cell}),
                        );
                    }
                }
                self.job_progress();
            }
            DigResult::Wet => self.job_skip(cell, "beside a fluid"),
            // (a piston is just moving something there: a comparator's place was given up for good)
            DigResult::Unbreakable
                if self.world.block_name(cell.0, cell.1, cell.2) == Some("moving_piston") =>
            {
                let now = self.tick_num;
                self.job().later.insert(cell, now + 10);
            }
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
        let j = self.job();
        if j.did.back() != Some(&j.doing) {
            j.did.push_back(j.doing.clone());
            if j.did.len() > 4 {
                j.did.pop_front();
            }
        }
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
        // (what a trip left of its way to the chests)
        if self.job().home.take().is_some() {
            self.job().trail = None;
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
                let n = self.job().built_times.entry(cell).or_default();
                *n += 1;
                if *n > 6 {
                    // (the grass under its own pillar, broken for the pillar and fetched again for four minutes)
                    self.job_skip(cell, "built and broken again and again");
                }
                self.job_progress();
            }
        }
        if now < self.job().wait_until {
            return Ok(());
        }
        // on its own pillar, the head in a pool over it and the feet dry: it does not swim there, and three drowned
        let feet = self.grounded_block_pos();
        if self.air_supply < 200
            && self.stepper.on_ground
            && !self.stepper.in_water
            && self.world.is_water(feet.0, feet.1 + 1, feet.2)
        {
            let under = (feet.0, feet.1 - 1, feet.2);
            self.job().doing = "out from under the water".into();
            if self.world.own_placed.contains(&under)
                && !self.as_planned(under)
                && safe_down(&self.world, under)
            {
                return self.job_dig(tx, under).await;
            }
            self.step_aside();
        }
        let (px, pz) = (self.pose.xyz[0], self.pose.xyz[2]);
        let far = |c: Pos| (f64::from(c.0) + 0.5 - px).hypot(f64::from(c.2) + 0.5 - pz);

        // on its way up to a block, though that leads away from it first (turned back at 20 blocks, eleven bots one after the
        // other never got to a filler in a roof)
        let climbing = self.active_lease.as_ref().and_then(|l| {
            l.job
                .trail
                .as_ref()
                .map(|t| t.0)
                .filter(|t| l.job.perch.is_some_and(|p| p.0 == *t))
        });
        // (nor off its own stair for another job: on each block it put there another one looked nearer, it walked down to that,
        // and back to the stair straight over an edge, four times for each of a farm's last blocks)
        let mid_stair = |c: &Pos| {
            self.active_lease
                .as_ref()
                .and_then(|l| l.job.trail.as_ref())
                .is_some_and(|t| {
                    now <= t.2 + 120
                        && on_trail(&t.1, feet)
                        && (t.1.iter().any(|s| s.put.is_some() || s.dig.is_some())
                            || self
                                .world
                                .own_placed
                                .contains(&(feet.0, feet.1 - 1, feet.2)))
                })
                && (!self.as_planned(*c) || self.is_dry(*c))
        };
        // (the block its trail digs is a step of it: another was placed in between, and it began anew)
        let digs_on = self.pending_break.as_ref().is_none_or(|p| {
            self.active_lease
                .as_ref()
                .and_then(|l| l.job.trail.as_ref())
                .and_then(|t| t.1.front())
                .is_some_and(|s| s.dig == Some(p.pos) || s.dig2 == Some(p.pos))
        });
        if let Some(c) = climbing.filter(|c| far(*c) > 20.0 || digs_on && mid_stair(c)) {
            if self.climb_perch(tx, c, |_, _, _| false).await? {
                self.job_skip(c, "out of reach");
            }
            return Ok(());
        }
        // (at the edge of what is loaded the cell to go to changed with every few steps, and the bot walked to and fro)
        // (all the way to where the work begins: between 20 and 24 blocks off its own pillar against a wall was the nearest wrong
        // block, it dug that and put it up again, and six bots in a row never got into a finished hall)
        if let Some(c) = self.job().toward {
            if far(c) > 20.0 {
                return self.step_travel(tx, c).await;
            }
            self.job().toward = None;
        }

        // what is left, over the whole section
        let mode = self.job().schem_mode.clone();
        self.drop_props();
        let mut dig: Vec<Pos> = Vec::new();
        let mut place: Vec<(Pos, u32)> = Vec::new();
        let mut wrong: Vec<(Pos, u32, u32)> = Vec::new();
        let mut pour: Vec<(Pos, u32)> = Vec::new();
        let (mut foreign, mut cannot, mut unloaded) = (0, 0, None);
        let mut foreign_at = None;
        let mut others: Vec<Pos> = Vec::new();
        let built = self.world.built.clone().context("no schematic")?;
        let boxes = self.active_lease.as_ref().unwrap().boxes.clone();
        let outside = |c: &Pos| !in_any_box(&boxes, c.0, c.1, c.2);
        let done = self.job().section_done;
        let mut fine: Vec<Pos> = Vec::new();
        for &(c, want) in cells.iter() {
            let Some(state) = self.world.get_block(c.0, c.1, c.2) else {
                if !self.world.chunks.contains_key(&(c.0 >> 4, c.2 >> 4)) {
                    let j = &self.active_lease.as_ref().unwrap().job;
                    // (what is in sight of its own section is still looked at: one dug its way out through a pane of it and was done)
                    if done && !outside(&c)
                        || outside(&c) && (j.seen_fine.contains(&c) || j.skipped.contains_key(&c))
                    {
                        continue;
                    }
                    if unloaded.is_none_or(|u| outside(&c) && !outside(&u)) {
                        unloaded = Some(c);
                    }
                    continue;
                }
                // over or under the world
                cannot += usize::from(!registry::block_info(want).is_air());
                continue;
            };
            let j = &self.active_lease.as_ref().unwrap().job;
            let ours = j.placed.contains(&c) || self.world.own_placed.contains(&c);
            if held_out(&self.world, &built, c, want, state) {
                cannot += 1;
                if outside(&c) {
                    fine.push(c);
                }
                continue;
            }
            match cell_work(state, want, &mode, ours) {
                CellWork::Fine if outside(&c) => fine.push(c),
                CellWork::Fine => {}
                CellWork::Dig if j.props.contains_key(&c) => {}
                CellWork::Dig => {
                    if ours && j.tries.contains_key(&c) && j.clicked.is_none() {
                        wrong.push((c, state, want));
                    }
                    dig.push(c);
                }
                CellWork::Place if dry_cane(&self.world, &built, c, want) => cannot += 1,
                CellWork::Place => place.push((c, want)),
                CellWork::Pour => pour.push((c, want)),
                CellWork::Foreign => {
                    foreign += 1;
                    others.push(c);
                    foreign_at.get_or_insert((c, state, want));
                    // (looked at: nothing to come back for)
                    if outside(&c) {
                        fine.push(c);
                    }
                }
                CellWork::CannotBuild => {
                    cannot += 1;
                    if outside(&c) {
                        fine.push(c);
                    }
                }
            }
        }
        self.job().seen_fine.extend(fine);
        if unloaded.is_none() && !self.job().surveyed {
            self.job().surveyed = true;
            self.survey(&built);
        }
        for (c, is, want) in wrong {
            if self.job().seen_wrong.insert(c, is) != Some(is) {
                if let Some(q) = pushed_on(&self.world, &built, c, want) {
                    self.hand_on_block(c, q);
                }
                crate::ledger::emit(
                    json!({"event":"build_other","worker":self.name,"cell":c,"is":describe(is),"want":describe(want)}),
                );
            }
        }
        // (holes it opened by the chests and its section at the far end are never loaded both: it walked from one toward the
        // other and back until the time ran out. The holes first, all the way)
        // (nor the holes at both ends: what is in sight is closed first)
        let part = unloaded.is_some() && {
            let j = &self.active_lease.as_ref().unwrap().job;
            let first = |c: &Pos| outside(c) && !j.skipped.contains_key(c);
            dig.iter().any(first)
                || place.iter().any(|(c, _)| first(c))
                || pour.iter().any(|(c, _)| first(c))
        };
        if part {
            dig.retain(outside);
            place.retain(|(c, _)| outside(c));
            pour.retain(|(c, _)| outside(c));
            unloaded = None;
        }
        if let Some(c) = unloaded {
            let c = (c.0, first.1, c.2);
            self.job().toward = Some(c);
            return self.step_travel(tx, c).await;
        }
        if now % 40 == 0 {
            self.take_on_own_blocks();
        }
        // (an old filler it came for and that is gone already, or the block of the build stands there: out of sight again it was one to fetch again, and a bot went to
        // and fro between two of them until the section ran out of time)
        if !self.job().fetched.is_empty() {
            let world = &self.world;
            let gone: Vec<Pos> = self
                .active_lease
                .as_ref()
                .unwrap()
                .job
                .fetched
                .iter()
                .copied()
                .filter(|c| {
                    world.chunks.contains_key(&(c.0 >> 4, c.2 >> 4))
                        && (!world.is_solid(c.0, c.1, c.2) || self.as_planned(*c))
                })
                .collect();
            for c in gone {
                self.job().fetched.remove(&c);
                self.world.own_placed.remove(&c);
            }
        }
        self.stop_at_edge();
        // (see spills)
        let spills = std::mem::take(&mut self.job().spills);
        for (c, t) in spills {
            if self.world.is_solid(c.0, c.1, c.2) {
                if !self.as_planned(c) {
                    self.world.own_placed.insert(c);
                    self.job().placed.insert(c);
                }
            } else if now < t + 100 {
                self.job().spills.push((c, t));
            }
        }
        let left = dig.len() + place.len() + pour.len();
        let lava = pour
            .iter()
            .filter(|(_, w)| schem::source(*w) == Some("lava_bucket"))
            .count() as u32;
        self.job().pours = (lava, pour.len() as u32 - lava);
        if left > 0 && self.job().leaving.is_some() {
            // on its way out through the build: the hole is closed from outside
            let built = self.world.built.clone().context("no schematic")?;
            if self.walled_in(tx, &built).await? {
                return Ok(());
            }
            if self.job().freeing {
                (self.job().freeing, self.job().leaving) = (false, None);
            }
        }
        if left > 0 && !part {
            self.job_left(left);
        }
        // (a dig under way goes on)
        if let Some(pb) = self
            .pending_break
            .as_ref()
            .map(|p| p.pos)
            .filter(|p| dig.contains(p))
        {
            return self.schem_dig(tx, pb).await;
        }
        if let Some(c) = self.job().rise {
            if let Some((_, want)) = place.iter().find(|(p, _)| *p == c) {
                self.job().doing = format!("rise on {c:?}");
                return self.schem_place(tx, c, *want).await;
            }
            self.job().rise = None;
        }
        // (the filler in a neighbour's cell goes as soon as the block on it stands)
        let back = self
            .active_lease
            .as_ref()
            .unwrap()
            .job
            .borrowed
            .iter()
            .map(|(s, c)| (*s, *c))
            .find(|(s, c)| {
                !self.world.is_solid(s.0, s.1, s.2)
                    && !self.pending_places.iter().any(|p| p.target == *s)
                    || self.as_planned(*c)
                    || self
                        .active_lease
                        .as_ref()
                        .unwrap()
                        .job
                        .skipped
                        .contains_key(c)
            });
        if let Some((s, _)) = back {
            if self.world.own_placed.contains(&s)
                && self.world.is_solid(s.0, s.1, s.2)
                && !self.as_planned(s)
                && !self
                    .active_lease
                    .as_ref()
                    .unwrap()
                    .job
                    .skipped
                    .contains_key(&s)
            {
                self.job().doing = format!("take down {s:?} next door");
                return self.schem_dig(tx, s).await;
            }
            self.job().borrowed.remove(&s);
        }
        let j = &self.active_lease.as_ref().unwrap().job;
        let open = |c: &Pos| !j.skipped.contains_key(c) && j.later.get(c).is_none_or(|t| *t <= now);
        let near =
            |c: &Pos| (f64::from(c.0) + 0.5 - px).powi(2) + (f64::from(c.2) + 0.5 - pz).powi(2);

        // exact mode digs from the top, the rest as it comes: wrong blocks before new ones
        let more = place.iter().any(|(c, _)| open(c));
        if let Some(c) = self.spent_step(&dig) {
            *self.job().tidied.entry(c).or_default() += 1;
            self.job().doing = format!("dig its step {c:?}");
            return self.schem_dig(tx, c).await;
        }
        let next_dig = dig
            .iter()
            .copied()
            .filter(|c| open(c) && !(more && j.steps.contains(c)))
            .min_by(|a, b| b.1.cmp(&a.1).then(near(a).total_cmp(&near(b))));
        let held = self.held();
        let next_dig = held
            .filter(|c| {
                next_dig.is_some() && dig.contains(c) && open(c) && !(more && j.steps.contains(c))
            })
            .or(next_dig);
        if let Some(c) = next_dig {
            self.job().doing = format!("dig {c:?}");
            if far(c) > 20.0 {
                // (the way there may lead so far round that its chunk is out of sight on it)
                self.job().toward = Some(c);
                return self.step_travel(tx, c).await;
            }
            return self.schem_dig(tx, c).await;
        }

        if self.job().open {
            if let Some(c) = self.next_teardown() {
                self.job().doing = format!("take down {c:?} inside");
                return self.schem_dig(tx, c).await;
            }
            let j = self.job();
            (j.open, j.opened) = (false, j.opened + 1);
        }
        if let Some((t, since)) = self.job().opens_for {
            let built = self.world.built.clone().context("no schematic")?;
            if now < since + 600 && !self.job().skipped.contains_key(&t) {
                let one: Vec<(Pos, u32)> = pour.iter().filter(|p| p.0 == t).copied().collect();
                self.job().doing = format!("fill {t:?} through the hole");
                if !one.is_empty() && self.step_pour(tx, &built, &one).await? {
                    return Ok(());
                }
                let one: Vec<(Pos, u32)> = cells.iter().filter(|p| p.0 == t).copied().collect();
                if takes_water(&built, t) && self.step_finish(tx, &built, &one).await? {
                    return Ok(());
                }
            }
            self.job().opens_for = None;
        }
        if !place.is_empty() && self.set_in_reach(tx).await? {
            return Ok(());
        }
        if !pour.is_empty()
            && !place.is_empty()
            && !self.pending_places.iter().any(|p| p.ahead_of.is_some())
        {
            let built = self.world.built.clone().context("no schematic")?;
            let early = self.early_pour(&built, &pour);
            if !early.is_empty() {
                // (a filler in or beside it could not be dug any more)
                let by = |c: &Pos| {
                    early.iter().any(|(f, _)| {
                        (f.0 - c.0).abs() + (f.1 - c.1).abs() + (f.2 - c.2).abs() <= 1
                    })
                };
                let filler = self.world.own_placed.iter().copied().filter(|c| {
                    by(c)
                        && self.world.is_solid(c.0, c.1, c.2)
                        && !self.world.is_kept(c.0, c.1, c.2)
                        && !self.as_planned(*c)
                });
                let j = &self.active_lease.as_ref().unwrap().job;
                if let Some(c) = filler
                    .filter(|c| !j.skipped.contains_key(c) && !j.props.contains_key(c))
                    .max_by_key(|c| (Some(*c) == held, c.1, *c))
                {
                    self.job().doing = format!("take down {c:?} before the fluid");
                    return self.schem_dig(tx, c).await;
                }
                self.job().doing = format!("pour {:?} before its roof", early[0].0);
                let was: HashSet<Pos> = self.job().skipped.keys().copied().collect();
                let on = self.step_pour(tx, &built, &early).await?;
                self.not_yet(&was, early.iter().map(|e| e.0).collect());
                if on {
                    return Ok(());
                }
            }
        }
        // buried blocks that stand, with their walls: their water now, the lowest first
        let plan = self.world.built.clone().context("no schematic")?;
        if self.job().buried.is_none() {
            let found = cells
                .iter()
                .filter(|(c, _)| buried(&plan, *c))
                .copied()
                .collect();
            self.job().buried = Some(Arc::new(found));
        }
        let closed_in = self.job().buried.clone().unwrap();
        let (world, j) = (&self.world, &self.active_lease.as_ref().unwrap().job);
        let dry_yet = |c: Pos| {
            world.get_block(c.0, c.1, c.2).is_some_and(|s| {
                !registry::state_values(s)
                    .iter()
                    .any(|p| p.0 == "waterlogged" && p.1 == "true")
            })
        };
        let soak: Vec<(Pos, u32)> = closed_in
            .iter()
            .filter(|(c, _)| dry_yet(*c) && !j.skipped.contains_key(c))
            .copied()
            .collect();
        let waits = |c: &Pos| j.later.get(c).is_some_and(|t| *t > now) && j.put_off.contains_key(c);
        if !place.is_empty() && !self.pending_places.iter().any(|p| p.ahead_of.is_some()) {
            let shut = |c: Pos| {
                [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, -1, 0)]
                    .iter()
                    .all(|d| world.is_solid(c.0 + d.0, c.1 + d.1, c.2 + d.2))
            };
            let mut ready: Vec<(Pos, u32)> = soak
                .iter()
                .filter(|(c, want)| {
                    !waits(c)
                        && shut(*c)
                        && world
                            .get_block(c.0, c.1, c.2)
                            .is_some_and(|s| schem::same(s, *want))
                })
                .copied()
                .collect();
            let low = ready.iter().map(|r| r.0.1).min();
            ready.retain(|r| Some(r.0.1) == low);
            if !ready.is_empty() {
                let over = ready.iter().map(|r| (r.0.0, r.0.1 + 1, r.0.2)).find(|c| {
                    world.own_placed.contains(c)
                        && world.is_solid(c.0, c.1, c.2)
                        && !self.as_planned(*c)
                        && !j.skipped.contains_key(c)
                });
                if let Some(c) = over {
                    self.job().doing = format!("take down {c:?} before the water");
                    return self.schem_dig(tx, c).await;
                }
                self.job().doing = format!("water into {:?} before it is shut in", ready[0].0);
                let was: HashSet<Pos> = self.job().skipped.keys().copied().collect();
                let on = self.step_finish(tx, &plan, &ready).await?;
                self.not_yet(&was, ready.iter().map(|r| r.0).collect());
                if on {
                    return Ok(());
                }
            }
        }
        let j = &self.active_lease.as_ref().unwrap().job;
        let open = |c: &Pos| !j.skipped.contains_key(c) && j.later.get(c).is_none_or(|t| *t <= now);
        // the lowest block that has something to stand on and is in the bot's pack; what hangs on others last
        let mut carried: HashMap<String, bool> = HashMap::new();
        let mut need: BTreeMap<String, u32> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut best: Option<(PlaceRank, Pos, u32)> = None;
        let mut hanging: Option<(PlaceRank, Pos, Pos)> = None;
        let me = self.pose.xyz;
        let mut stuck: Vec<Pos> = Vec::new();
        let mut borrowed: Option<(Pos, Pos)> = None;
        let mut climbing: Option<(Pos, u32)> = None;
        let mut on_way: Option<(Pos, Pos)> = None;
        let thirsty: HashSet<Pos> = soak.iter().map(|s| s.0).collect();
        let dry: HashSet<Pos> = pour
            .iter()
            .map(|p| p.0)
            .filter(|c| j.skipped.get(c).is_none_or(|why| *why == WAITS_BESIDE))
            .collect();
        let (mut lids, mut short) = (false, false);
        // TNT goes in when all else stands and is filled: what a clock or an observer sets off in a half-built machine blows it up
        let others_open = more_than_tnt(&place, |c| j.skipped.contains_key(c));
        let mut fuse = false;
        let mut on_steps: Vec<Pos> = Vec::new();
        for (c, want) in place.iter().filter(|(c, _)| open(c)) {
            if is_tnt(*want) && (others_open || !j.armed) {
                fuse = true;
                continue;
            }
            if dry.contains(&(c.0, c.1 - 1, c.2)) && lid(&plan, *c)
                || walls_up(&plan, &dry, *c)
                || shuts_dry(&plan, &thirsty, *c)
            {
                lids = true;
                continue;
            }
            // (put in first, it pushed into the place of the block, which never got there)
            if front_to_come(&self.world, &plan, *c, *want).is_some_and(|q| {
                place
                    .iter()
                    .any(|(p, _)| *p == q && !j.skipped.contains_key(p))
            }) {
                continue;
            }
            // (on a step of its own nothing goes for good: closed in, a register's shaft had to be opened again for each of 140)
            let under = (c.0, c.1 - 1, c.2);
            if j.steps.contains(&under)
                && self.world.own_placed.contains(&under)
                && self.world.is_solid(under.0, under.1, under.2)
                && !self.as_planned(under)
                && !j.skipped.contains_key(&under)
                && j.unburied.get(&under).is_none_or(|n| *n < 300)
            {
                on_steps.push(under);
                continue;
            }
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
                short = true;
                continue;
            }
            let mut rank = place_rank(me, *c, *want);
            if moves_power(&plan, *c, *want) {
                rank.0 += 4;
            }
            if best.as_ref().is_some_and(|b| b.0 <= rank) && held != Some(*c) {
                continue;
            }
            if !open_clicks(&self.world, *c, *want).is_empty() {
                if held == Some(*c) {
                    // on its way up to this one: the nearest changes as it goes
                    climbing = Some((*c, *want));
                }
                if best.as_ref().is_none_or(|b| rank < b.0) {
                    best = Some((rank, *c, *want));
                }
            } else if held == Some(*c) || hanging.is_none_or(|h| rank < h.0) {
                match scaffold_cell(&self.world, &plan, *c, *want) {
                    Some(s) => {
                        if held == Some(*c) {
                            on_way = Some((*c, s));
                        }
                        if hanging.is_none_or(|h| rank < h.0) {
                            hanging = Some((rank, *c, s));
                        }
                    }
                    None => {
                        let boxes = &self.active_lease.as_ref().unwrap().boxes;
                        // (what falls off without its block waits for the neighbours': a repeater went on a filler in the place of a
                        // barrel and off again with it nine times in four seconds)
                        let falls = registry::block_info(*want).is_passable();
                        let next_door =
                            open_faces(*want).into_iter().filter(|_| !falls).find(|f| {
                                let n = schem::step(*f);
                                let s = (c.0 - n.0, c.1 - n.1, c.2 - n.2);
                                !in_any_box(boxes, s.0, s.1, s.2)
                                    && plan
                                        .cells
                                        .get(&s)
                                        .is_some_and(|w| !registry::block_info(*w).is_fluid())
                                    && self.world.is_air(s.0, s.1, s.2)
                                    && self.world.find_place_support(s.0, s.1, s.2).is_some()
                            });
                        match next_door.map(schem::step) {
                            Some(n) if borrowed.is_none() => {
                                borrowed = Some((*c, (c.0 - n.0, c.1 - n.1, c.2 - n.2)))
                            }
                            Some(_) => {}
                            None => stuck.push(*c),
                        }
                    }
                }
            }
        }
        if let Some(c) = climbing
            .map(|b| b.0)
            .or(best.map(|b| b.1))
            .and_then(|c| self.step_under(c))
        {
            let j = self.job();
            *j.tidied.entry(c).or_default() += 1;
            j.skipped.remove(&c);
            (j.trail, j.perch, j.lift, j.rise) = (None, None, None, None);
            j.doing = format!("dig its step {c:?} in reach before it is built over");
            self.stepper.clear_path();
            self.path_target = None;
            return self.schem_dig(tx, c).await;
        }
        if let Some((c, want)) = climbing {
            self.job().doing = format!("place {c:?}");
            return self.schem_place(tx, c, want).await;
        }
        if let Some((c, s)) = on_way {
            self.job().doing = format!("scaffold {s:?} for {c:?}");
            return self.schem_scaffold(tx, c, s).await;
        }
        // (what hangs in the air may get its support from the layer over it; two layers on it would be out of reach)
        if let Some((_, c, want)) = best.filter(|b| hanging.is_none_or(|h| b.0.0 <= h.0.0 + 3)) {
            self.job().doing = format!("place {c:?}");
            if far(c) > 20.0 {
                self.job().toward = Some(c);
                return self.step_travel(tx, c).await;
            }
            return self.schem_place(tx, c, want).await;
        }
        if let Some(c) = on_steps
            .into_iter()
            .min_by(|a, b| far(*a).total_cmp(&far(*b)).then(a.cmp(b)))
        {
            *self.job().unburied.entry(c).or_default() += 1;
            self.job().doing = format!("dig its step {c:?} before it is built over");
            if far(c) > 20.0 {
                self.job().toward = Some(c);
                return self.step_travel(tx, c).await;
            }
            return self.schem_dig(tx, c).await;
        }
        // all but the lids stands (and what is on them): the fluids under them first
        if lids && !short && !self.pending_places.iter().any(|p| p.ahead_of.is_some()) {
            if let Some(c) = self.next_teardown().filter(|_| !self.job().poured) {
                self.job().doing = format!("take down {c:?} before the lids");
                return self.schem_dig(tx, c).await;
            }
            self.job().poured = true;
            self.job().doing = "pour under the lids".into();
            if self.step_pour(tx, &plan, &pour).await? {
                return Ok(());
            }
        }
        if fuse && !others_open && !self.pending_places.iter().any(|p| p.ahead_of.is_some()) {
            if let Some(c) = self
                .next_teardown()
                .filter(|_| !pour.is_empty() && !self.job().poured)
            {
                self.job().doing = format!("take down {c:?} before the TNT");
                return self.schem_dig(tx, c).await;
            }
            self.job().poured = true;
            self.job().doing = "pour and set before the TNT".into();
            if self.step_pour(tx, &plan, &pour).await?
                || self.step_finish(tx, &plan, &cells).await?
            {
                return Ok(());
            }
            self.job().armed = true;
            return Ok(());
        }
        if let Some((_, c, under)) = hanging {
            self.job().doing = format!("scaffold {under:?} for {c:?}");
            if far(c) > 20.0 {
                self.job().toward = Some(c);
                return self.step_travel(tx, c).await;
            }
            return self.schem_scaffold(tx, c, under).await;
        }
        // the server's word on the blocks just placed comes before anything is given up or finished
        if self.pending_places.iter().any(|p| p.ahead_of.is_some()) {
            return Ok(());
        }
        self.job().doing = format!("finish, or fetch {order:?}");
        // the blocks stand: fluids into them, then settings, chest halves and rails
        if place
            .iter()
            .all(|(c, _)| self.job().skipped.contains_key(c))
        {
            // (fillers beside a fluid cannot be dug any more)
            if let Some(c) = self
                .next_teardown()
                .filter(|_| !pour.is_empty() && !self.job().poured)
            {
                self.job().doing = format!("take down {c:?}");
                self.tears_down(c);
                return self.schem_dig(tx, c).await;
            }
            if !pour.is_empty() {
                self.job().poured = true;
            }
            if self.step_pour(tx, &plan, &pour).await? {
                return Ok(());
            }
            if self.step_finish(tx, &plan, &cells).await? {
                return Ok(());
            }
        }
        // out of what is needed: a trip for as much as fits
        let mut slots = self.inv.free_player_slots().saturating_sub(4).clamp(4, 24);
        let mut ask = Vec::new();
        let mut again = false;
        for item in order {
            let n = need[&item].min(slots * 64);
            again |= self.looks_again(&item);
            if n > 0 && !self.out_of(&item) {
                slots -= n.div_ceil(64);
                ask.push((item, n));
            }
        }
        // (what it carries has no place yet: more of that alone is no reason to go, it went five times a second)
        if ask.iter().any(|(k, _)| self.inv.count_kind(k) == 0) && self.job_fetch(ask) {
            return Ok(());
        }
        if again {
            return Ok(());
        }
        if self.job().later.values().any(|t| *t > now) {
            return Ok(());
        }
        // it hangs on a block of the neighbours' (a row of hoppers): on a filler in that one's place, dug at once
        if let Some((c, s)) = borrowed {
            self.job().doing = format!("scaffold {s:?} next door for {c:?}");
            if far(c) > 20.0 {
                self.job().toward = Some(c);
                return self.step_travel(tx, c).await;
            }
            self.job().borrowed.insert(s, c);
            return self.schem_scaffold(tx, c, s).await;
        }
        if !stuck.is_empty() {
            // (what it goes against may be out of sight: 64 hoppers were given up from the chests, six times in a row)
            if let Some(c) = stuck
                .iter()
                .copied()
                .min_by(|a, b| far(*a).total_cmp(&far(*b)))
                .filter(|c| far(*c) > 20.0)
            {
                self.job().toward = Some(c);
                return self.step_travel(tx, c).await;
            }
            for c in stuck {
                self.job_skip(c, "with nothing to build against");
            }
            return Ok(());
        }
        if !self.job().skipped.is_empty() && !self.job().retried {
            // the blocks around may have come since: every cell given up once more
            // (not what waits for the neighbours' sections: a second minute on the spot for one source, and the bot counted as stuck)
            let j = self.job();
            j.retried = true;
            j.skipped.retain(|_, why| *why == WAITS_BESIDE);
            j.tries.clear();
            return Ok(());
        }
        // the build stands: down with this bot's own pillars and steps, top first
        if let Some(c) = self.next_teardown() {
            self.job().doing = format!("take down {c:?}");
            self.tears_down(c);
            if far(c) > 20.0 {
                self.job().toward = Some(c);
                return self.step_travel(tx, c).await;
            }
            return self.schem_dig(tx, c).await;
        }
        if self.give_back_outside() {
            return Ok(());
        }
        // (another bot's pillar in this section: done round it, the cell stayed empty once the pillar was gone)
        if left == 0
            && !others.is_empty()
            && self.fillers_of_others(&others)
            && now < *self.job().foreign_since.get_or_insert(now) + 1200
        {
            self.job().doing = "wait for another bot's pillar to go".into();
            return Ok(());
        }
        // (the section handed over ten seconds ago, with 124 blocks of the last bot's pillars: done in the same tick)
        if left == 0 && self.take_on_own_blocks() {
            self.job().section_done = true;
            return Ok(());
        }
        // (with cells given up too: an observer a piston had pushed into the place of the TNT shut off the last source)
        if self.take_on_strays(&plan, &others) {
            self.job().retried = false;
            return Ok(());
        }
        if left == 0
            && !self.alone()
            && self.handed_on_lately()
            && now < *self.job().foreign_since.get_or_insert(now) + 1200
        {
            self.job().doing = "wait for what another bot left".into();
            return Ok(());
        }
        if left == 0 && self.take_on_bulbs(&plan) {
            self.job().section_done = true;
            return Ok(());
        }
        if left == 0 && self.take_on_old_blocks() {
            self.job().section_done = true;
            self.close_after_old_blocks();
            return Ok(());
        }
        if left == 0 && self.look_over(tx, &plan).await? {
            return Ok(());
        }
        // (a bot with nothing to do stood on the last stone of its bridge: nobody dug that, and it stayed)
        if left == 0 && self.alone() {
            let under = self.fillers_under_others();
            if !under.is_empty() {
                for c in &under {
                    (1..=2).for_each(|d| _ = self.cell_taken((c.0, c.1 + d, c.2)));
                }
                self.job().doing = format!("wait for a bot to get off {:?}", under[0]);
                if now < *self.job().carried_since.get_or_insert(now) + 400 {
                    return Ok(());
                }
                return self
                    .finish_job(
                        tx,
                        "DEFERRED",
                        format!("{} own block(s) left under another bot", under.len()),
                    )
                    .await;
            }
        }
        // (with blocks given up too, or it stays where the next one is to build them)
        if self.walled_in(tx, &plan).await? {
            return Ok(());
        }
        for (_, want) in &pour {
            *need
                .entry(schem::source(*want).unwrap_or_default().to_owned())
                .or_default() += 1;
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
        let mut extras: BTreeMap<&str, u32> = BTreeMap::new();
        let boxes = &self.active_lease.as_ref().unwrap().boxes;
        for (_, what) in plan
            .extras
            .iter()
            .filter(|(c, _)| in_any_box(boxes, c.0, c.1, c.2))
        {
            *extras.entry(what).or_default() += 1;
        }
        if !extras.is_empty() {
            notes.push(format!(
                "not built: {}",
                extras
                    .iter()
                    .map(|(w, n)| format!("{n} {w}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let unlike = self.job().skipped.len();
        // (given back to nobody: the last bot was done with a wire of the next section missing)
        let next_door = if left == 0 && unlike == 0 {
            self.holes_next_door(&plan)
        } else {
            0
        };
        if next_door > 0 {
            return self
                .finish_job(
                    tx,
                    "DEFERRED",
                    format!("{next_door} block(s) left in sections that were done"),
                )
                .await;
        }
        if left == 0 && unlike == 0 {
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
            format!(
                "{short}{} block(s) left: {}",
                left.max(unlike),
                notes.join(", ")
            ),
        )
        .await
    }

    /// Fillers to pour against whose cell is poured or given up go like any other.
    fn drop_props(&mut self) {
        if self.job().props.is_empty() {
            return;
        }
        let mut props = std::mem::take(&mut self.job().props);
        let l = self.active_lease.as_ref().unwrap();
        props.retain(|s, c| {
            self.world.is_solid(s.0, s.1, s.2)
                && !self.as_planned(*c)
                && !l.job.skipped.contains_key(c)
        });
        self.job().props = props;
    }

    /// Pours the sources of the schematic, the lowest first, once the blocks round each stand. False: nothing to pour.
    async fn step_pour(
        &mut self,
        tx: &mut WireWriter,
        plan: &schem::Plan,
        pour: &[(Pos, u32)],
    ) -> Result<bool> {
        let now = self.tick_num;
        let me = self.pose.xyz;
        let near = |c: &Pos| {
            (f64::from(c.0) + 0.5 - me[0]).powi(2) + (f64::from(c.2) + 0.5 - me[2]).powi(2)
        };
        let mut open: Vec<(Pos, u32)> = pour
            .iter()
            .filter(|(c, _)| !self.job().skipped.contains_key(c))
            .copied()
            .collect();
        if open.is_empty() {
            self.job().dry_since = None;
            return Ok(false);
        }
        let held = self
            .held()
            .filter(|h| open.iter().any(|(c, _)| c == h))
            .or(self.job().pouring);
        open.sort_by(|(a, _), (b, _)| {
            (Some(*b) == held)
                .cmp(&(Some(*a) == held))
                .then(a.1.cmp(&b.1))
                .then(near(a).total_cmp(&near(b)))
        });
        // a cell between two sources fills by itself, and one with nothing but water round it takes no bucket
        let itself = |w: &World, c: Pos, want: u32| {
            let same = |p: Pos| {
                w.get_block(p.0, p.1, p.2)
                    .is_some_and(|s| schem::source(s) == Some("water_bucket"))
            };
            let beside = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .filter(|(x, z)| same((c.0 + x, c.1, c.2 + z)))
                .count();
            schem::source(want) == Some("water_bucket")
                && beside >= 2
                && (same((c.0, c.1 - 1, c.2)) || w.is_solid(c.0, c.1 - 1, c.2))
        };
        let low = open[0].0.1;
        let ready = open
            .iter()
            .copied()
            .filter(|(c, w)| {
                c.1 == low && !itself(&self.world, *c, *w) && can_pour(&self.world, *c)
            })
            .find(|(c, _)| !unbuilt_near(&self.world, plan, *c))
            .or_else(|| {
                // (one that did not fill in ten seconds is poured after all)
                let since = self.active_lease.as_ref().and_then(|l| l.job.dry_since);
                let late =
                    |c: &Pos| can_pour(&self.world, *c) && !unbuilt_near(&self.world, plan, *c);
                let mut left = open
                    .iter()
                    .copied()
                    .filter(|(c, _)| since.is_some_and(|t| now > t + 200) && late(c));
                left.clone()
                    .find(|(c, w)| !itself(&self.world, *c, *w))
                    .or_else(|| left.next())
            });
        if ready.is_none() {
            let prop = open
                .iter()
                .filter(|(c, w)| {
                    !can_pour(&self.world, *c)
                        && !itself(&self.world, *c, *w)
                        && !unbuilt_near(&self.world, plan, *c)
                })
                .find_map(|(c, _)| pour_prop(&self.world, plan, *c).map(|s| (*c, s)));
            if let Some((c, s)) = prop {
                self.job().doing = format!("a filler at {s:?} to pour {c:?} against");
                self.job().props.insert(s, c);
                self.schem_scaffold(tx, c, s).await?;
                return Ok(true);
            }
        }
        let Some((cell, want)) = ready else {
            // the neighbours' sections: a minute, then others may have this one
            // (not for a cell it has given up itself: nobody fills that meanwhile, and it swam there for the minute)
            let given_up = open.iter().all(|(c, _)| {
                [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, -1, 0)]
                    .iter()
                    .any(|d| {
                        self.active_lease.as_ref().is_some_and(|l| {
                            l.job
                                .skipped
                                .contains_key(&(c.0 + d.0, c.1 + d.1, c.2 + d.2))
                        })
                    })
            });
            if now > *self.job().dry_since.get_or_insert(now) + if given_up { 200 } else { 1200 } {
                for (c, _) in open {
                    self.job_skip(c, WAITS_BESIDE);
                }
            }
            return Ok(true);
        };
        // (over a layer that still waits, the next one need not wait ten seconds again: a shaft took 11 s a bucket)
        if cell.1 == low {
            self.job().dry_since = None;
        }
        self.job().pouring = Some(cell);
        let bucket = schem::source(want).unwrap_or("water_bucket");
        let Some(full) = self.inv.find_item_named(bucket) else {
            // out of a pool it poured, if that fills up again by itself
            let eye = [me[0], me[1] + 1.62, me[2]];
            let f = self.pose.block_pos();
            let empty = self
                .inv
                .find_item_named("bucket")
                .filter(|_| bucket == "water_bucket");
            let near = || {
                (-5..=3).flat_map(|y| {
                    (-4..=4).flat_map(move |z| (-4..=4).map(move |x| (f.0 + x, f.1 + y, f.2 + z)))
                })
            };
            let pool = empty.is_some()
                && near()
                    .any(|c| refills(&self.world, c) && !self.world.is_protected(c.0, c.1, c.2));
            let well = empty.and_then(|slot| {
                near()
                    .filter(|c| refills(&self.world, *c) && !self.world.is_protected(c.0, c.1, c.2))
                    .find_map(|c| scoop_aim(&self.world, eye, c))
                    .map(|aim| (slot, aim))
            });
            // (one clicked at the same water 630 times and its bucket stayed empty: to the chests then)
            if let Some((slot, aim)) =
                well.filter(|_| self.job().scooped < 2000 && self.job().scoop_misses < 4)
            {
                self.stepper.clear_path();
                self.job().well_since = None;
                if self.use_bucket(tx, slot, eye, aim).await? {
                    self.job().scooped += 1;
                    self.job().scoop_misses += 1;
                }
                return Ok(true);
            }
            // (afloat in it, it sees some in a moment: five seconds)
            if pool
                && self.stepper.in_water
                && self.job().scoop_misses < 4
                && now < *self.job().well_since.get_or_insert(now) + 100
            {
                return Ok(true);
            }
            // (each empty one is changed for a full one)
            let empty = self.inv.count_item_named("bucket") as usize;
            let room = (self.inv.free_player_slots().saturating_sub(4) as usize + empty)
                .clamp(4, 20) as u32;
            // (enough for the layers to come too)
            let all = if bucket == "lava_bucket" {
                self.job().pours.0
            } else {
                self.job().pours.1
            };
            if !self.job_fetch(vec![(
                bucket.to_owned(),
                all.max(open.len() as u32).min(room),
            )]) {
                if self.looks_again(bucket) {
                    return Ok(true);
                }
                for (c, w) in open {
                    if schem::source(w) == Some(bucket) {
                        self.job_skip(c, "fluid(s) with no full bucket");
                    }
                }
            }
            return Ok(true);
        };
        self.job().scoop_misses = 0;
        let eye = [me[0], me[1] + 1.62, me[2]];
        if let Some(aim) = pour_aim(&self.world, eye, cell) {
            self.stepper.clear_path();
            if self.use_bucket(tx, full, eye, aim).await? {
                let tries = self.job().tries.entry(cell).or_default();
                *tries += 1;
                if *tries > MAX_TRIES {
                    self.job_skip(cell, "refused the fluid");
                }
            }
        } else if self
            .job_walk(tx, cell, |w, eye, _| pour_aim(w, eye, cell).is_some())
            .await?
        {
            self.job_skip(cell, "fluid(s) out of sight or reach");
        }
        Ok(true)
    }

    /// A repeater, comparator or note block in reach that is not set as wanted, clicked in passing. (Set at the end, a
    /// hundred comparators of a register were behind blocks by then, and each took the bot a quarter of a minute.)
    async fn set_in_reach(&mut self, tx: &mut WireWriter) -> Result<bool> {
        if !self.stepper.on_ground || self.job().trail.is_some() || self.job().clicked.is_some() {
            return Ok(false);
        }
        let (now, me) = (self.tick_num, self.pose.xyz);
        let Some(plan) = self.world.built.clone().filter(|p| !p.finish.is_empty()) else {
            return Ok(false);
        };
        let f = self.pose.block_pos();
        let boxes = self.active_lease.as_ref().unwrap().boxes.clone();
        let mut near: Vec<(Pos, u32)> = Vec::new();
        for y in f.1 - 3..=f.1 + 6 {
            for z in f.2 - 5..=f.2 + 5 {
                for x in f.0 - 5..=f.0 + 5 {
                    let c = (x, y, z);
                    if dist_to_block(me[0], me[1] + 1.62, me[2], x, y, z) > 4.3
                        || !in_any_box(&boxes, x, y, z)
                    {
                        continue;
                    }
                    let Some(&want) = plan.finish.get(&c) else {
                        continue;
                    };
                    let Some(is) = self.world.get_block(x, y, z) else {
                        continue;
                    };
                    let name = registry::block_info(is).name;
                    if matches!(name, "repeater" | "comparator" | "note_block")
                        && name == registry::block_info(want).name
                        && matches!(schem::finish(is, want, |_| 0), schem::Finish::Click(..))
                    {
                        near.push((c, plan.cells.get(&c).copied().unwrap_or(want)));
                    }
                }
            }
        }
        // (what the server has not confirmed is no block to click on)
        near.retain(|(c, _)| {
            let j = &self.active_lease.as_ref().unwrap().job;
            let limit = if self.world.block_name(c.0, c.1, c.2) == Some("note_block") {
                12
            } else {
                5
            };
            j.touched.get(c).is_none_or(|n| *n < limit)
                && j.later.get(c).is_none_or(|t| *t <= now)
                && !j.skipped.contains_key(c)
                && !self.pending_places.iter().any(|p| p.target == *c)
        });
        if near.is_empty() {
            return Ok(false);
        }
        self.step_finish(tx, &plan, &near).await
    }

    /// Blocks that stand, but not as the schematic has them: a repeater's delay, an open gate, a chest's other half, a rail
    /// that turned to its neighbour. False: all of them are right, or given up.
    async fn step_finish(
        &mut self,
        tx: &mut WireWriter,
        plan: &schem::Plan,
        cells: &[(Pos, u32)],
    ) -> Result<bool> {
        let now = self.tick_num;
        let me = self.pose.xyz;
        // (in the air it is on its way to none, and from there another was the nearest: to and fro between two for five minutes)
        let held = self.job().finishing.or(self.held());
        let mut best: Option<((bool, i64), Pos, u32, schem::Finish)> = None;
        let mut waits = false;
        let from = [me[0], me[1] + 1.62, me[2]];
        let full_bucket = self.inv.find_item_named("water_bucket").is_some();
        for (c, want) in cells {
            let Some(&full) = plan.finish.get(c) else {
                continue;
            };
            let Some(is) = self
                .world
                .get_block(c.0, c.1, c.2)
                .filter(|s| schem::same(*s, *want))
            else {
                continue;
            };
            let todo = schem::finish(is, full, |o| {
                self.world
                    .get_block(c.0 + o.0, c.1 + o.1, c.2 + o.2)
                    .unwrap_or(0)
            });
            let j = self.job();
            if todo == schem::Finish::Done || j.skipped.contains_key(c) {
                continue;
            }
            if j.later.get(c).is_some_and(|t| *t > now) {
                waits = true;
                continue;
            }
            // levers last: what they start would move the rest
            let held = held == Some(*c);
            // (water: what it sees from here comes before the one it is on its way to)
            let here = full_bucket
                && todo == schem::Finish::Water
                && soak_aim(&self.world, from, *c).is_some();
            let rank = (
                registry::block_info(is).name == "lever" || schem::remembers(is, full),
                if here {
                    -1_000_000
                } else if held {
                    -1
                } else {
                    0
                } + ((f64::from(c.0) - me[0]).powi(2) + (f64::from(c.2) - me[2]).powi(2)) as i64,
            );
            if best.as_ref().is_none_or(|b| rank < b.0) {
                best = Some((rank, *c, full, todo));
            }
        }
        let Some((_, c, full, todo)) = best else {
            return Ok(waits);
        };
        self.job().finishing = Some(c);
        let is = self.world.get_block(c.0, c.1, c.2).unwrap_or(0);
        let touched = self.job().touched.get(&c).copied().unwrap_or(0);
        if touched
            >= if registry::block_info(is).name == "note_block" {
                12
            } else {
                5
            }
        {
            self.job_skip(c, "that stand(s) otherwise than wanted");
            return Ok(true);
        }
        let eye = [me[0], me[1] + 1.62, me[2]];
        let in_reach =
            move |eye: [f64; 3]| dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= 4.3;
        match todo {
            schem::Finish::Done => {}
            schem::Finish::Pulse => {
                let Some(q) =
                    schem::feeder(c, |q| self.world.get_block(q.0, q.1, q.2).unwrap_or(0))
                        .filter(|q| self.as_planned(*q))
                else {
                    self.job_skip(c, "that stand(s) otherwise than wanted");
                    return Ok(true);
                };
                let in_reach = move |eye: [f64; 3]| {
                    dist_to_block(eye[0], eye[1], eye[2], q.0, q.1, q.2) <= 4.3
                };
                if !in_reach(eye) {
                    if self.job_walk(tx, q, |_, eye, _| in_reach(eye)).await? {
                        self.job_skip(c, "out of reach");
                    }
                    return Ok(true);
                }
                crate::ledger::emit(
                    json!({"event":"pulse","worker":self.name,"bulb":c,"feeder":q}),
                );
                // (put back like any other block of the build that is missing)
                let out = std::mem::replace(&mut self.world.let_out, true);
                let dug = self.job_dig(tx, q).await;
                self.world.let_out = out;
                dug?;
                if self.world.is_air(q.0, q.1, q.2) {
                    *self.job().touched.entry(c).or_default() += 1;
                    self.job().later.insert(c, now + 40);
                    self.job().tries.remove(&q);
                }
            }
            schem::Finish::Again => {
                // (a rail turned by the one placed beside it later is right but for that, whoever placed it)
                let ours = self.job().placed.contains(&c)
                    || registry::block_info(is).name.ends_with("rail")
                    || schem::remembers(is, full)
                    || matches!(self.job().schem_mode.as_str(), "fix" | "exact");
                if !ours {
                    self.job_skip(c, "that stand(s) otherwise than wanted");
                    return Ok(true);
                }
                // both halves of a chest stand alone: one of the two bots takes its half out, not both
                if touched == 0 && schem::other_half(full).is_some_and(|o| o.0 + o.2 > 0) {
                    self.job().touched.insert(c, 1);
                    self.job().later.insert(c, now + 100);
                    return Ok(true);
                }
                // (from a perch like any other: straight at it, it broke the grass it had just planted to pillar up there)
                if !in_reach(eye) {
                    if self.job_walk(tx, c, |_, eye, _| in_reach(eye)).await? {
                        self.job_skip(c, "out of reach");
                    }
                    return Ok(true);
                }
                // (it is the block the plan has there, and such a one is kept: none was ever turned)
                let out = std::mem::replace(&mut self.world.let_out, true);
                let dug = self.job_dig(tx, c).await;
                self.world.let_out = out;
                dug?;
                if self.world.is_air(c.0, c.1, c.2) {
                    *self.job().touched.entry(c).or_default() += 1;
                    self.job().tries.remove(&c);
                }
            }
            schem::Finish::Water => {
                let Some(full) = self.inv.find_item_named("water_bucket") else {
                    let empty = self.inv.count_item_named("bucket") as usize;
                    let room = (self.inv.free_player_slots().saturating_sub(4) as usize + empty)
                        .clamp(4, 20) as u32;
                    let all = self.job().cells.clone().unwrap_or_default();
                    let world = &self.world;
                    let dry = all.iter().filter(|(c, _)| {
                        takes_water(plan, *c)
                            && world.get_block(c.0, c.1, c.2).is_some_and(|s| {
                                !registry::state_values(s)
                                    .iter()
                                    .any(|p| p.0 == "waterlogged" && p.1 == "true")
                            })
                    });
                    let n = (dry.count() as u32).clamp(1, room);
                    if !self.job_fetch(vec![("water_bucket".to_owned(), n)])
                        && !self.looks_again("water_bucket")
                    {
                        self.job_skip(c, "to fill with water, with no full bucket");
                    }
                    return Ok(true);
                };
                if let Some(aim) = soak_aim(&self.world, eye, c) {
                    self.stepper.clear_path();
                    if self.use_bucket(tx, full, eye, aim).await? {
                        *self.job().touched.entry(c).or_default() += 1;
                        self.job().later.insert(c, now + 10);
                    }
                } else if self
                    .job_walk(tx, c, |w, eye, _| soak_aim(w, eye, c).is_some())
                    .await?
                {
                    self.job_skip(c, "out of sight or reach");
                }
            }
            schem::Finish::Click(n, look) => {
                if !in_reach(eye) {
                    if self.job_walk(tx, c, |_, eye, _| in_reach(eye)).await? {
                        self.job_skip(c, "out of reach");
                    }
                    return Ok(true);
                }
                self.stepper.clear_path();
                self.set_sneak(tx, false).await?;
                self.pose.angles = look.unwrap_or_else(|| {
                    let (yaw, pitch) = look_at(
                        eye[0],
                        eye[1],
                        eye[2],
                        f64::from(c.0) + 0.5,
                        f64::from(c.1) + 0.5,
                        f64::from(c.2) + 0.5,
                    );
                    [yaw, pitch]
                });
                tx.send(
                    SB_MOVE_PLAYER_ROT,
                    &encode_move_rot(&self.pose, self.stepper.on_ground, false),
                )
                .await?;
                self.sent_rot = Some(self.pose.angles);
                // (a side face: a head goes on a note block's top)
                for _ in 0..n.min(4) {
                    self.block_seq += 1;
                    tx.send(
                        SB_USE_ITEM_ON,
                        &encode_use_item_on(
                            0,
                            c.0,
                            c.1,
                            c.2,
                            Direction::North,
                            [0.5, 0.5, 0.0],
                            false,
                            false,
                            self.block_seq,
                        ),
                    )
                    .await?;
                }
                tx.send(SB_PUNCH, &[]).await?;
                *self.job().touched.entry(c).or_default() += 1;
                self.job().clicked = Some((c, self.block_seq, now));
                self.job().later.insert(c, now + 4);
                self.job_progress();
            }
        }
        Ok(true)
    }

    /// No way leads to where a cell of the schematic is in reach: up a pillar in a column the build leaves free, or down from
    /// the pillar the bot is on. True: none does it.
    async fn climb_perch(
        &mut self,
        tx: &mut WireWriter,
        target: Pos,
        ok: impl Fn(&World, [f64; 3], Pos) -> bool,
    ) -> Result<bool> {
        let now = self.tick_num;
        if !self.stepper.on_ground && !self.stepper.in_water {
            // (mid-jump: the block under it goes down now)
            let feet = self.pose.block_pos();
            if let Some(c) = self.job().lift.filter(|c| (c.0, c.2) == (feet.0, feet.2)) {
                if matches!(
                    self.try_place_block(tx, c, None).await?,
                    PlaceOutcome::Placed
                ) {
                    self.job().lift = None;
                }
            } else if self.job().perch.is_none_or(|p| p.0 != target) {
                return self.chase_out_of_reach(tx, target).await;
            }
            return Ok(false);
        }
        if self.stepper.has_path() {
            return Ok(false);
        }
        let plan = self.world.built.clone().context("no schematic")?;
        let feet = self.grounded_block_pos();
        // (its own pillar dug under it, it hung on the stair next door by a shoulder, and no way began there)
        if now % 40 == 0 && self.stepper.on_ground {
            if let Some(c) = on_edge(&self.world, self.pose.xyz) {
                self.stepper.set_path(vec![c]);
                self.path_target = None;
                return Ok(false);
            }
        }
        if self.job().trail.as_ref().is_some_and(|w| w.0 == target) {
            return self.step_trail(tx, target, feet).await;
        }
        self.job().trail = None;
        let under = (feet.0, feet.1 - 1, feet.2);
        let own_under = self.world.own_placed.contains(&under) && !self.as_planned(under);
        // (the last block of a bridge high up is no pillar to go down)
        // (nor one it has given up: with lava beside the block it stood on, it tried that one every tick for two minutes)
        let on_pillar =
            own_under && safe_down(&self.world, under) && !self.job().skipped.contains_key(&under);
        let held = self.job().perch.filter(|p| p.0 == target);
        if held.is_some_and(|p| now > p.2 + 600 + 20 * (p.1.1 - feet.1).unsigned_abs() as u64) {
            self.job().perch = None;
            return Ok(true);
        }
        let top = match held {
            Some((_, top, _))
                if (top.0, top.2) == (feet.0, feet.2) && (feet.1 <= top.1 || on_pillar) =>
            {
                top
            }
            _ => {
                let mut found = None;
                for p in perches(
                    &self.world,
                    &plan,
                    feet,
                    target,
                    &self.world.own_placed,
                    &ok,
                )
                .into_iter()
                .take(12)
                {
                    // (below it, with the build between: another way down)
                    if (p.top.0, p.top.2) == (feet.0, feet.2)
                        && p.ground <= feet.1
                        && (feet.1 <= p.top.1 || on_pillar)
                    {
                        found = Some((p.top, None));
                        break;
                    }
                    let foot = (p.top.0, p.ground, p.top.2);
                    if self.cell_taken(foot) {
                        continue;
                    }
                    let h = |x: i32, y: i32, z: i32| {
                        ((x - foot.0).abs() + (y - foot.1).abs() + (z - foot.2).abs()) * 10
                    };
                    let way = movement::find_path(
                        &self.world,
                        feet,
                        |x, y, z| (x, y, z) == foot,
                        h,
                        4000,
                    );
                    if let Some(way) = way.filter(|w| w.last() == Some(&foot)) {
                        found = Some((p.top, Some(way)));
                        break;
                    }
                }
                if found.is_none() && now >= self.job().trail_at {
                    self.job().trail_at = now + 40;
                    if *self.job().trails.entry(target).or_default() >= 4 {
                        self.job().trails.remove(&target);
                        self.job().perch = None;
                        return Ok(true);
                    }
                    let deep = ((self.health - 8.0) as i32 + 3).clamp(3, 15);
                    let near = |c: Pos| {
                        (c.0 - target.0).abs() <= 5
                            && (c.1 - target.1).abs() <= 6
                            && (c.2 - target.2).abs() <= 5
                    };
                    let eye = |c: Pos| {
                        [
                            f64::from(c.0) + 0.5,
                            f64::from(c.1) + 1.62,
                            f64::from(c.2) + 0.5,
                        ]
                    };
                    let h = |c: Pos| {
                        ((c.0 - target.0).abs() + (c.1 - target.1).abs() + (c.2 - target.2).abs()
                            - 5)
                        .max(0)
                            * 10
                    };
                    let j = &self.active_lease.as_ref().unwrap().job;
                    let boxes = &self.active_lease.as_ref().unwrap().boxes;
                    // (three seconds without one: a longer look)
                    let nodes = if j.no_perch.is_some_and(|p| p.0 == target && now > p.1 + 60) {
                        40_000
                    } else {
                        9000
                    };
                    let mut rules = TrailRules {
                        own: &self.world.own_placed,
                        no_fill: &j.no_fill,
                        deep,
                        put: !j.tearing
                            || j.fillers_late < 64
                            || own_under && !on_pillar
                            || self.world.is_kept(target.0, target.1, target.2),
                        boxes,
                        through: false,
                    };
                    let goal =
                        |c: Pos| near(c) && ok(&self.world, eye(c), c) && !self.cell_taken(c);
                    let bears = (self.health as i32 - 4).max(0);
                    let mut way = trail(&self.world, &plan, feet, &rules, goal, h, nodes);
                    if way
                        .as_ref()
                        .is_some_and(|w| bruises(&self.world, feet, w) > bears)
                    {
                        rules.deep = 3;
                        way = trail(&self.world, &plan, feet, &rules, goal, h, nodes);
                    }
                    // (or shut in for three seconds: through the build, which is closed again behind it)
                    let waited = j.no_perch.is_some_and(|p| p.0 == target && now > p.1 + 60);
                    let again = waited && now > j.through_at + 600;
                    // (nor for the hole it stands in itself: it opened the roof beside it to close that one, and stood in the
                    // next, to and fro for a minute, until both were given up. Out of there then, see walled_in)
                    let in_it = body_in(self.pose.xyz, target)
                        || target == feet
                        || target == (feet.0, feet.1 + 1, feet.2);
                    let shut_in = !j.tearing && waited && !in_it && (j.let_free < 8 || again);
                    if way.is_none() && !in_it && (j.tearing && (j.opened < 3 || again) || shut_in)
                    {
                        rules.through = true;
                        way = trail(&self.world, &plan, feet, &rules, goal, h, nodes)
                            .filter(|w| bruises(&self.world, feet, w) <= bears);
                    }
                    let through = rules.through;
                    if through {
                        self.job().through_at = now;
                    }
                    if let Some(way) = way {
                        let filler = self.world.own_placed.contains(&target);
                        if through && shut_in {
                            self.job().let_free += 1;
                        } else if through && filler {
                            self.job().open = true;
                        } else if through {
                            self.job().opened += 1;
                        }
                        // (closed again before the bucket was out, or its scaffold went first: a pool's floor was dug and put back
                        // for eight minutes)
                        let fluid = plan
                            .cells
                            .get(&target)
                            .is_some_and(|w| schem::source(*w).is_some());
                        if through && !filler && (fluid || takes_water(&plan, target)) {
                            self.job().opens_for = Some((target, now));
                        }
                        let end = way.last().map_or(feet, |s| s.to);
                        *self.job().trails.entry(target).or_default() += 1;
                        self.job().no_perch = None;
                        self.job().perch = Some((target, end, now));
                        self.job().way = format!("trail of {} to {end:?}", way.len());
                        self.job().trail = Some((target, way.into(), now));
                        self.chase = None;
                        return self.step_trail(tx, target, feet).await;
                    }
                }
                if found.is_none() && now >= self.job().climbs_at {
                    self.job().climbs_at = now + 40;
                    let near = |x: i32, y: i32, z: i32| {
                        (x - target.0).abs() <= 5
                            && (y - target.1).abs() <= 6
                            && (z - target.2).abs() <= 5
                    };
                    let eye = |c: Pos| {
                        [
                            f64::from(c.0) + 0.5,
                            f64::from(c.1) + 1.62,
                            f64::from(c.2) + 0.5,
                        ]
                    };
                    let far = |x: i32, y: i32, z: i32| {
                        ((x - target.0).abs() + (y - target.1).abs() + (z - target.2).abs() - 5)
                            .max(0)
                            * 10
                    };
                    for (p, off) in climbs(&self.world, &plan, feet, target)
                        .into_iter()
                        .take(24)
                    {
                        let foot = (p.top.0, p.ground, p.top.2);
                        let on = movement::find_path(
                            &self.world,
                            off,
                            |x, y, z| near(x, y, z) && ok(&self.world, eye((x, y, z)), (x, y, z)),
                            far,
                            3000,
                        );
                        let end = on.as_ref().map(|w| w.last().copied().unwrap_or(off));
                        if !end.is_some_and(|e| near(e.0, e.1, e.2) && ok(&self.world, eye(e), e)) {
                            continue;
                        }
                        let h = |x: i32, y: i32, z: i32| {
                            ((x - foot.0).abs() + (y - foot.1).abs() + (z - foot.2).abs()) * 10
                        };
                        let way = if foot == feet {
                            Some(vec![foot])
                        } else {
                            movement::find_path(
                                &self.world,
                                feet,
                                |x, y, z| (x, y, z) == foot,
                                h,
                                6000,
                            )
                        };
                        if let Some(way) = way.filter(|w| w.last() == Some(&foot)) {
                            found = Some((p.top, Some(way)));
                            break;
                        }
                    }
                }
                let Some((top, way)) = found else {
                    self.job().perch = None;
                    return self.leave_hole(tx, &plan, target, feet).await;
                };
                self.job().no_perch = None;
                self.job().perch = Some((target, top, held.map_or(now, |p| p.2)));
                self.job().way = format!("perch {top:?}");
                if let Some(way) = way {
                    self.path_target = Some(target);
                    self.stepper.set_path(way);
                    self.chase = None;
                    return Ok(false);
                }
                top
            }
        };
        if feet.1 < top.1 {
            self.job().lift = Some(feet);
            match self.try_place_block(tx, feet, None).await? {
                PlaceOutcome::NoBlocks => {
                    let need = self.filler_need();
                    return Ok(!self.job_fetch(need));
                }
                o @ (PlaceOutcome::NoSupport | PlaceOutcome::TooFar) => {
                    self.job().way = format!("pillar at {feet:?} to {top:?}: {o:?}");
                    return Ok(now > held.map_or(now, |p| p.2) + 200);
                }
                _ => {}
            }
        } else if feet.1 > top.1 && on_pillar {
            self.dig_under(tx, under).await?;
        } else if (self.pose.xyz[0] - f64::from(feet.0) - 0.5)
            .hypot(self.pose.xyz[2] - f64::from(feet.2) - 0.5)
            > 0.1
        {
            // there, but not at the cell's middle
            self.stepper.set_path(vec![feet]);
            self.path_target = None;
        } else {
            self.job().perch = None;
        }
        Ok(false)
    }

    /// The next step of the way `trail` found. True: given up.
    async fn step_trail(&mut self, tx: &mut WireWriter, target: Pos, feet: Pos) -> Result<bool> {
        let now = self.tick_num;
        let Some((_, steps, since)) = self.job().trail.as_mut() else {
            return Ok(false);
        };
        let before = steps.len();
        let gone = steps_gone(steps, feet);
        if gone > 0 {
            steps.drain(..gone);
            *since = now;
        }
        let on = steps.len() < before;
        let off = !on_trail(steps, feet);
        let (Some(step), since) = (steps.front().copied(), *since) else {
            self.job().trail = None;
            return Ok(false);
        };
        let walks: Vec<Pos> = steps
            .iter()
            .take_while(|s| s.put.is_none() && s.dig.is_none())
            .map(|s| s.to)
            .collect();
        let off = off || !sound_between(&self.world, feet, step.to);
        if off && self.stepper.on_ground {
            crate::ledger::emit(
                json!({"event":"off_trail","worker":self.name,"feet":feet,"to":step.to,"target":target,"did":self.job().did.clone()}),
            );
            self.job().trail = None;
            return Ok(false);
        }
        if self.close_behind(tx).await? {
            return Ok(false);
        }
        // (the time to get out of the build runs while it gets no further)
        if on && self.job().leaving.is_some() {
            self.job().leaving = Some(now);
        }
        if now > since + 120 {
            self.job().trail = None;
            return Ok(false);
        }
        if now == since + 40 {
            // what holds it up
            let is = |c: Option<Pos>| c.map(|c| (c, self.world.block_name(c.0, c.1, c.2)));
            crate::ledger::emit(
                json!({"event":"trail_waits","worker":self.name,"feet":feet,"to":step.to,"put":is(step.put),"dig":is(step.dig),"dig2":is(step.dig2),
                "pos":self.pose.xyz,"ground":self.stepper.on_ground,"path":self.stepper.waypoints.iter().take(3).collect::<Vec<_>>(),"trip":self.trip.is_some(),
                "breaking":self.pending_break.as_ref().map(|p| p.pos),"in":self.world.block_name(feet.0, feet.1, feet.2),"places":self.pending_places.len(),
                "taken":self.cell_taken(feet),"cooldown":self.place_cooldown_until.saturating_sub(now)}),
            );
        }
        let over = step
            .dig
            .filter(|c| step.put.is_some_and(|p| p != *c) && self.world.is_solid(c.0, c.1, c.2));
        if let Some(c) = over {
            self.dig_through(tx, c).await?;
        } else if let Some(c) = step.put.filter(|c| {
            step.dig == Some(*c)
                && !self.world.is_air(c.0, c.1, c.2)
                && !self.world.is_solid(c.0, c.1, c.2)
        }) {
            self.dig_through(tx, c).await?;
        } else if let Some(c) = step.put.filter(|c| !self.world.is_solid(c.0, c.1, c.2)) {
            if c == feet {
                self.job().lift = Some(feet);
            }
            if self
                .world
                .built
                .as_ref()
                .and_then(|p| p.cells.get(&c))
                .is_some_and(|w| !registry::block_info(*w).is_air())
            {
                self.job().steps.insert(c);
            }
            match self.try_place_block(tx, c, None).await? {
                PlaceOutcome::NoBlocks => {
                    self.job().trail = None;
                    let need = self.filler_need();
                    return Ok(!self.job_fetch(need));
                }
                PlaceOutcome::NoSupport | PlaceOutcome::TooFar => {
                    self.job().no_fill.insert(c);
                    self.job().trail = None;
                }
                PlaceOutcome::Placed if self.job().tearing => self.job().fillers_late += 1,
                _ => {}
            }
        } else if let Some(c) = [step.dig, step.dig2]
            .into_iter()
            .flatten()
            .find(|c| step.put.is_none() && self.world.is_solid(c.0, c.1, c.2))
        {
            self.dig_through(tx, c).await?;
        } else if (step.to.0, step.to.2) != (feet.0, feet.2)
            || step.dig.is_none() && step.put.is_none()
        {
            self.path_target = Some(target);
            self.stepper.set_path(if walks.is_empty() {
                vec![step.to]
            } else {
                walks
            });
        }
        Ok(false)
    }

    /// Puts back what it took out of the build to get by, as soon as it is past it: from outside, or from two floors on, nobody
    /// reaches it any more. (A redstone tunnel one block high: each way through it left holes in its roof.) True: at it.
    async fn close_behind(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let now = self.tick_num;
        let Some(plan) = self.world.built.clone() else {
            return Ok(false);
        };
        if self.job().behind.is_empty()
            || self.job().opens_for.is_some()
            || !self.stepper.on_ground
            || self.pending_break.is_some()
            || self.stepper.has_path()
        {
            return Ok(false);
        }
        if let Some((_, seq, at)) = self.job().clicked {
            if self.acked_seq < seq && now < at + 100 {
                return Ok(true);
            }
            self.job().clicked = None;
        }
        let behind = std::mem::take(&mut self.job().behind);
        let feet = self.grounded_block_pos();
        // (farther off it is the usual way's; a wire on what was dug may fall a tick later)
        let behind: Vec<Pos> = behind
            .into_iter()
            .filter(|c| {
                (c.0 - feet.0)
                    .abs()
                    .max((c.1 - feet.1).abs())
                    .max((c.2 - feet.2).abs())
                    <= 8
            })
            .collect();
        self.job().behind = behind.clone();
        let steps: Vec<Step> = self
            .job()
            .trail
            .iter()
            .flat_map(|t| t.1.iter().copied())
            .collect();
        let me = self.pose.xyz;
        let eye = [me[0], me[1] + 1.62, me[2]];
        let next = behind.into_iter().find_map(|c| {
            let want = *plan.cells.get(&c)?;
            let j = &self.active_lease.as_ref()?.job;
            if registry::block_info(want).is_air()
                || self.as_planned(c)
                || on_the_way(&steps, feet, c)
                || body_in(me, c)
                || self.cell_taken(c)
                || !self.world.is_passable(c.0, c.1, c.2)
                || j.skipped.contains_key(&c)
                || j.later.get(&c).is_some_and(|t| *t > now)
            {
                return None;
            }
            self.inv.find_item_named(&schem::item_for(want)?)?;
            let clicks = open_clicks(&self.world, c, want);
            let tries = j.tries.get(&c).copied().unwrap_or(0) as usize;
            // (a try or two: what does not go in from here waits for the usual way)
            let sup = clicks.get(tries).filter(|_| tries < 3)?.1;
            (dist_to_block(eye[0], eye[1], eye[2], sup.0, sup.1, sup.2) <= 4.3).then_some((c, want))
        });
        let Some((c, want)) = next else {
            return Ok(false);
        };
        Box::pin(self.schem_place(tx, c, want)).await?;
        if let Some(t) = self.job().trail.as_mut() {
            t.2 = now;
        }
        Ok(true)
    }

    /// One tick of digging a block on a trail, also one of the build: with what is on it, it is this section's to put back.
    async fn dig_through(&mut self, tx: &mut WireWriter, c: Pos) -> Result<()> {
        for d in [
            (0, 0, 0),
            (1, 0, 0),
            (-1, 0, 0),
            (0, 0, 1),
            (0, 0, -1),
            (0, 1, 0),
        ] {
            let b = (c.0 + d.0, c.1 + d.1, c.2 + d.2);
            // (what stands on it or hangs on it comes off with it)
            if self.as_planned(b)
                && !self.job().behind.contains(&b)
                && (b == c || !self.world.is_solid(b.0, b.1, b.2))
            {
                self.job().behind.push(b);
            }
            self.opens_build(b);
        }
        // (its own filler in water that ran round it: as in leave_hole)
        let own = self.world.own_placed.contains(&c) && !self.as_planned(c);
        let lava = [
            (1, 0, 0),
            (-1, 0, 0),
            (0, 0, 1),
            (0, 0, -1),
            (0, 1, 0),
            (0, -1, 0),
        ]
        .iter()
        .any(|d| self.world.is_lava(c.0 + d.0, c.1 + d.1, c.2 + d.2));
        let wade = self.wade;
        if own && !lava {
            self.wade = Some(c);
        }
        let old = std::mem::replace(&mut self.world.let_out, true);
        let done = self.job_dig(tx, c).await;
        self.world.let_out = old;
        self.wade = wade;
        done?;
        if self.job().skipped.contains_key(&c) {
            // it stays: another way (one bot tried to dig up the same bamboo 9385 times)
            let j = self.job();
            j.no_fill.insert(c);
            j.trail = None;
        }
        Ok(())
    }

    /// The floor of the next step on its way is gone (its own filler, dug a moment before it stepped on it: a fall of 34):
    /// it stops there and looks for another way.
    fn stop_at_edge(&mut self) {
        let Some(&w) = self.stepper.waypoints.front() else {
            return;
        };
        if self.stepper.on_ground
            && !self.stepper.in_water
            && (bottomless(&self.world, w) || over_lava(&self.world, w))
        {
            self.stepper.clear_path();
            self.path_target = None;
            self.job().trail = None;
        }
    }

    /// One tick of digging a block of or round the build: from beside it, if it is what the bot stands on high up.
    async fn schem_dig(&mut self, tx: &mut WireWriter, cell: Pos) -> Result<()> {
        let me = self.pose.xyz;
        let feet = self.grounded_block_pos();
        // (carried off by a water column, it began the same dig 303 times: from solid ground then)
        let begun = match self.job().begun {
            Some((c, n)) if c == cell => n,
            _ => 0,
        };
        let adrift = begun >= 4;
        // (its trail digs the same block to get by: aborted here and begun again there, 2279 times)
        let on_way = self.job().trail.is_some();
        if adrift
            && !on_way
            && self.stepper.in_water
            && !self.stepper.on_ground
            && self.pending_break.as_ref().is_some_and(|p| p.pos == cell)
        {
            self.pending_break = None;
            self.maybe_abort_break(tx, cell).await?;
        }
        let afloat = self.stepper.in_water && !self.stepper.on_ground;
        let high =
            holds_up(&self.world, self.pose.block_pos(), cell) || holds_up(&self.world, feet, cell);
        // (no other place to dig it from: down to the ground on the fillers it has, by way of the chests)
        if high && self.stepper.on_ground && self.world.own_placed.contains(&cell) {
            let now = self.tick_num;
            let since = self
                .job()
                .stranded
                .filter(|(c, at, _)| *c == cell && now <= at + 40)
                .map_or(now, |(_, _, since)| since);
            self.job().stranded = Some((cell, now, since));
            if now > since + 100 && now > self.job().stranded_at + 1200 {
                self.job().stranded_at = now;
                crate::ledger::emit(
                    json!({"event":"stranded","worker":self.name,"cell":cell,"feet":feet}),
                );
                let need = self.filler_need();
                if self.job_fetch(need) {
                    return Ok(());
                }
            }
        }
        let reach = move |world: &World, eye: [f64; 3], c: Pos| {
            let floats = if c.1 == i32::MAX {
                afloat
            } else {
                world.is_water(c.0, c.1, c.2) && !world.is_solid(c.0, c.1 - 1, c.2)
            };
            dist_to_block(eye[0], eye[1], eye[2], cell.0, cell.1, cell.2) <= 4.3 && (c.0, c.1 - 1, c.2) != cell && !(adrift && floats)
                // (not from a block put there for it: on one filler over nothing a bot put the next one up and dug the last, 56
                // times, until it had none left at 66 over the ground)
                && (!high || c.1 == i32::MAX || world.holds(c.0, c.1 - 1, c.2))
        };
        if high && self.pending_break.as_ref().is_some_and(|p| p.pos == cell) {
            self.pending_break = None;
            self.maybe_abort_break(tx, cell).await?;
        }
        if high && !self.stepper.on_ground && !self.stepper.in_water {
            return Ok(());
        }
        // (a dig of another block is one on the way there. Taken for this one's, it was aborted for a block out of reach, and
        // the bot stood on the roof over its own pillar until the section ran out of time)
        if self.pending_break.as_ref().is_none_or(|p| p.pos != cell)
            && (high
                || !reach(
                    &self.world,
                    [me[0], me[1] + 1.62, me[2]],
                    (feet.0, i32::MAX, feet.2),
                ))
        {
            if self.job_walk(tx, cell, reach).await? {
                self.job_skip(cell, "out of reach");
            }
            return Ok(());
        }
        // (nor what it is about to step on)
        if self
            .stepper
            .waypoints
            .iter()
            .take(3)
            .any(|w| (w.0, w.1 - 1, w.2) == cell)
        {
            self.stepper.clear_path();
            self.path_target = None;
            return Ok(());
        }
        // (water that came round the bot's own filler or into the pool it is to fill; what holds other fluids back stays)
        let fluid = |c: &Pos| {
            self.world
                .built
                .as_ref()
                .and_then(|p| p.cells.get(c))
                .is_some_and(|w| registry::block_info(*w).is_fluid())
        };
        // (a wrong block beside planned water too: the right one takes its place at once)
        let wrong = self
            .world
            .built
            .as_ref()
            .and_then(|p| p.cells.get(&cell))
            .is_some_and(|w| !registry::block_info(*w).is_passable());
        let own_pool = (fluid(&cell)
            || (wrong || self.world.own_placed.contains(&cell)) && !self.as_planned(cell))
            && ![(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
                .iter()
                .any(|d| self.world.is_lava(cell.0 + d.0, cell.1 + d.1, cell.2 + d.2));
        let old = self.wade;
        if own_pool {
            self.wade = Some(cell);
        }
        let own = self.world.own_placed.contains(&cell);
        let under_way = self.pending_break.as_ref().is_some_and(|p| p.pos == cell);
        let done = self.job_dig(tx, cell).await;
        if !under_way && self.pending_break.as_ref().is_some_and(|p| p.pos == cell) {
            self.job().begun = Some((cell, begun + 1));
            // (its section may be done long since. Told at the start: most digs end between two looks, and a note block and a
            // beam's end stayed out)
            if own
                && !in_any_box(
                    &self.active_lease.as_ref().unwrap().boxes,
                    cell.0,
                    cell.1,
                    cell.2,
                )
            {
                let planned = self
                    .world
                    .built
                    .as_ref()
                    .and_then(|p| p.cells.get(&cell))
                    .is_some_and(|w| {
                        let b = registry::block_info(*w);
                        !b.is_air() && !b.is_fluid()
                    });
                if planned && !self.as_planned(cell) && self.job().uncovers.insert(cell) {
                    self.leave_open(vec![cell]);
                }
            }
        }
        self.wade = old;
        done
    }

    /// The build's block here would shut in a cell under it, or beside it further down, that has no water or lava yet.
    fn seals_dry(&self, plan: &schem::Plan, c: Pos) -> bool {
        let Some(l) = self.active_lease.as_ref() else {
            return false;
        };
        let Some(cells) = l.job.cells.as_ref() else {
            return false;
        };
        let near =
            |p: &Pos| (p.0 - c.0).abs() + (p.2 - c.2).abs() <= 1 && p.1 < c.1 && c.1 - p.1 <= 24;
        let mut thirsty = HashSet::new();
        let mut dry = HashSet::new();
        for (p, want) in cells.iter().filter(|(p, _)| near(p)) {
            if buried(plan, *p) && self.is_dry(*p) {
                thirsty.insert(*p);
            } else if schem::source(*want).is_some()
                && self
                    .world
                    .get_block(p.0, p.1, p.2)
                    .is_some_and(|s| schem::source(s) != schem::source(*want))
            {
                dry.insert(*p);
            }
        }
        dry.contains(&(c.0, c.1 - 1, c.2)) && lid(plan, c)
            || walls_up(plan, &dry, c)
            || shuts_dry(plan, &thirsty, c)
    }

    /// A step of its own in a cell of the build, in reach from where it stands and no longer needed: out with it at once.
    /// (Left until everything else stood, they were deep in a tunnel closed by then: a register kept dirt where its wires go.)
    fn spent_step(&self, dig: &[Pos]) -> Option<Pos> {
        let j = &self.active_lease.as_ref()?.job;
        if j.steps.is_empty()
            || !self.stepper.on_ground
            || self.stepper.has_path()
            || j.trail.is_some()
            || j.perch.is_some()
            || j.lift.is_some()
            || j.rise.is_some()
            || self.pending_break.is_some()
        {
            return None;
        }
        let me = self.pose.xyz;
        let eye = [me[0], me[1] + 1.62, me[2]];
        let feet = self.grounded_block_pos();
        let others = self.feet_of_others();
        dig.iter().copied().find(|c| {
            j.steps.contains(c)
                && self.world.own_placed.contains(c)
                && !j.skipped.contains_key(c)
                && j.later.get(c).is_none_or(|t| *t <= self.tick_num)
                && j.tidied.get(c).is_none_or(|n| *n < 2)
                && dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= 4.3
                && (c.0, c.2) != (feet.0, feet.2)
                // (a repeater set on it a tick before fell off with it)
                && !holds_others(&self.world, *c)
                && !self.pending_places.iter().any(|p| (p.target.0 - c.0).abs() + (p.target.1 - c.1).abs() + (p.target.2 - c.2).abs() <= 1)
                && !holds_up(&self.world, feet, *c)
                && !others.iter().any(|f| carries(&self.world, *f, *c))
                && !self.world.touches_fluid_side_or_top(c.0, c.1, c.2)
        })
    }

    /// Down its own pillar by a block, beside water too, but not beside lava.
    /// (Its own filler beside the build's water: given up and tried again 2237 times, for seven minutes.)
    async fn dig_under(&mut self, tx: &mut WireWriter, under: Pos) -> Result<()> {
        let lava = [
            (0, -1, 0),
            (0, 1, 0),
            (1, 0, 0),
            (-1, 0, 0),
            (0, 0, 1),
            (0, 0, -1),
        ];
        let lava = lava.iter().any(|d| {
            self.world
                .is_lava(under.0 + d.0, under.1 + d.1, under.2 + d.2)
        });
        let old = self.wade;
        if !lava {
            self.wade = Some(under);
        }
        let dug = self.job_dig(tx, under).await;
        self.wade = old;
        dug
    }

    /// A step of its own right under `c`, in reach from here though given up before: it goes before `c` is built on it.
    /// (Out of reach a second earlier, a dirt block was built over from where it could be dug, and a repeater never got there.)
    fn step_under(&self, c: Pos) -> Option<Pos> {
        let j = &self.active_lease.as_ref()?.job;
        let under = (c.0, c.1 - 1, c.2);
        let me = self.pose.xyz;
        let feet = self.grounded_block_pos();
        (j.steps.contains(&under)
            && self.world.own_placed.contains(&under)
            && self.world.is_solid(under.0, under.1, under.2)
            && !self.as_planned(under)
            && self.stepper.on_ground
            && self.pending_break.is_none()
            && j.tidied.get(&under).is_none_or(|n| *n < 6)
            && dist_to_block(me[0], me[1] + 1.62, me[2], under.0, under.1, under.2) <= 4.3
            && !holds_others(&self.world, under)
            && !holds_up(&self.world, feet, under)
            && !self
                .feet_of_others()
                .iter()
                .any(|f| carries(&self.world, *f, under))
            && !self
                .world
                .touches_fluid_side_or_top(under.0, under.1, under.2))
        .then_some(under)
    }

    /// Nowhere to stand for `target` that the bot can get to: down its pillar, or a block higher where it is. The planned
    /// block goes under its feet if there is one, else a filler. True: given up.
    async fn leave_hole(
        &mut self,
        tx: &mut WireWriter,
        plan: &schem::Plan,
        target: Pos,
        feet: Pos,
    ) -> Result<bool> {
        let now = self.tick_num;
        let since = match self.job().no_perch {
            Some((t, s)) if t == target => s,
            _ => now,
        };
        self.job().no_perch = Some((target, since));
        self.job().way = format!(
            "no perch, from {feet:?}, over it {:?}",
            self.world.block_name(feet.0, feet.1 + 2, feet.2)
        );
        let under = (feet.0, feet.1 - 1, feet.2);
        let pillar = self.world.own_placed.contains(&under)
            && !self.as_planned(under)
            && safe_down(&self.world, under)
            && !self.job().skipped.contains_key(&under);
        // all the way down or up, not down over the target and up again under it (one block was dug and placed there for
        // fifteen seconds for each block of a pillar next to it)
        // (also when another block is the nearest one a block higher up: it was dug and placed there for six minutes)
        let down = up_or_down(self.job().hole, now, pillar);
        self.job().hole = Some((now, down));
        if now > since + if down { 600 } else { 300 } {
            self.job().no_perch = None;
            self.job().hole = None;
            return Ok(true);
        }
        if down && pillar {
            self.dig_under(tx, under).await?;
            // (what is in reach from down there is looked for before it goes up)
            self.job().hole_up_at = now + 45;
            return Ok(false);
        }
        if now < self.job().hole_up_at {
            return Ok(false);
        }
        if down {
            self.job().hole = Some((now, false));
        }
        // (a bot or a block in the way may be gone in a second)
        if now < since + 20 {
            return Ok(false);
        }
        // (higher up it stands on another filler over nothing: see schem_dig)
        if self.world.own_placed.contains(&target) && holds_up(&self.world, feet, target) {
            return Ok(false);
        }
        // no pillar goes up in water, nor in a cell of the build that takes some: out of there on foot
        let wet = |s: &u32| registry::block_info(*s).is_fluid();
        let pool = self.stepper.in_water
            || plan.cells.get(&feet).is_some_and(wet)
            || self.world.touches_fluid_side_or_top(feet.0, feet.1, feet.2);
        // (nor in a cell for a block with water in it: that one is filled from over it, and stayed dry)
        let soaks = takes_water(plan, feet);
        // the planned block goes under its feet, if it is no lid over something dry and does not bury a step of its own
        let on_step = self.job().steps.contains(&under)
            && self.world.own_placed.contains(&under)
            && !self.as_planned(under);
        // (three times refused: a filler then. The same one was chosen again and again for five minutes)
        let refused = self.job().tries.get(&feet).is_some_and(|n| *n >= 3);
        let rises = !on_step
            && !refused
            && !self.stepper.in_water
            && (self.world.is_air(feet.0, feet.1, feet.2)
                || grows_over(self.world.block_name(feet.0, feet.1, feet.2).unwrap_or("")))
            && !self.world.is_solid(feet.0, feet.1 + 2, feet.2)
            && feet.1 <= target.1 + 2
            && plan.cells.get(&feet).is_some_and(|w| {
                let b = registry::block_info(*w);
                !b.is_air()
                    && !b.is_fluid()
                    && !b.is_passable()
                    && !over_a_jump(b.name)
                    && schem::item_for(*w).is_some_and(|i| self.inv.find_item_named(&i).is_some())
                    && !open_clicks(&self.world, feet, *w).is_empty()
            })
            && !self.seals_dry(plan, feet);
        // (also where a filler may not: in a shaft of leaves with water in them, pistons over all its walls, a bot stood for
        // five minutes with the next leaf in its bag)
        if soaks && rises {
            self.job().rise = Some(feet);
            return Ok(false);
        }
        if (pool || soaks) && now % 20 == 0 {
            if let Some(way) = way_to_open(&self.world, plan, feet, 6000) {
                crate::ledger::emit(
                    json!({"event":"walks_out","worker":self.name,"from":feet,"to":way.last(),"steps":way.len(),"target":target}),
                );
                self.stepper.set_path(way);
                self.path_target = None;
                self.job().hole_up_at = now + 45;
                return Ok(false);
            }
        }
        // (a wire of the build at its feet takes no filler: one was clicked at 2400 times)
        let taken = !self.world.is_air(feet.0, feet.1, feet.2)
            && !self.world.is_fluid(feet.0, feet.1, feet.2)
            && !grows_over(self.world.block_name(feet.0, feet.1, feet.2).unwrap_or(""));
        // (nor can it rise from there: it stood on a wire deep in a register for minutes)
        let under_build = (1..=24).any(|d| {
            plan.cells
                .get(&(feet.0, feet.1 + d, feet.2))
                .is_some_and(|w| !registry::block_info(*w).is_air())
        });
        if (pool
            || soaks
            || taken && under_build
            || self.world.is_solid(feet.0, feet.1 + 2, feet.2))
            && now > since + 120
            && self.job().let_free < 8
        {
            // the build closed over it: out through a hole, which is closed from outside
            let j = self.job();
            (j.let_free, j.freeing, j.leaving, j.no_perch) = (j.let_free + 1, true, None, None);
            self.walled_in(tx, plan).await?;
            return Ok(false);
        }
        if taken || self.world.is_solid(feet.0, feet.1 + 2, feet.2) || feet.1 > target.1 + 2 {
            return self.chase_out_of_reach(tx, target).await;
        }
        // (a filler beside a fluid could not be dug again)
        if pool || soaks {
            return Ok(false);
        }
        match plan
            .cells
            .get(&feet)
            .filter(|s| !registry::block_info(**s).is_air())
        {
            Some(_) => {
                if rises {
                    self.job().rise = Some(feet);
                    return Ok(false);
                }
                self.job().steps.insert(feet);
                self.job().lift = Some(feet);
                if matches!(
                    self.try_place_block(tx, feet, None).await?,
                    PlaceOutcome::NoBlocks
                ) {
                    let need = self.filler_need();
                    return Ok(!self.job_fetch(need));
                }
                Ok(false)
            }
            None => {
                self.job().lift = Some(feet);
                match self.try_place_block(tx, feet, None).await? {
                    PlaceOutcome::NoBlocks => {
                        let need = self.filler_need();
                        return Ok(!self.job_fetch(need));
                    }
                    // (on a chest nothing goes under its feet: it stood there for three minutes. From the ground beside it)
                    PlaceOutcome::NoSupport if self.stepper.on_ground && now % 20 == 0 => {
                        self.job().lift = None;
                        if let Some(way) = way_to_open(&self.world, plan, feet, 6000) {
                            crate::ledger::emit(
                                json!({"event":"walks_out","worker":self.name,"from":feet,"to":way.last(),"steps":way.len(),"target":target}),
                            );
                            self.stepper.set_path(way);
                            self.path_target = None;
                            self.job().hole_up_at = now + 45;
                        }
                    }
                    _ => {}
                }
                Ok(false)
            }
        }
    }

    /// The bot digs its way out through this cell of the build: it is this section's to close again, also when it
    /// belongs to a neighbour's (finished, nobody came back to it and the wall kept a hole).
    pub(super) fn opens_build(&mut self, c: Pos) {
        if self.active_lease.is_none() || !self.as_planned(c) {
            return;
        }
        let Some(plan) = self.world.built.clone() else {
            return;
        };
        // (what hangs on it falls off with it: a torch on a neighbour section's block was missing at the end)
        let mut out = vec![c];
        out.extend(
            hung_on(&plan, c)
                .into_iter()
                .filter(|h| self.as_planned(*h)),
        );
        for c in &out {
            // (seen in order before, and then it dug through it: done with a pane out)
            self.job().seen_fine.remove(c);
            self.job().skipped.remove(c);
        }
        if self.job().cells.is_none() {
            // (on the way to a section it has not seen yet)
            self.leave_open(out.clone());
        }
        if let Some(cells) = &mut self.job().cells {
            let new: Vec<(Pos, u32)> = out
                .iter()
                .filter(|c| !cells.iter().any(|(p, _)| p == *c))
                .filter_map(|c| Some((*c, *plan.cells.get(c)?)))
                .collect();
            if !new.is_empty() {
                let cells = Arc::make_mut(cells);
                cells.extend(new);
                cells.sort_unstable_by_key(|(p, _)| (p.1, p.2, p.0));
            }
        }
    }

    /// Fifteen seconds no nearer to its section, or to a hole it is to close, though it is not far: the build stands between,
    /// and it goes through and closes it behind it. (Outside the glass of a finished hall bots climbed to its eaves and stood
    /// there for the three minutes, one for eleven.) False: not so, or no such way.
    pub(super) async fn way_in(&mut self, tx: &mut WireWriter, c: Pos) -> Result<bool> {
        let now = self.tick_num;
        let Some(best) = self
            .active_lease
            .as_ref()
            .filter(|l| l.kind == "SCHEM_BUILD")
            .map(|l| l.travel_best.1)
        else {
            return Ok(false);
        };
        let feet = self.grounded_block_pos();
        if let Some(end) = self.job().inward {
            if self.stepper.has_path() {
                return Ok(true);
            }
            if self.job().trail.as_ref().is_some_and(|t| t.0 == end)
                && !self.step_trail(tx, end, feet).await?
                && self.job().trail.is_some()
            {
                return Ok(true);
            }
            self.job().trail = None;
            self.job().inward = None;
            return Ok(true);
        }
        if now < best + 300
            || now < self.job().inward_at
            || !(self.stepper.on_ground || self.stepper.in_water)
        {
            return Ok(false);
        }
        let Some(plan) = self.world.built.clone() else {
            return Ok(false);
        };
        self.job().inward_at = now + 400;
        let off = |a: Pos| (a.0 - c.0).abs().max((a.2 - c.2).abs());
        // (from farther off a part of the way: 104 blocks from its section a bot went up and down outside a glass wall)
        let to = (off(feet) - 24).max(8);
        let near = |a: Pos| off(a) <= to && (to > 8 || (a.1 - c.1).abs() <= 16);
        let h = |a: Pos| (off(a) - to).max(0) * 10;
        let fillers = self.inv.count_placeable() as usize;
        let l = self.active_lease.as_ref().unwrap();
        let bears = (self.health as i32 - 4).max(0);
        let mut way = None;
        for (put, through) in [(false, false), (true, false), (true, true)] {
            let rules = TrailRules {
                own: &self.world.own_placed,
                no_fill: &l.job.no_fill,
                deep: 5,
                put: put && fillers > 0,
                boxes: &l.boxes,
                through,
            };
            way = trail(&self.world, &plan, feet, &rules, near, h, 40_000).filter(|w| {
                w.iter().filter(|s| s.put.is_some()).count() <= fillers
                    && bruises(&self.world, feet, w) <= bears
            });
            if way.is_some() {
                break;
            }
        }
        crate::ledger::emit(
            json!({"event":"way_in","worker":self.name,"feet":feet,"to":c,"steps":way.as_ref().map(Vec::len)}),
        );
        let Some(way) = way.filter(|w| !w.is_empty()) else {
            return Ok(false);
        };
        self.stepper.clear_path();
        self.path_target = None;
        let end = way.last().map_or(feet, |s| s.to);
        let j = self.job();
        (j.inward, j.trail) = (Some(end), Some((end, way.into(), now)));
        j.way = format!("in by {end:?}");
        Ok(true)
    }

    /// To the chests when no path leads there, from inside the build as from on top of it: by a trail to the ground they
    /// stand on. (Out from under the build was not enough: bots stood on a filler beside its top, 30 up, for minutes.)
    /// False: there is a path, or no such way.
    pub(super) async fn way_home(&mut self, tx: &mut WireWriter, chest: Pos) -> Result<bool> {
        let now = self.tick_num;
        let feet = self.grounded_block_pos();
        if let Some(end) = self.job().home {
            if self.stepper.has_path() {
                return Ok(true);
            }
            if self.job().trail.as_ref().is_some_and(|t| t.0 == end)
                && !self.step_trail(tx, end, feet).await?
                && self.job().trail.is_some()
            {
                return Ok(true);
            }
            self.job().trail = None;
            self.job().home = None;
            self.job().home_at = now + 10;
            return Ok(true);
        }
        if self.stepper.has_path()
            || !(self.stepper.on_ground || self.stepper.in_water)
            || now < self.job().home_at
        {
            return Ok(false);
        }
        self.job().home_at = now + 60;
        let ground = ground_round(&self.world, chest, 30_000);
        // (a chest too far off to be loaded has no ground yet: down to its height will do. 90 blocks away and 20 up, bots
        // stood on their fillers until the trip ran out)
        let there = |c: Pos| {
            if ground.is_empty() {
                (c.1 - chest.1).abs() <= 2
            } else {
                ground.contains(&c)
            }
        };
        if there(feet) {
            self.job().home_since = None;
            return Ok(false);
        }
        let plan = self.world.built.clone().context("no schematic")?;
        let since = *self.job().home_since.get_or_insert(now);
        let fillers = self.inv.count_placeable() as usize;
        let l = self.active_lease.as_ref().unwrap();
        let far_down = ((self.health - 8.0) as i32 + 3).clamp(3, 15);
        let h = |c: Pos| (c.1 - chest.1).abs() * 10;
        // on fillers as far as it has any; else down as deep as it can fall, and after thirty seconds however deep: it comes
        // back at its spawn, and up there it would stay for good
        let last = if now > since + 600 { 80 } else { far_down };
        let mut way = None;
        let bears = self.health as i32 - 4;
        for (put, deep) in [
            (true, 3),
            (true, far_down.min(8)),
            (true, far_down),
            (false, 3),
            (false, far_down.min(8)),
            (false, far_down),
            (false, last),
        ] {
            if put && fillers == 0 {
                continue;
            }
            let rules = TrailRules {
                own: &self.world.own_placed,
                no_fill: &l.job.no_fill,
                deep,
                put,
                boxes: &l.boxes,
                through: true,
            };
            way = trail(&self.world, &plan, feet, &rules, there, h, 12_000)
                .filter(|w| w.iter().filter(|s| s.put.is_some()).count() <= fillers)
                .filter(|w| deep > 15 || bruises(&self.world, feet, w) <= bears.max(0));
            if way.is_some() {
                break;
            }
        }
        crate::ledger::emit(
            json!({"event":"way_home","worker":self.name,"feet":feet,"chest":chest,"steps":way.as_ref().map(Vec::len),"fillers":fillers,"ground":ground.len()}),
        );
        let Some(way) = way else { return Ok(false) };
        let end = way.last().map_or(feet, |s| s.to);
        let j = self.job();
        (j.home, j.trail) = (Some(end), Some((end, way.into(), now)));
        j.way = format!("to the chests by {end:?}");
        Ok(true)
    }

    /// The fluids whose roof is still to come and that would run into nothing unbuilt: the lowest layer of them. Poured now;
    /// once the build is closed over them nobody gets in (the water of a drop shaft, on signs, every eleven blocks).
    fn early_pour(&mut self, plan: &schem::Plan, pour: &[(Pos, u32)]) -> Vec<(Pos, u32)> {
        let now = self.tick_num;
        if now >= self.job().early_at {
            let mut found: Vec<Pos> = Vec::new();
            let j = &self.active_lease.as_ref().unwrap().job;
            let mut roofed: Vec<Pos> = pour
                .iter()
                .map(|p| p.0)
                .filter(|c| {
                    !j.skipped.contains_key(c)
                        && (in_shaft(plan, *c) || roof_to_come(&self.world, plan, *c))
                })
                .collect();
            roofed.sort_unstable_by_key(|c| (c.1, c.0, c.2));
            let waits = |c: &Pos| j.later.get(c).is_some_and(|t| *t > now);
            // (nor what lies over one that was put off)
            let over = |c: &Pos| {
                (1..=24)
                    .map(|d| (c.0, c.1 - d, c.2))
                    .take_while(|b| pour.iter().any(|p| p.0 == *b))
                    .any(|b| waits(&b))
            };
            roofed.retain(|c| !waits(c) && !over(c));
            for c in roofed {
                if found.first().is_some_and(|f| f.1 < c.1) {
                    break;
                }
                if can_pour(&self.world, c) && !unbuilt_near(&self.world, plan, c) {
                    found.push(c);
                }
            }
            (self.job().early, self.job().early_at) = (found, now + 20);
        }
        let j = self.job();
        let early: Vec<Pos> = j
            .early
            .iter()
            .copied()
            .filter(|c| j.later.get(c).is_none_or(|t| *t <= now))
            .collect();
        pour.iter()
            .filter(|(c, _)| early.contains(c))
            .copied()
            .collect()
    }

    /// The build closed round the bot: it digs a way out through it, and puts the blocks back from outside. True while
    /// that goes on (30 s at most, natural walls are not the build's).
    pub(super) async fn walled_in(
        &mut self,
        tx: &mut WireWriter,
        plan: &schem::Plan,
    ) -> Result<bool> {
        let now = self.tick_num;
        let since = *self.job().leaving.get_or_insert(now);
        let feet = self.pose.block_pos();
        let covered = (1..=24).any(|d| plan.cells.contains_key(&(feet.0, feet.1 + d, feet.2)));
        if !covered && self.job().way_out.take().is_some() {
            // (out: the next time it is shut in counts anew)
            self.job().let_free = 0;
        }
        if !covered || now > since + 600 {
            // (once: what the bot digs after that is another's, and aborted each tick it was begun 9960 times)
            if !std::mem::replace(&mut self.job().left_off, true) {
                self.world.let_out = false;
                if let Some(pb) = self.pending_break.take() {
                    self.maybe_abort_break(tx, pb.pos).await?;
                }
            }
            return Ok(false);
        }
        self.job().left_off = false;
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
        // through the build where it can be opened (straight on there was a hopper, and it stood before that for minutes)
        let on = self.active_lease.as_ref().and_then(|l| {
            l.job
                .way_out
                .filter(|o| l.job.trail.as_ref().is_some_and(|t| t.0 == *o))
        });
        if let Some(end) = on {
            self.step_trail(tx, end, self.grounded_block_pos()).await?;
            return Ok(true);
        }
        if self.stepper.on_ground && self.pending_break.is_none() && now >= self.job().trail_at {
            self.job().trail_at = now + 40;
            let feet = self.grounded_block_pos();
            let j = &self.active_lease.as_ref().unwrap().job;
            let fillers = self.inv.count_placeable() as usize;
            let far_down = ((self.health - 8.0) as i32 + 3).clamp(3, 15);
            let mut rules = TrailRules {
                own: &self.world.own_placed,
                no_fill: &j.no_fill,
                deep: 3,
                put: fillers > 0,
                boxes: &self.active_lease.as_ref().unwrap().boxes,
                through: true,
            };
            let goal = |c: Pos| out(c.0, c.1, c.2);
            let mut way = trail(&self.world, plan, feet, &rules, goal, |_| 0, 9000);
            if way
                .as_ref()
                .is_none_or(|w| w.iter().filter(|s| s.put.is_some()).count() > fillers)
            {
                (rules.put, rules.deep) = (false, far_down);
                way = trail(&self.world, plan, feet, &rules, goal, |_| 0, 9000);
            }
            if let Some(way) = way {
                let end = way.last().map_or(feet, |s| s.to);
                let j = self.job();
                (j.way_out, j.trail) = (Some(end), Some((end, way.into(), now)));
                j.way = format!("out through the build to {end:?}");
                return Ok(true);
            }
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
        if self.job().rise == Some(cell) {
            if (me[0] - f64::from(cell.0) - 0.5).hypot(me[2] - f64::from(cell.2) - 0.5) > 1.0
                || tries >= 3
                || me[1] > f64::from(cell.1) + 2.0
            {
                self.job().rise = None;
                return Ok(());
            }
            if body_in(me, cell) {
                if self.stepper.on_ground {
                    self.stepper.trigger_jump();
                    self.pillar_jump_until = self.tick_num + 12;
                }
                return Ok(());
            }
        }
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
        if let Some(l) = click
            .look
            .filter(|_| schem::turns_by_head(registry::block_info(want).name))
        {
            let now = self.tick_num;
            let held = self.pose.angles == l;
            let since = match self.job().aimed {
                Some((a, t)) if a == l && held => t,
                _ => {
                    self.stepper.clear_path();
                    self.pose.angles = l;
                    self.job().aimed = Some((l, now));
                    tx.send(
                        SB_MOVE_PLAYER_ROT,
                        &encode_move_rot(&self.pose, self.stepper.on_ground, false),
                    )
                    .await?;
                    self.sent_rot = Some(l);
                    now
                }
            };
            // (longer each time it came out wrong: a slow server)
            if now < since + 2 + 4 * u64::from(tries.min(4)) {
                return Ok(());
            }
        }
        if self.swap_under_way(slot) {
            return Ok(());
        }
        self.stepper.clear_path();
        self.chase = None;
        // (a chest: see open_clicks)
        let sneak = sup != cell
            && (schem::is_chest(registry::block_info(want).name)
                || self
                    .world
                    .block_name(sup.0, sup.1, sup.2)
                    .is_some_and(schem::opens));
        self.set_sneak(tx, sneak).await?;
        self.select_slot_choice(tx, slot).await?;
        let cursor = match click.face {
            Direction::Up => [click.spot[0], 1.0, click.spot[1]],
            Direction::Down => [click.spot[0], 0.0, click.spot[1]],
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
        let n = schem::step(click.face);
        let over = (sup.0 + n.0, sup.1 + n.1, sup.2 + n.2);
        let spill = sup == cell && self.world.is_air(over.0, over.1, over.2);
        let j = self.job();
        if spill {
            j.spills.push((over, now));
        }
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
                self.slot_ops.push((seq, now, SlotOp::Use { hotbar }));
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
        // where its own head is no block goes, however often it jumps (two bots did for five minutes)
        let feet = self.grounded_block_pos();
        if self.stepper.on_ground && c == (feet.0, feet.1 + 1, feet.2) {
            let at = self
                .world
                .find_place_support(c.0, c.1, c.2)
                .map_or(c, |s| s.0);
            let reach = move |_: &World, eye: [f64; 3], feet: Pos| {
                dist_to_block(eye[0], eye[1], eye[2], at.0, at.1, at.2) <= 4.3
                    && feet != c
                    && (feet.0, feet.1 + 1, feet.2) != c
            };
            if self.job_walk(tx, cell, reach).await? {
                self.job_skip(cell, "out of reach");
            }
            return Ok(());
        }
        // (off the middle of its cell, a shoulder in the one next door: it jumped there for five minutes to make room)
        if self.stepper.on_ground && (c.0, c.2) != (feet.0, feet.2) && body_in(self.pose.xyz, c) {
            if !self.stepper.has_path() {
                let tries = self.job().tries.entry(c).or_default();
                *tries += 1;
                if *tries > 20 {
                    self.job_skip(cell, "out of reach");
                    return Ok(());
                }
                let to = if self.world.holds(feet.0, feet.1 - 1, feet.2) {
                    feet
                } else {
                    on_edge(&self.world, self.pose.xyz).unwrap_or(feet)
                };
                self.stepper.set_path(vec![to]);
                self.path_target = None;
            }
            return Ok(());
        }
        // where to stand for it is looked for round the cell itself: with its foot on the ground 32 lower there is no such
        // place (22 s for each of eight stairs). What is in reach up here first, then down to the foot
        let foot = (c.1 - cell.1).abs() > 5;
        if foot && feet.1 > c.1 + 10 && !self.job().retried {
            self.job_skip(cell, "over a scaffold that begins far below");
            return Ok(());
        }
        let round = if foot { c } else { cell };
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
                let at = self
                    .world
                    .find_place_support(c.0, c.1, c.2)
                    .map_or(c, |s| s.0);
                let reach = move |_: &World, eye: [f64; 3], feet: Pos| {
                    dist_to_block(eye[0], eye[1], eye[2], at.0, at.1, at.2) <= 4.3
                        && feet != c
                        && (feet.0, feet.1 + 1, feet.2) != c
                };
                if self.job_walk(tx, round, reach).await? {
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
    fn a_filler_to_pour_against_stays_until_the_water_is_in() {
        // its cell is planned as flowing water: any other filler there goes at once
        let running = state("water", &[("level", "1")]);
        assert!(matches!(
            cell_work(state("dirt", &[]), running, "exact", true),
            CellWork::Dig
        ));
        assert!(matches!(
            cell_work(running, running, "exact", true),
            CellWork::Fine
        ));
    }

    #[test]
    fn a_finished_block_that_changes_is_noted() {
        let state = |n: &str| {
            (0..40_000)
                .find(|s| registry::block_info(*s).name == n)
                .unwrap()
        };
        let (note, air) = (schem::norm(state("note_block")), 0);
        let mut w = flat();
        let mut plan = schem::Plan::default();
        plan.cells.extend([((1, 80, 1), note), ((1, 80, 2), air)]);
        w.built = Some(Arc::new(plan));
        w.set_block(1, 80, 1, note);
        assert!(w.moved.is_empty(), "built, not moved");
        w.set_block(1, 80, 2, state("dirt"));
        assert!(w.moved.is_empty(), "a filler");
        w.set_block(1, 80, 2, air);
        w.set_block(1, 80, 1, air);
        w.set_block(1, 80, 2, note);
        assert!(
            w.moved.contains_key(&(1, 80, 1)) && w.moved.contains_key(&(1, 80, 2)),
            "pushed on by one"
        );
    }

    #[test]
    fn a_note_block_with_anothers_note_is_out_of_tune() {
        let mut w = flat();
        let note = |n: &str| state("note_block", &[("note", n)]);
        let mut plan = schem::Plan::default();
        plan.cells.insert((1, 80, 1), schem::norm(note("20")));
        plan.finish.insert((1, 80, 1), note("20"));
        assert!(!out_of_tune(&w, &plan, (1, 80, 1)), "none there");
        w.set_block(1, 80, 1, note("20"));
        assert!(!out_of_tune(&w, &plan, (1, 80, 1)));
        w.set_block(1, 80, 1, note("7"));
        assert!(out_of_tune(&w, &plan, (1, 80, 1)));
    }

    #[test]
    fn from_an_edge_onto_the_block_that_holds_it() {
        let mut w = flat();
        w.set_block(1, 80, 1, state("stone", &[]));
        assert_eq!(
            on_edge(&w, [2.29, 81.0, 1.5]),
            Some((1, 81, 1)),
            "by a shoulder"
        );
        assert_eq!(on_edge(&w, [1.5, 81.0, 1.5]), None, "in the middle of it");
        assert_eq!(on_edge(&w, [2.5, 81.0, 1.5]), None, "past it");
        w.set_block(1, 82, 1, state("stone", &[]));
        assert_eq!(on_edge(&w, [2.29, 81.0, 1.5]), None, "no room for its head");
    }

    #[test]
    fn the_nearest_of_the_top_fillers_goes_first() {
        let w = flat();
        let left = vec![(0, 80, 0), (12, 82, 12), (0, 79, 0), (1, 70, 0)];
        assert_eq!(
            next_down(&w, &left, (1, 80, 1), None),
            Some((0, 80, 0)),
            "near, not the highest, and not the one under it"
        );
        assert_eq!(
            next_down(&w, &left, (1, 80, 1), Some((1, 70, 0))),
            Some((1, 70, 0)),
            "on its way to that one"
        );
        assert_eq!(
            next_down(&w, &[(0, 80, 0), (3, 80, 3)], (0, 81, 0), None),
            Some((3, 80, 3)),
            "what it stands on last"
        );
        assert_eq!(next_down(&w, &[], (0, 80, 0), None), None);
        // (as it floats up and down: the one begun stays)
        let two = [(0, 72, 4), (1, 70, 4)];
        let begun = next_down(&w, &two, (2, 72, 0), None);
        assert_ne!(begun, next_down(&w, &two, (2, 68, 0), None));
        assert_eq!(next_down(&w, &two, (2, 68, 0), begun), begun);
        assert_eq!(
            on_with(&two, Some((9, 9, 9)), begun),
            begun,
            "an old way to something else"
        );
        assert_eq!(on_with(&two, Some(two[1]), Some(two[0])), Some(two[1]));
        assert_eq!(on_with(&two, None, Some((9, 9, 9))), None);
    }

    #[test]
    fn up_a_pillar_whatever_block_is_the_nearest() {
        // up from the ground, then on its own pillar with another target: still up
        assert!(!up_or_down(None, 100, false));
        assert!(!up_or_down(Some((100, false)), 157, true));
        assert!(up_or_down(Some((100, true)), 157, false));
        assert!(up_or_down(Some((100, false)), 300, true));
    }

    #[test]
    fn what_a_jumping_bot_comes_down_on_is_not_dug() {
        let mut w = flat();
        let dirt = state("dirt", &[]);
        for y in 90..=92 {
            w.set_block(8, y, 8, dirt);
        }
        // standing on it, and a block high in a jump over it
        assert!(
            !holds_up(&w, (8, 93, 8), (8, 92, 8)),
            "the next one holds it"
        );
        w.set_block(8, 91, 8, 0);
        w.set_block(8, 90, 8, 0);
        assert!(holds_up(&w, (8, 93, 8), (8, 92, 8)));
        assert!(holds_up(&w, (8, 94, 8), (8, 92, 8)));
        assert!(!holds_up(&w, (9, 93, 8), (8, 92, 8)), "beside it");
    }

    #[test]
    fn no_dig_under_the_feet_high_up() {
        let mut w = flat();
        let dirt = state("dirt", &[]);
        for y in [0, 1, 2, 20] {
            w.set_block(1, y, 1, dirt);
        }
        assert!(safe_down(&w, (1, 2, 1)) && safe_down(&w, (1, 1, 1)));
        assert!(safe_down(&w, (1, 5, 1)), "three down is no harm");
        assert!(!safe_down(&w, (1, 20, 1)), "the end of a bridge");
    }

    #[test]
    fn water_between_fences_is_poured_against_a_filler() {
        let mut w = flat();
        let fence = state("bamboo_fence", &[("waterlogged", "false")]);
        w.set_block(
            5,
            64,
            5,
            state(
                "cobblestone_slab",
                &[("type", "bottom"), ("waterlogged", "false")],
            ),
        );
        w.set_block(5, 65, 4, fence);
        w.set_block(4, 65, 5, fence);
        let mut plan = schem::Plan::default();
        assert!(!can_pour(&w, (5, 65, 5)));
        plan.cells.insert((6, 65, 5), fence);
        w.set_block(5, 64, 6, state("stone", &[]));
        assert_eq!(pour_prop(&w, &plan, (5, 65, 5)), Some((5, 65, 6)));
        w.set_block(5, 65, 6, state("dirt", &[]));
        assert!(can_pour(&w, (5, 65, 5)));
    }

    #[test]
    fn a_filler_is_followed_where_a_piston_pushed_it() {
        let mut w = flat();
        w.set_block(
            5,
            5,
            5,
            state("piston", &[("extended", "false"), ("facing", "south")]),
        );
        let own = HashSet::from([(5, 5, 6)]);
        let mut plan = schem::Plan::default();
        plan.cells.insert((5, 5, 7), state("air", &[]));
        assert!(pushed(&w, &plan, &own).is_empty(), "dug, not pushed");
        w.set_block(5, 5, 7, state("dirt", &[]));
        assert_eq!(pushed(&w, &plan, &own), vec![((5, 5, 6), (5, 5, 7))]);
        w.set_block(
            5,
            5,
            5,
            state("piston", &[("extended", "false"), ("facing", "north")]),
        );
        assert!(pushed(&w, &plan, &own).is_empty());
    }

    #[test]
    fn a_block_of_the_build_is_found_where_a_piston_pushed_it() {
        let mut w = flat();
        let north = state("piston", &[("extended", "false"), ("facing", "north")]);
        let note = state("note_block", &[]);
        let mut plan = schem::Plan::default();
        plan.cells.insert((5, 5, 4), state("air", &[]));
        plan.cells.insert((5, 5, 5), north);
        w.set_block(5, 5, 4, north);
        w.set_block(5, 5, 5, note);
        assert_eq!(
            pushed_on(&w, &plan, (5, 5, 5), north),
            None,
            "no piston behind it"
        );
        w.set_block(5, 5, 11, north);
        assert_eq!(pushed_on(&w, &plan, (5, 5, 5), north), Some((5, 5, 4)));
        plan.cells.insert((5, 5, 4), north);
        assert_eq!(
            pushed_on(&w, &plan, (5, 5, 5), north),
            None,
            "it belongs there"
        );
    }

    #[test]
    fn out_of_a_dry_shaft_on_foot() {
        let mut w = flat();
        let (stone, water) = (state("stone", &[]), state("water", &[("level", "0")]));
        let mut plan = schem::Plan::default();
        // a shaft of one cell with a door to the east
        let (mut feet, mut floor) = ((5, 0, 5), 0);
        while !(w.holds(5, floor - 1, 5) && w.is_air(5, floor, 5)) {
            floor += 1;
        }
        feet.1 = floor;
        for y in floor..floor + 6 {
            for (x, z) in [(4, 5), (6, 5), (5, 4), (5, 6)] {
                if (x, z) != (6, 5) || y > floor + 1 {
                    w.set_block(x, y, z, stone);
                }
                plan.cells.insert((x, y, z), stone);
            }
            plan.cells.insert((5, y, 5), water);
        }
        let way = way_to_open(&w, &plan, feet, 6000).unwrap();
        assert_eq!(way.first(), Some(&(6, floor, 5)), "through the door");
        assert_eq!(
            way.last(),
            Some(&(7, floor, 5)),
            "past the door's own cells of the build"
        );
        w.set_block(6, floor, 5, stone);
        w.set_block(6, floor + 1, 5, stone);
        assert_eq!(way_to_open(&w, &plan, feet, 6000), None);
    }

    #[test]
    fn water_is_poured_against_a_filler_where_water_will_run() {
        let mut w = flat();
        w.set_block(5, 64, 6, state("stone", &[]));
        let mut plan = schem::Plan::default();
        for c in [(4, 65, 5), (6, 65, 5), (5, 65, 4)] {
            plan.cells.insert(c, state("stone", &[]));
        }
        plan.cells
            .insert((5, 65, 6), state("water", &[("level", "0")]));
        assert_eq!(
            pour_prop(&w, &plan, (5, 65, 5)),
            None,
            "not in another source's cell"
        );
        plan.cells
            .insert((5, 65, 6), state("water", &[("level", "1")]));
        assert_eq!(pour_prop(&w, &plan, (5, 65, 5)), Some((5, 65, 6)));
    }

    #[test]
    fn the_same_slots_are_not_swapped_twice_unanswered() {
        let ops = [(
            8,
            100,
            SlotOp::Swap {
                inv: 20,
                hotbar: 8,
                had: None,
            },
        )];
        let since = super::super::blocks::swapped_since;
        assert!(since(&ops, 20, 8, 7, 101));
        assert!(!since(&ops, 21, 8, 7, 101), "other slots");
        assert!(!since(&ops, 20, 8, 8, 101), "answered");
        assert!(!since(&ops, 20, 8, 7, 120), "no click came after it");
    }

    #[test]
    fn a_trail_goes_on_from_where_the_stride_ended() {
        let walk = |x: i32| Step {
            to: (x, 0, 0),
            put: None,
            dig: None,
            dig2: None,
        };
        let mut steps: std::collections::VecDeque<Step> = [walk(1), walk(2), walk(3)].into();
        steps.push_back(Step {
            put: Some((4, -1, 0)),
            ..walk(4)
        });
        steps.push_back(walk(5));
        assert_eq!(steps_gone(&steps, (0, 0, 0)), 0);
        assert_eq!(steps_gone(&steps, (1, 0, 0)), 1);
        assert_eq!(steps_gone(&steps, (3, 0, 0)), 3);
        // not past what is still to be built
        assert_eq!(steps_gone(&steps, (5, 0, 0)), 0);
        steps.drain(..3);
        assert_eq!(steps_gone(&steps, (4, 0, 0)), 1);
    }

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

    fn way(
        w: &World,
        plan: &schem::Plan,
        from: Pos,
        to: Pos,
        own: &HashSet<Pos>,
    ) -> Option<Vec<Step>> {
        let none = HashSet::new();
        let rules = TrailRules {
            own,
            no_fill: &none,
            deep: 15,
            put: true,
            boxes: &[],
            through: false,
        };
        trail(
            w,
            plan,
            from,
            &rules,
            |c| c == to,
            |c| ((c.0 - to.0).abs() + (c.1 - to.1).abs() + (c.2 - to.2).abs()) * 10,
            20_000,
        )
    }

    #[test]
    fn a_trail_bridges_a_gap_in_free_cells_only() {
        let mut w = flat();
        let stone = state("stone", &[]);
        for (x, y) in [(0, 80), (4, 80)] {
            w.set_block(x, y, 0, stone);
        }
        let mut plan = schem::Plan::default();
        let puts = |s: &[Step]| s.iter().filter_map(|s| s.put).collect::<Vec<_>>();
        let steps = way(&w, &plan, (0, 81, 0), (4, 81, 0), &HashSet::new()).unwrap();
        assert_eq!(puts(&steps), [(1, 80, 0), (2, 80, 0), (3, 80, 0)]);
        // a block is still to come in the middle: round it. Water planned beside a cell: no filler there either
        plan.cells.insert((2, 80, 0), stone);
        plan.cells
            .insert((2, 80, 2), state("water", &[("level", "0")]));
        let steps = way(&w, &plan, (0, 81, 0), (4, 81, 0), &HashSet::new()).unwrap();
        assert!(
            puts(&steps)
                .iter()
                .all(|c| *c != (2, 80, 0) && *c != (2, 80, 1)),
            "{steps:?}"
        );
        assert_eq!(steps.last().unwrap().to, (4, 81, 0));
    }

    #[test]
    fn a_trail_goes_down_the_own_pillar_and_not_through_the_build() {
        let mut w = flat();
        let dirt = state("dirt", &[]);
        let own: HashSet<Pos> = (64..90).map(|y| (0, y, 0)).collect();
        for c in &own {
            w.set_block(c.0, c.1, c.2, dirt);
        }
        let steps = way(&w, &schem::Plan::default(), (0, 90, 0), (0, 64, 0), &own).unwrap();
        assert!(
            steps.iter().any(|s| s.dig == Some((0, 89, 0)))
                || steps.iter().all(|s| s.dig.is_none())
        );
        // the pillar became part of the build: over the edge is too deep, a filler beside it is not dug from above
        let mut plan = schem::Plan::default();
        own.iter().for_each(|c| {
            plan.cells.insert(*c, dirt);
        });
        assert!(
            way(&w, &plan, (0, 90, 0), (0, 64, 0), &own)
                .is_none_or(|s| s.iter().all(|s| s.dig.is_none()))
        );
    }

    #[test]
    fn a_filler_that_would_not_come_out_is_no_way_down() {
        let mut w = flat();
        let own: HashSet<Pos> = (64..90).map(|y| (0, y, 0)).collect();
        for c in &own {
            w.set_block(c.0, c.1, c.2, state("dirt", &[]));
        }
        let down = |no_fill: &HashSet<Pos>| {
            let rules = TrailRules {
                own: &own,
                no_fill,
                deep: 3,
                put: false,
                boxes: &[],
                through: false,
            };
            trail(
                &w,
                &schem::Plan::default(),
                (0, 90, 0),
                &rules,
                |c| c == (0, 88, 0),
                |_| 0,
                4000,
            )
        };
        assert!(down(&HashSet::new()).is_some());
        assert!(down(&HashSet::from([(0, 89, 0)])).is_none());
    }

    #[test]
    fn a_trail_leads_out_through_the_build_when_it_may() {
        let mut w = flat();
        let (stone, hopper) = (state("stone", &[]), state("hopper", &[("facing", "down")]));
        let mut plan = schem::Plan::default();
        // a cell one wide with a lid: hoppers on three sides, stone on the fourth and over it
        for (c, s) in [
            ((1, 0), hopper),
            ((-1, 0), hopper),
            ((0, -1), hopper),
            ((0, 1), stone),
        ] {
            for y in 64..66 {
                w.set_block(c.0, y, c.1, s);
                plan.cells.insert((c.0, y, c.1), s);
            }
        }
        w.set_block(0, 66, 0, stone);
        plan.cells.insert((0, 66, 0), stone);
        let plan = std::sync::Arc::new(plan);
        w.built = Some(plan.clone());
        let none = HashSet::new();
        let look = |through: bool| {
            let rules = TrailRules {
                own: &none,
                no_fill: &none,
                deep: 3,
                put: true,
                boxes: &[],
                through,
            };
            trail(
                &w,
                &plan,
                (0, 64, 0),
                &rules,
                |c| c == (0, 64, 3),
                |_| 0,
                9000,
            )
        };
        assert!(look(false).is_none());
        let digs: Vec<Pos> = look(true)
            .unwrap()
            .iter()
            .flat_map(|s| [s.dig, s.dig2])
            .flatten()
            .collect();
        assert!(
            !digs.is_empty() && digs.iter().all(|c| plan.cells[c] == stone),
            "{digs:?}"
        );
    }

    #[test]
    fn a_lid_is_over_a_fluid_closed_in_on_all_sides() {
        let (glass, water) = (state("glass", &[]), state("water", &[("level", "0")]));
        let mut plan = schem::Plan::default();
        for x in -1..=2 {
            for z in -1..=1 {
                plan.cells.insert(
                    (x, 64, z),
                    if z == 0 && (0..=1).contains(&x) {
                        water
                    } else {
                        glass
                    },
                );
                plan.cells.insert((x, 65, z), glass);
            }
        }
        assert!(lid(&plan, (0, 65, 0)) && lid(&plan, (1, 65, 0)) && !lid(&plan, (0, 65, 1)));
        // open to a side: the bucket gets in there
        plan.cells.remove(&(0, 64, 1));
        assert!(!lid(&plan, (0, 65, 0)));
    }

    #[test]
    fn a_shaft_is_filled_as_its_walls_go_up() {
        let (wall, lava) = (state("cobblestone", &[]), state("lava", &[("level", "0")]));
        let mut plan = schem::Plan::default();
        for y in 64..=70 {
            plan.cells.insert((0, y, 0), lava);
            for c in [(1, y, 0), (-1, y, 0), (0, y, 1), (0, y, -1)] {
                plan.cells.insert(c, wall);
            }
        }
        assert!(
            in_shaft(&plan, (0, 64, 0)) && !in_shaft(&plan, (0, 70, 0)),
            "the top one is in reach"
        );
        let dry: HashSet<Pos> = (64..=70).map(|y| (0, y, 0)).collect();
        assert!(!walls_up(&plan, &dry, (1, 65, 0)) && walls_up(&plan, &dry, (1, 66, 0)));
        let dry: HashSet<Pos> = (65..=70).map(|y| (0, y, 0)).collect();
        assert!(!walls_up(&plan, &dry, (1, 66, 0)) && walls_up(&plan, &dry, (1, 67, 0)));
        assert!(!walls_up(&plan, &dry, (5, 69, 0)), "not its wall");
    }

    #[test]
    fn a_buried_block_gets_its_water_before_it_is_shut_in() {
        let wall = state("cobblestone", &[]);
        let (leaf, wet) = (
            state("oak_leaves", &[("waterlogged", "false")]),
            state("oak_leaves", &[("waterlogged", "true")]),
        );
        let mut plan = schem::Plan::default();
        for y in 63..=68 {
            let mid = if (64..68).contains(&y) { leaf } else { wall };
            plan.cells.insert((0, y, 0), mid);
            if mid == leaf {
                plan.finish.insert((0, y, 0), wet);
            }
            for c in [(1, y, 0), (-1, y, 0), (0, y, 1), (0, y, -1)] {
                plan.cells.insert(c, wall);
            }
        }
        assert!(
            buried(&plan, (0, 64, 0)) && buried(&plan, (0, 67, 0)) && !buried(&plan, (0, 63, 0))
        );
        let dry: HashSet<Pos> = (64..68).map(|y| (0, y, 0)).collect();
        assert!(shuts_dry(&plan, &dry, (0, 65, 0)) && shuts_dry(&plan, &dry, (1, 66, 0)));
        assert!(
            !shuts_dry(&plan, &dry, (0, 64, 0))
                && !shuts_dry(&plan, &dry, (1, 65, 0))
                && !shuts_dry(&plan, &dry, (3, 66, 0))
        );
        assert!(!shuts_dry(&plan, &HashSet::new(), (0, 65, 0)));
        // a side stays open: the water gets in later
        plan.cells.remove(&(1, 65, 0));
        assert!(!buried(&plan, (0, 65, 0)));
    }

    #[test]
    fn a_trail_spares_blocks_that_hold_water() {
        let mut w = flat();
        let (stone, wet, dry) = (
            state("stone", &[]),
            state("oak_leaves", &[("waterlogged", "true")]),
            state("oak_leaves", &[("waterlogged", "false")]),
        );
        // shut in behind bedrock with one leaf to go out by
        let bed = state("bedrock", &[]);
        for y in 64..=66 {
            for (x, z) in [(1, 0), (-1, 0), (0, -1), (1, 1), (-1, 1), (0, 1)] {
                w.set_block(x, y, z, bed);
            }
        }
        w.set_block(0, 66, 0, bed);
        let mut plan = schem::Plan::default();
        plan.cells.insert((0, 64, 1), dry);
        plan.cells.insert((0, 65, 1), stone);
        w.set_block(0, 65, 1, stone);
        let none = HashSet::new();
        let look = |w: &World, plan: &schem::Plan| {
            let rules = TrailRules {
                own: &none,
                no_fill: &none,
                deep: 3,
                put: true,
                boxes: &[],
                through: true,
            };
            trail(
                w,
                plan,
                (0, 64, 0),
                &rules,
                |c| c == (0, 64, 3),
                |_| 0,
                9000,
            )
            .is_some()
        };
        for (leaf, through) in [(dry, true), (wet, false)] {
            w.set_block(0, 64, 1, leaf);
            assert_eq!(look(&w, &plan), through, "waterlogged: {}", leaf == wet);
        }
    }

    #[test]
    fn no_pillar_in_a_cell_for_a_block_with_water() {
        let mut w = flat();
        let (leaf, wet, bed) = (
            state("oak_leaves", &[("waterlogged", "false")]),
            state("oak_leaves", &[("waterlogged", "true")]),
            state("bedrock", &[]),
        );
        // a pit one wide and three deep: the only way out is up on what it puts under itself
        for y in 64..=66 {
            for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                w.set_block(x, y, z, bed);
            }
        }
        let boxes = [Box3 {
            x: -8,
            y: 60,
            z: -8,
            east: 8,
            top: 80,
            south: 8,
        }];
        let none = HashSet::new();
        for holds_water in [false, true] {
            let mut plan = schem::Plan::default();
            for y in 64..=66 {
                plan.cells.insert((0, y, 0), leaf);
                if holds_water {
                    plan.finish.insert((0, y, 0), wet);
                }
            }
            let rules = TrailRules {
                own: &none,
                no_fill: &none,
                deep: 3,
                put: true,
                boxes: &boxes,
                through: false,
            };
            assert_eq!(
                trail(
                    &w,
                    &plan,
                    (0, 64, 0),
                    &rules,
                    |c| c == (1, 67, 0),
                    |_| 0,
                    9000
                )
                .is_some(),
                !holds_water
            );
        }
    }

    #[test]
    fn a_torch_goes_with_the_block_it_hangs_on() {
        let mut plan = schem::Plan::default();
        plan.cells.insert((0, 64, 0), state("light_blue_wool", &[]));
        plan.cells.insert(
            (0, 64, -1),
            state(
                "redstone_wall_torch",
                &[("facing", "north"), ("lit", "false")],
            ),
        );
        plan.cells.insert((1, 64, 0), state("glass", &[]));
        plan.cells.insert((-1, 64, 0), state("air", &[]));
        assert_eq!(hung_on(&plan, (0, 64, 0)), vec![(0, 64, -1)]);
    }

    #[test]
    fn a_trail_leads_up_and_out_under_a_roof_over_the_walls() {
        // a hole one deep, a block of the build over each of its walls: one of those comes out
        let stone = state("stone", &[]);
        let mut w = flat();
        let mut plan = schem::Plan::default();
        for (x, z) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for y in [64, 66] {
                w.set_block(x, y, z, stone);
                plan.cells.insert((x, y, z), stone);
            }
        }
        // (its walls can't be opened: they hold a pool)
        plan.cells
            .insert((0, 64, 0), state("water", &[("level", "0")]));
        let none = HashSet::new();
        let mut rules = TrailRules {
            own: &none,
            no_fill: &none,
            deep: 3,
            put: false,
            boxes: &[],
            through: true,
        };
        let goal = |c: Pos| c.0.abs() > 3 || c.2.abs() > 3;
        let way = trail(&w, &plan, (0, 64, 0), &rules, goal, |_| 0, 9000).expect("a way");
        assert_eq!(
            (way[0].to.1, way[0].dig.map(|c| c.1), way[0].dig2),
            (65, Some(66), None)
        );
        rules.through = false;
        assert!(trail(&w, &plan, (0, 64, 0), &rules, goal, |_| 0, 9000).is_none());
    }

    #[test]
    fn a_poured_source_keeps_its_place() {
        let (lava, runs) = (
            state("lava", &[("level", "0")]),
            state("lava", &[("level", "2")]),
        );
        let mut plan = schem::Plan::default();
        plan.cells.insert((0, 64, 0), lava);
        let mut w = flat();
        assert!(!poured_as_planned(&w, &plan, (0, 64, 0)));
        w.set_block(0, 64, 0, runs);
        assert!(
            !poured_as_planned(&w, &plan, (0, 64, 0)),
            "it only runs there"
        );
        w.set_block(0, 64, 0, lava);
        w.set_block(1, 64, 0, lava);
        assert!(
            poured_as_planned(&w, &plan, (0, 64, 0)) && !poured_as_planned(&w, &plan, (1, 64, 0))
        );
    }

    #[test]
    fn tnt_waits_for_every_other_block() {
        let place = [
            ((0, 64, 0), state("tnt", &[("unstable", "false")])),
            ((1, 64, 0), state("glass", &[])),
        ];
        assert!(more_than_tnt(&place, |_| false));
        assert!(!more_than_tnt(&place, |c| *c == (1, 64, 0)));
        assert!(!more_than_tnt(&place[..1], |_| false));
    }

    #[test]
    fn a_fluid_waits_only_for_what_it_would_run_into() {
        let (glass, water) = (state("glass", &[]), state("water", &[("level", "0")]));
        let mut w = flat();
        let mut plan = schem::Plan::default();
        plan.cells.insert((0, 64, 0), water);
        for c in [(1, 64, 0), (-1, 64, 0), (0, 64, 1), (0, 64, -1)] {
            plan.cells.insert(c, glass);
            w.set_block(c.0, c.1, c.2, glass);
        }
        plan.cells.insert((3, 64, 0), glass);
        assert!(
            !unbuilt_near(&w, &plan, (0, 64, 0)),
            "closed in: what is still to come behind the glass does not matter"
        );
        w.set_block(1, 64, 0, state("air", &[]));
        assert!(unbuilt_near(&w, &plan, (0, 64, 0)), "a side still open");
        plan.cells.remove(&(1, 64, 0));
        assert!(
            unbuilt_near(&w, &plan, (0, 64, 0)),
            "it would flow to the one still to come"
        );
        plan.cells.remove(&(3, 64, 0));
        assert!(!unbuilt_near(&w, &plan, (0, 64, 0)));
    }

    #[test]
    fn a_fluid_is_poured_before_its_roof_stands() {
        let (sign, water) = (state("glass", &[]), state("water", &[("level", "0")]));
        let mut w = flat();
        let mut plan = schem::Plan::default();
        plan.cells.insert((0, 64, 0), water);
        assert!(
            !roof_to_come(&w, &plan, (0, 64, 0)),
            "open to the sky for good"
        );
        plan.cells.insert((0, 74, 0), sign);
        assert!(roof_to_come(&w, &plan, (0, 64, 0)));
        w.set_block(0, 74, 0, sign);
        assert!(!roof_to_come(&w, &plan, (0, 64, 0)));
    }

    #[test]
    fn the_ground_round_a_chest_is_not_the_top_of_a_tower() {
        let mut w = flat();
        let stone = state("stone", &[]);
        w.set_block(3, 64, 3, stone);
        for y in 64..80 {
            w.set_block(6, y, 6, stone);
        }
        let g = ground_round(&w, (0, 64, 0), 30_000);
        assert!(g.contains(&(10, 64, 10)) && g.contains(&(3, 65, 3)) && !g.contains(&(6, 80, 6)));
        // from the tower down with nothing in hand: too deep, and as the last way out however deep
        let none = HashSet::new();
        let down = |deep: i32| {
            let rules = TrailRules {
                own: &none,
                no_fill: &none,
                deep,
                put: false,
                boxes: &[],
                through: true,
            };
            trail(
                &w,
                &schem::Plan::default(),
                (6, 80, 6),
                &rules,
                |c| g.contains(&c),
                |_| 0,
                12_000,
            )
        };
        assert!(down(15).is_none() && down(80).is_some());
    }

    #[test]
    fn sees_when_the_floor_ahead_is_gone() {
        let mut w = flat();
        assert!(
            bottomless(&w, (0, 90, 0))
                && !bottomless(&w, (0, 70, 0))
                && !bottomless(&w, (0, 64, 0))
        );
        w.set_block(0, 89, 0, state("dirt", &[]));
        assert!(!bottomless(&w, (0, 90, 0)));
    }

    #[test]
    fn no_wall_goes_under_the_own_feet() {
        assert!(
            over_a_jump("polished_tuff_wall")
                && over_a_jump("oak_fence")
                && over_a_jump("oak_fence_gate")
        );
        assert!(!over_a_jump("stone") && !over_a_jump("oak_slab") && !over_a_jump("glass_pane"));
    }

    #[test]
    fn no_trail_goes_on_over_lava() {
        let mut w = flat();
        let lava = state("lava", &[("level", "0")]);
        assert!(
            sound_between(&w, (0, 64, 0), (2, 65, 1)) && sound_between(&w, (0, 64, 0), (1, 64, 0))
        );
        w.set_block(1, 63, 0, lava);
        assert!(
            !sound_between(&w, (0, 64, 0), (2, 65, 1))
                && !sound_between(&w, (0, 64, 0), (1, 64, 1))
        );
        // (the cell beside is the trail's own affair)
        assert!(sound_between(&w, (0, 64, 0), (1, 64, 0)));
        // nor over a deep drop
        assert!(!sound_between(&w, (0, 80, 0), (2, 80, 0)));
    }

    #[test]
    fn knows_when_it_left_its_trail() {
        let trail: std::collections::VecDeque<Step> = [Step {
            to: (0, 65, 0),
            put: Some((0, 64, 0)),
            dig: None,
            dig2: None,
        }]
        .into();
        assert!(on_trail(&trail, (0, 64, 0)) && on_trail(&trail, (1, 64, 1)));
        assert!(!on_trail(&trail, (7, 64, -5)));
        assert!(!on_trail(&trail, (0, 58, 1)));
        assert!(!on_trail(&std::collections::VecDeque::new(), (0, 64, 0)));
    }

    #[test]
    fn a_block_out_on_a_sticky_piston_is_left_there() {
        let mut w = flat();
        let block = state("redstone_block", &[]);
        let piston = state(
            "sticky_piston",
            &[("extended", "false"), ("facing", "north")],
        );
        let head = state(
            "piston_head",
            &[("facing", "north"), ("short", "false"), ("type", "sticky")],
        );
        let mut plan = schem::Plan::default();
        plan.cells.insert((5, 70, 5), block);
        plan.cells.insert((5, 70, 6), piston);
        plan.cells.insert((5, 70, 4), 0);
        assert!(moves_power(&plan, (5, 70, 6), piston) && !moves_power(&plan, (5, 70, 5), block));
        assert_eq!(
            front_to_come(&w, &plan, (5, 70, 6), piston),
            Some((5, 70, 5))
        );
        w.set_block(5, 70, 5, block);
        assert_eq!(front_to_come(&w, &plan, (5, 70, 6), piston), None);
        w.set_block(
            5,
            70,
            6,
            state(
                "sticky_piston",
                &[("extended", "true"), ("facing", "north")],
            ),
        );
        w.set_block(5, 70, 5, head);
        assert!(
            !held_out(&w, &plan, (5, 70, 5), block, head),
            "the block is gone"
        );
        w.set_block(5, 70, 4, block);
        assert!(held_out(&w, &plan, (5, 70, 5), block, head));
        assert!(on_sticky_arm(&w, (5, 70, 4)) && !on_sticky_arm(&w, (5, 70, 3)));
    }

    #[test]
    fn an_empty_bucket_goes_through_flowing_water() {
        let mut w = flat();
        let (source, flow) = (
            state("water", &[("level", "0")]),
            state("water", &[("level", "2")]),
        );
        for x in 0..3 {
            w.set_block(x, 64, 0, source);
            w.set_block(x, 65, 0, flow);
        }
        let eye = [1.5, 66.7, 0.5];
        assert!(refills(&w, (1, 64, 0)) && scoop_aim(&w, eye, (1, 64, 0)).is_some());
        w.set_block(1, 65, 0, source);
        assert!(
            scoop_aim(&w, eye, (1, 64, 0)).is_none(),
            "a source over it is taken first"
        );
    }

    #[test]
    fn the_last_look_sees_what_is_out_and_what_is_too_much() {
        let [air, stone, dirt, torch] = ["air", "stone", "dirt", "torch"].map(|n| state(n, &[]));
        assert_eq!(amend(air, stone, "add"), Some(true), "a pane out");
        assert_eq!(
            amend(dirt, stone, "add"),
            Some(false),
            "a filler in the place of a block"
        );
        assert_eq!(
            amend(stone, air, "add"),
            Some(false),
            "pushed into a free cell"
        );
        assert_eq!(amend(stone, stone, "add"), None);
        assert_eq!(amend(air, air, "add"), None);
        assert_eq!(amend(torch, air, "add"), None, "somebody's light");
    }

    #[test]
    fn what_lies_behind_is_closed_and_the_way_on_is_not() {
        let step = |to| Step {
            to,
            put: None,
            dig: None,
            dig2: None,
        };
        // along a tunnel whose roof it opens, then down through its floor
        let steps = [
            Step {
                dig: Some((2, 65, 0)),
                ..step((2, 64, 0))
            },
            Step {
                dig: Some((2, 63, 0)),
                ..step((2, 62, 0))
            },
        ];
        let on = |c| on_the_way(&steps, (1, 64, 0), c);
        assert!(!on((0, 65, 0)) && !on((0, 64, 0)) && !on((1, 66, 0)));
        assert!(
            on((1, 64, 0)) && on((1, 65, 0)) && on((2, 65, 0)) && on((2, 63, 0)) && on((2, 62, 0))
        );
        // one floor down the roof over it may close
        assert!(
            !on_the_way(&[], (2, 62, 0), (2, 65, 0)) && on_the_way(&[], (2, 62, 0), (2, 63, 0))
        );
    }

    #[test]
    fn a_section_without_top_or_bottom_is_surveyed_by_the_plan() {
        let mut plan = schem::Plan::default();
        for c in [(0, 64, 0), (15, 90, 15), (16, 64, 0)] {
            plan.cells.insert(c, state("stone", &[]));
        }
        let boxes = [Box3::new(0, i32::MIN, 0, 15, i32::MAX, 15).unwrap()];
        let mut found: Vec<Pos> = cells_within(&plan, &boxes).collect();
        found.sort();
        assert_eq!(found, [(0, 64, 0), (15, 90, 15)]);
    }

    #[test]
    fn a_pool_is_not_opened_from_below_and_a_farm_keeps_its_stone() {
        let mut plan = schem::Plan::default();
        plan.cells
            .insert((0, 64, 0), state("water", &[("level", "0")]));
        plan.cells
            .insert((0, 60, 0), state("water", &[("level", "3")]));
        assert!(
            holds_pool(&plan, (0, 63, 0)) && holds_pool(&plan, (1, 64, 0)),
            "floor and wall"
        );
        assert!(!holds_pool(&plan, (0, 65, 0)), "its roof may go");
        assert!(!holds_pool(&plan, (0, 59, 0)), "water that only runs there");
        assert!(!farmed(&plan, "cobblestone"));
        plan.cells
            .insert((3, 64, 0), state("lava", &[("level", "0")]));
        assert!(farmed(&plan, "cobblestone") && !farmed(&plan, "dirt"));
    }

    #[test]
    fn a_pillar_with_a_bot_on_it_stays() {
        let mut w = flat();
        let stone = state("stone", &[]);
        for y in 80..=81 {
            w.set_block(5, y, 5, stone);
            w.own_placed.insert((5, y, 5));
        }
        for feet in [83, 84] {
            assert!(carries(&w, (5, feet, 5), (5, 81, 5)), "in its jump");
        }
        assert!(!carries(&w, (5, 82, 5), (5, 81, 5)), "from the top");
        assert!(
            carries(&w, (5, 81, 5), (5, 80, 5)),
            "nothing under that one"
        );
        assert!(carries(&w, (5, 82, 5), (5, 80, 5)), "nor the foot of it");
        assert!(!carries(&w, (6, 82, 5), (5, 81, 5)) && !carries(&w, (5, 80, 5), (5, 81, 5)));
    }

    #[test]
    fn a_lit_bulb_is_replaced() {
        let bulb = |lit, powered| state("waxed_copper_bulb", &[("lit", lit), ("powered", powered)]);
        let dark = bulb("false", "false");
        assert!(schem::needs_finish(dark), "it is looked at");
        assert_eq!(
            schem::finish(bulb("true", "false"), dark, |_| 0),
            schem::Finish::Again
        );
        assert_eq!(
            schem::finish(bulb("true", "true"), dark, |_| 0),
            schem::Finish::Done,
            "the power is still to go"
        );
        let off = bulb("false", "true");
        assert_eq!(
            schem::finish(bulb("true", "true"), off, |_| 0),
            schem::Finish::Pulse,
            "a new one lights at once"
        );
        assert_eq!(
            schem::finish(bulb("true", "false"), off, |_| 0),
            schem::Finish::Done,
            "it goes out when the power comes"
        );
        // the repeater west of it gives it its power, one that faces the other way does not
        let rep = |facing| state("repeater", &[("facing", facing), ("powered", "true")]);
        assert_eq!(
            schem::feeder((5, 70, 5), |q| if q == (4, 70, 5) {
                rep("west")
            } else {
                0
            }),
            Some((4, 70, 5))
        );
        assert_eq!(
            schem::feeder((5, 70, 5), |q| if q == (4, 70, 5) {
                rep("east")
            } else {
                0
            }),
            None
        );
        assert_eq!(schem::finish(dark, dark, |_| 0), schem::Finish::Done);
    }

    #[test]
    fn two_falls_add_up() {
        let mut w = flat();
        let step = |y: i32| Step {
            to: (0, y, 0),
            put: None,
            dig: None,
            dig2: None,
        };
        assert_eq!(bruises(&w, (0, 94, 0), &[step(79), step(64)]), 24);
        assert_eq!(bruises(&w, (0, 70, 0), &[step(67), step(64)]), 0);
        w.set_block(0, 64, 0, state("water", &[("level", "0")]));
        assert_eq!(bruises(&w, (0, 94, 0), &[step(79), step(64)]), 12);
    }

    #[test]
    fn sees_lava_under_the_next_step() {
        let mut w = flat();
        w.set_block(0, 66, 0, state("lava", &[("level", "0")]));
        assert!(over_lava(&w, (0, 70, 0)) && !over_lava(&w, (1, 70, 0)));
        w.set_block(0, 68, 0, state("stone", &[]));
        assert!(!over_lava(&w, (0, 70, 0)));
    }

    #[test]
    fn looks_into_an_empty_chest_three_more_times() {
        assert_eq!([1, 2, 3].map(|t| next_look(1000, t)), [1200, 1400, 1800]);
        assert_eq!(next_look(1000, 4), u64::MAX);
    }

    #[test]
    fn slabs_side_by_side_stay_two() {
        let mut w = flat();
        w.set_block(0, 70, 0, state("stone_slab", &[("type", "bottom")]));
        assert!(open_clicks(&w, (1, 70, 0), state("stone_slab", &[("type", "top")])).is_empty());
        assert!(
            !open_clicks(&w, (1, 70, 0), state("stone_slab", &[("type", "bottom")])).is_empty()
        );
        assert!(!open_clicks(&w, (1, 70, 0), state("oak_slab", &[("type", "top")])).is_empty());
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
        let water = |l: &str| state("water", &[("level", l)]);
        assert_eq!(cell_work(air, water("0"), "add", false), CellWork::Pour);
        assert_eq!(
            cell_work(water("3"), water("0"), "add", false),
            CellWork::Pour
        );
        assert_eq!(
            cell_work(water("0"), water("0"), "add", false),
            CellWork::Fine
        );
        // what runs down from a source comes by itself
        assert_eq!(cell_work(air, water("3"), "add", false), CellWork::Fine);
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
    fn a_pillar_goes_up_where_the_build_leaves_the_column_free() {
        let mut w = flat();
        let stone = state("stone", &[]);
        let mut plan = schem::Plan::default();
        // a wall ten high, and a block sticking out of it over (1, 1)
        for y in 64..74 {
            plan.cells.insert((0, y, 0), stone);
            if y < 72 {
                w.set_block(0, y, 0, stone);
            }
        }
        plan.cells.insert((1, 70, 1), stone);
        let target = (0, 72, 0);
        let reach = |_: &World, e: [f64; 3], f: Pos| {
            dist_to_block(e[0], e[1], e[2], 0, 71, 0) <= 4.3 && f != target
        };
        let p = perches(&w, &plan, (1, 64, 1), target, &HashSet::new(), reach);
        assert!(
            !p.is_empty()
                && p.iter()
                    .all(|p| (p.top.0, p.top.2) != (1, 1) || p.top.1 < 69 || p.ground > 70),
            "under the block: {:?}",
            p.iter()
                .map(|p| (p.top, p.ground))
                .filter(|p| (p.0.0, p.0.2) == (1, 1))
                .collect::<Vec<_>>()
        );
        assert!(
            p[0].top.1 >= 66 && p[0].ground == 64,
            "{:?} {}",
            p[0].top,
            p[0].ground
        );
    }

    #[test]
    fn the_cell_under_the_bots_feet_is_filled_last_of_its_layer() {
        let stone = state("stone", &[]);
        let me = [0.5, 64.0, 0.5];
        let rank = |c| place_rank(me, c, stone);
        assert!(rank((1, 64, 0)) < rank((0, 64, 0)) && rank((9, 64, 0)) < rank((0, 64, 0)));
        assert!(rank((0, 64, 0)) < rank((1, 65, 0)));
        // a carpet goes in the cell it stands in
        assert!(
            rank((9, 64, 0)) < place_rank(me, (1, 64, 0), state("torch", &[]))
                && place_rank(me, (1, 64, 0), state("torch", &[])) < rank((1, 65, 0))
        );
        assert!(
            place_rank(me, (0, 64, 0), state("short_grass", &[]))
                < place_rank(me, (1, 64, 0), state("short_grass", &[]))
        );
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
