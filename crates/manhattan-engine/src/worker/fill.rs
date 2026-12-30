//! `FILL_WATER` in open water: a pool, a lake, a piece of the sea.
//!
//! The bot dives down one column to just over the lowest open layer and puts blocks into every cell in reach, from the
//! bottom up and from its own column outward, then rises with the fill. Its own column stays open over its feet: that is
//! its way to air. At the surface it steps onto the fill and closes the hole it came out of. No pillar and no step is
//! built for it, so nothing is dug out again afterwards. Water under rock is `step_fill`'s work.

use super::jobs::HIT_REACH;
use super::*;
use crate::movement::is_open_for_body;

type Pos = (i32, i32, i32);

/// The side of the piece of a section filled from one column: its corners are in reach from the middle.
const TILE: i32 = 8;
/// Blocks sent that the server has not answered: more of them make a slow tick slower still.
const AHEAD: usize = 192;
/// How deep a bot gets with one breath, with some time at the bottom (without the long strides of the fast mode).
const ONE_BREATH: i32 = 26;
/// Blocks a tick.
const A_TICK: usize = 48;
/// Blocks kept back for cells the server refused.
const RESERVE: usize = 24;

/// What a section held when a job first came to it. A bot that takes it over sees the holes and the water left under the
/// fill, which look like any other cave by then.
#[derive(Default, Clone)]
pub(super) struct Before {
    cells: Vec<Pos>,
    top: HashMap<(i32, i32), i32>,
    pub(super) was: HashSet<Pos>,
    /// Those of them water only ran through (`runs`).
    pub(super) ran: HashSet<Pos>,
}

/// Water on its way down or out from a spring, no spring itself.
pub(super) fn runs(world: &World, c: Pos) -> bool {
    world.block_name(c.0, c.1, c.2) == Some("water") && !world.is_fluid_source(c.0, c.1, c.2)
}

/// Where water ran through and is gone with its spring: no hole anybody left. (Nine cells of a waterfall in a ravine, in reach
/// of nobody, failed their section after three tries. S1 End Portal)
pub(super) fn dried<'a>(world: &'a World, ran: &'a HashSet<Pos>) -> impl Iterator<Item = Pos> + 'a {
    ran.iter()
        .copied()
        .filter(|c| world.info(c.0, c.1, c.2).is_some_and(|b| b.is_air()))
}

/// By server, then by job and section.
type Sections = HashMap<u32, HashMap<(String, String), std::sync::Arc<Before>>>;

fn sections() -> &'static std::sync::Mutex<Sections> {
    static SECTIONS: std::sync::OnceLock<std::sync::Mutex<Sections>> = std::sync::OnceLock::new();
    SECTIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub(super) fn before(key: &(String, String)) -> Option<std::sync::Arc<Before>> {
    sections()
        .lock()
        .ok()?
        .get(&server_here())?
        .get(key)
        .cloned()
}

pub(super) fn remember(
    key: (String, String),
    sea: Option<&Sea>,
    was: &HashSet<Pos>,
    ran: &HashSet<Pos>,
) {
    let b = Before {
        cells: sea.map(|s| s.cells.clone()).unwrap_or_default(),
        top: sea.map(|s| s.top.clone()).unwrap_or_default(),
        was: was.clone(),
        ran: ran.clone(),
    };
    note_wanted(&key.0, b.cells.iter().chain(&b.was).copied());
    if let Ok(mut m) = sections().lock() {
        let m = m.entry(server_here()).or_default();
        // (jobs that were called off)
        if m.len() >= 1024 {
            m.retain(|k, _| k.0 == key.0);
        }
        m.insert(key, std::sync::Arc::new(b));
    }
}

/// What the bots of this Engine placed while filling. (A neighbour's fill passed for the shore: a bot on it was not let
/// down to a cell left under it, and stood there until it gave the section up. S1 Airport)
fn filled() -> &'static std::sync::Mutex<HashSet<(u32, Pos)>> {
    static FILLED: std::sync::OnceLock<std::sync::Mutex<HashSet<(u32, Pos)>>> =
        std::sync::OnceLock::new();
    FILLED.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

pub(super) fn note_filled(c: Pos) {
    if let Ok(mut f) = filled().lock() {
        // (a long life of jobs: it only costs a way through old fill)
        if f.len() >= 2_000_000 {
            f.clear();
        }
        f.insert((server_here(), c));
    }
}

pub(super) fn is_filled(c: Pos) -> bool {
    filled()
        .lock()
        .is_ok_and(|f| f.contains(&(server_here(), c)))
}

/// The corners of the sections this Engine's bots took on to dig.
fn dug_boxes() -> &'static std::sync::Mutex<HashSet<(u32, [i32; 6])>> {
    static DUG: std::sync::OnceLock<std::sync::Mutex<HashSet<(u32, [i32; 6])>>> =
        std::sync::OnceLock::new();
    DUG.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// A section is dug from now on: a bot that waits in a hole there puts nothing back.
pub(super) fn note_digging(boxes: &[Box3]) {
    if let Ok(mut d) = dug_boxes().lock() {
        d.extend(
            boxes
                .iter()
                .map(|b| (server_here(), [b.x, b.east, b.y, b.top, b.z, b.south])),
        );
    }
}

fn is_dug_area(c: Pos) -> bool {
    let here = server_here();
    dug_boxes().lock().is_ok_and(|d| {
        d.iter().filter(|(s, _)| *s == here).any(|(_, b)| {
            (b[0]..=b[1]).contains(&c.0)
                && (b[2]..=b[3]).contains(&c.1)
                && (b[4]..=b[5]).contains(&c.2)
        })
    })
}

/// Every cell the sections of a job are to fill, by job.
fn wanted() -> &'static std::sync::Mutex<HashMap<(u32, String), HashSet<Pos>>> {
    static WANTED: std::sync::OnceLock<std::sync::Mutex<HashMap<(u32, String), HashSet<Pos>>>> =
        std::sync::OnceLock::new();
    WANTED.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn note_wanted(job: &str, cells: impl Iterator<Item = Pos>) {
    if let Ok(mut w) = wanted().lock() {
        let key = (server_here(), job.to_owned());
        if w.keys().filter(|k| k.0 == key.0).count() >= 4 && !w.contains_key(&key) {
            w.retain(|k, _| k.0 != key.0);
        }
        w.entry(key).or_default().extend(cells);
    }
}

pub(super) fn is_wanted(job: &str, c: Pos) -> bool {
    wanted().lock().is_ok_and(|w| {
        w.get(&(server_here(), job.to_owned()))
            .is_some_and(|s| s.contains(&c))
    })
}

/// A cell of another section this one's bot dug open: from now on it is this section's to close, whoever has it.
pub(super) fn reopen(key: &(String, String), c: Pos, top: i32) {
    if let Some(b) = sections()
        .lock()
        .ok()
        .as_mut()
        .and_then(|m| m.get_mut(&server_here())?.get_mut(key))
    {
        let b = std::sync::Arc::make_mut(b);
        if !b.cells.contains(&c) {
            b.cells.push(c);
            b.top.entry((c.0, c.2)).or_insert(top);
            b.was.insert(c);
        }
    }
}

pub(super) fn forget(key: &(String, String)) {
    if let Some(m) = sections()
        .lock()
        .ok()
        .as_mut()
        .and_then(|m| m.get_mut(&server_here()))
    {
        m.remove(key);
    }
}

/// The surface over a cell that some bot of this Engine is filling.
fn filled_here(c: Pos) -> Option<i32> {
    let m = sections().lock().ok()?;
    m.get(&server_here())?
        .values()
        .filter_map(|b| {
            b.top
                .get(&(c.0, c.2))
                .filter(|t| c.1 <= **t)
                .filter(|_| b.cells.contains(&c))
                .copied()
        })
        .max()
}

/// The top of what was filled over a bot's head, in a fill that is no open water. (One that waited for work was buried in a
/// filled pool and stood there for good, and the server took no block for the two cells it was in: water case lava-03)
/// Also with the fill over its head dug open: it goes up through there. The walls are fill too, else it is the pit dug later.
fn fill_over(world: &World, feet: Pos) -> Option<i32> {
    let wall = |d: &(i32, i32)| {
        (0..2).any(|y| {
            is_filled((feet.0 + d.0, feet.1 + y, feet.2 + d.1))
                && world.is_solid(feet.0 + d.0, feet.1 + y, feet.2 + d.1)
        })
    };
    if ![(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(wall) || is_dug_area(feet) {
        return None;
    }
    // (what it stands in counts when it was fill: two under the surface nothing is left over its head, and it stopped there)
    (feet.1..=feet.1 + 32)
        .take_while(|&y| y < feet.1 + 2 || is_filled((feet.0, y, feet.2)))
        .filter(|&y| is_filled((feet.0, y, feet.2)))
        .last()
}

/// The open water of a section, as it was when the bot came to it.
pub(super) struct Sea {
    /// The cells to fill, bottom up.
    cells: Vec<Pos>,
    set: HashSet<Pos>,
    /// Per column with open water: its top cell.
    top: HashMap<(i32, i32), i32>,
    /// The piece being filled (its lowest corner), and the column the bot is in for it.
    tile: Option<(i32, i32)>,
    column: Option<(i32, i32)>,
    /// How often a cell was tried, and until when it is left alone.
    tries: HashMap<Pos, (u32, u64)>,
    /// Cells not filled as of the last tick, and when there were fewer than ever.
    left: usize,
    best: usize,
    since: u64,
    /// Where the bot stands with nothing under way, and since when.
    still: ([f64; 3], u64),
    /// The last tick the bot was at it: trips and fights are not time without headway.
    seen: u64,
    /// How often it came up for air since a cell was last filled.
    dives: u32,
    /// The column being dug open again, and the cell under the fill it goes down to.
    down: Option<((i32, i32), Pos)>,
    down_since: u64,
    /// The last act was a dig: the others in reach come first, with the tool in the hand.
    cutting: bool,
    /// What the last placement came to, for the log.
    said: String,
    /// Given up: the old way does the rest.
    over: bool,
    /// Taken up once more after the old way, for what that does not know (ice, holes).
    again: bool,
}

/// Water, a plant in it, a block that holds it, or its ice: no block a fill leaves.
fn wet(world: &World, c: Pos) -> bool {
    world.is_water(c.0, c.1, c.2)
        || world.block_name(c.0, c.1, c.2) == Some("ice")
        || world
            .get_block(c.0, c.1, c.2)
            .is_some_and(|s| registry::state_values(s).contains(&("waterlogged", "true")))
}

/// Whether there is water under the open sky in the area, as far as it is loaded. Every fourth column will do.
pub(super) fn open_water(world: &World, area: &[Box3]) -> bool {
    area.iter().any(|b| {
        (b.x..=b.east).step_by(4).any(|x| {
            (b.z..=b.south).step_by(4).any(|z| {
                let top = (b.y..=b.top + 40)
                    .rev()
                    .find(|&y| world.is_solid(x, y, z) || wet(world, (x, y, z)));
                top.is_some_and(|y| wet(world, (x, y, z)))
            })
        })
    })
}

/// The surface of the open water in these boxes and up to a section round them: water up to there is the sea, whatever
/// hangs over it, and none of a cave.
pub(super) fn level(world: &World, boxes: &[Box3]) -> Option<i32> {
    let mut best = None;
    for b in boxes {
        for x in (b.x - 16..=b.east + 16).step_by(2) {
            for z in (b.z - 16..=b.south + 16).step_by(2) {
                let top = (b.y..=b.top + 40)
                    .rev()
                    .find(|&y| world.is_solid(x, y, z) || wet(world, (x, y, z)));
                if let Some(y) = top.filter(|&y| wet(world, (x, y, z))) {
                    best = best.max(Some(y));
                }
            }
        }
    }
    best
}

/// Blocks on all four sides of the body.
fn walled_in(world: &World, feet: Pos) -> bool {
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .iter()
        .all(|d| (0..2).all(|y| world.is_solid(feet.0 + d.0, feet.1 + y, feet.2 + d.1)))
}

/// In the last cell of its way up out of the fill, one deep: it stood there, and that one cell stayed open.
fn in_hole(world: &World, feet: Pos) -> bool {
    is_filled(feet)
        && [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .iter()
            .all(|d| world.is_solid(feet.0 + d.0, feet.1, feet.2 + d.1))
}

fn full(world: &World, c: Pos) -> bool {
    world.is_solid(c.0, c.1, c.2) && !wet(world, c)
}

/// A fence, bars or stairs that hold water: under water a bot digs at them for longer than it has air. The fill goes up
/// round them, and at the end a dry shaft goes down to each.
fn hard(world: &World, c: Pos) -> bool {
    !full(world, c)
        && in_the_way(world, c)
        && !matches!(world.block_name(c.0, c.1, c.2), Some("ice" | "kelp" | "kelp_plant" | "sea_pickle"))
        // (gone in a second or two under water too: three bots each dug at a dry way down to one glow lichen until their time
        // was up, and the section failed. S1 End Portal)
        && !matches!(world.block_name(c.0, c.1, c.2), Some("glow_lichen" | "sculk_vein" | "resin_clump" | "hanging_roots" | "small_dripleaf" | "big_dripleaf" | "big_dripleaf_stem" | "mangrove_propagule"))
        && !world.block_name(c.0, c.1, c.2).is_some_and(|n| n.contains("coral"))
}

/// How long the way down through these cells of a column takes. A fence under water takes a whole breath: the bot went up
/// for air each time before it was through, and began again.
fn way_cost(world: &World, col: (i32, i32), ys: &[i32]) -> usize {
    ys.iter()
        .map(|&y| {
            if hard(world, (col.0, y, col.1)) {
                20
            } else {
                1
            }
        })
        .sum()
}

/// What the bot would stand on or in at the bottom of the way: no path ends on top of a fence.
fn foot(low: i32, deep: i32) -> Vec<i32> {
    (low..low + deep).collect()
}

/// The server puts no block in its place: it is broken first and leaves water.
fn in_the_way(world: &World, c: Pos) -> bool {
    world.info(c.0, c.1, c.2).is_some_and(|b| {
        !b.is_air()
            && !matches!(
                b.name,
                "water" | "seagrass" | "tall_seagrass" | "bubble_column"
            )
    })
}

impl Sea {
    /// The columns of the boxes with the sky over their water, down to the first ground.
    pub(super) fn look(world: &World, boxes: &[Box3], tick: u64, before: Option<&Before>) -> Self {
        let (mut cells, mut top) = (Vec::new(), HashMap::new());
        let level = level(world, boxes);
        for b in boxes {
            for x in b.x..=b.east {
                for z in b.z..=b.south {
                    let Some(y0) = (b.y..=b.top).rev().find(|&y| wet(world, (x, y, z))) else {
                        continue;
                    };
                    // (water goes on over the box where only part of its depth is asked for)
                    let mut up = y0;
                    while up < y0 + 64 && wet(world, (x, up + 1, z)) {
                        up += 1;
                    }
                    // (under a cliff that hangs over the sea a bot swims and stands like anywhere else)
                    let sky = if level.is_some_and(|l| up >= l) {
                        3
                    } else {
                        40
                    };
                    // (one block in the surface itself is a step some bot put there on its way: the 26 cells under one were
                    // taken for a cave and left)
                    let (from, sky) = if level == Some(up + 1) && world.is_solid(x, up + 1, z) {
                        (up + 2, 4)
                    } else {
                        (up + 1, sky)
                    };
                    if (from..up + sky).any(|y| {
                        world.is_solid(x, y, z) && world.block_name(x, y, z) != Some("lily_pad")
                    }) {
                        continue;
                    }
                    let mut y = y0;
                    while y >= b.y && wet(world, (x, y, z)) && !world.is_protected(x, y, z) {
                        cells.push((x, y, z));
                        y -= 1;
                    }
                    if y < y0 {
                        top.insert((x, z), up);
                    }
                }
            }
        }
        if let Some(b) = before {
            cells.extend(
                b.cells
                    .iter()
                    .filter(|c| !world.is_protected(c.0, c.1, c.2)),
            );
            for (c, y) in &b.top {
                let t = top.entry(*c).or_insert(*y);
                *t = (*t).max(*y);
            }
        }
        cells.sort_by_key(|c| (c.1, c.0, c.2));
        cells.dedup();
        let left = cells.len();
        Self {
            set: cells.iter().copied().collect(),
            cells,
            top,
            tile: None,
            column: None,
            tries: HashMap::new(),
            left,
            best: left + 1,
            since: tick,
            still: ([f64::MAX; 3], tick),
            seen: tick,
            dives: 0,
            down: None,
            down_since: 0,
            cutting: false,
            said: String::new(),
            over: left == 0,
            again: false,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// One more cell to fill: dug open on the way through a neighbour's fill.
    pub(super) fn also(&mut self, c: Pos, top: i32) {
        if self.set.insert(c) {
            let at = self
                .cells
                .partition_point(|o| (o.1, o.0, o.2) < (c.1, c.0, c.2));
            self.cells.insert(at, c);
            self.top.entry((c.0, c.2)).or_insert(top);
            // (one more open is no step back)
            self.best = self.best.saturating_add(1);
        }
    }

    /// Cells that are still no block, once the old way finds no fluid any more.
    pub(super) fn missing(&self, world: &World) -> usize {
        self.cells.iter().filter(|c| !full(world, **c)).count()
    }

    /// Those of them that hold water; the others are holes of air.
    pub(super) fn wet(&self, world: &World) -> usize {
        self.cells.iter().filter(|c| wet(world, **c)).count()
    }

    /// From the start with those, once. False: it has been.
    pub(super) fn once_more(&mut self, now: u64) -> bool {
        if std::mem::replace(&mut self.again, true) {
            return false;
        }
        self.still.1 = now;
        self.dives = 0;
        (
            self.over,
            self.since,
            self.best,
            self.down,
            self.tile,
            self.column,
        ) = (false, now, usize::MAX, None, None, None);
        self.tries.clear();
        true
    }

    pub(super) fn cells(&self) -> &[Pos] {
        &self.cells
    }

    pub(super) fn has(&self, c: Pos) -> bool {
        self.set.contains(&c)
    }

    /// Under the ground of a piece of open water: a cave there stays as it is.
    pub(super) fn covers(&self, c: Pos) -> bool {
        self.top.contains_key(&(c.0, c.2)) && !self.set.contains(&c)
    }

    fn tile_of(c: Pos) -> (i32, i32) {
        (c.0.div_euclid(TILE), c.2.div_euclid(TILE))
    }

    /// The lowest cell of the open water that `c` is in.
    fn bottom(&self, world: &World, mut c: Pos) -> Pos {
        loop {
            let under = (c.0, c.1 - 1, c.2);
            if !self.set.contains(&under) || !wet(world, under) || hard(world, under) {
                return c;
            }
            c = under;
        }
    }

    fn waits(&self, c: &Pos, now: u64) -> bool {
        self.tries.get(c).is_some_and(|t| t.1 > now)
    }
}

/// The neighbour of `c` to click, the nearest in reach of the eye.
fn support(world: &World, eye: [f64; 3], c: Pos) -> Option<((i32, i32, i32), Direction)> {
    [
        ((c.0, c.1 - 1, c.2), Direction::Up),
        ((c.0 - 1, c.1, c.2), Direction::East),
        ((c.0 + 1, c.1, c.2), Direction::West),
        ((c.0, c.1, c.2 - 1), Direction::South),
        ((c.0, c.1, c.2 + 1), Direction::North),
        ((c.0, c.1 + 1, c.2), Direction::Down),
    ]
    .into_iter()
    .filter(|(s, _)| {
        world.is_solid(s.0, s.1, s.2)
            && !world
                .info(s.0, s.1, s.2)
                .is_some_and(|b| opens_on_click(b.name))
    })
    .map(|s| {
        (
            dist_to_block(eye[0], eye[1], eye[2], s.0.0, s.0.1, s.0.2),
            s,
        )
    })
    .filter(|s| s.0 <= dig_reach())
    .min_by(|a, b| a.0.total_cmp(&b.0))
    .map(|s| s.1)
}

/// No water of the job under it that is still to be filled: over that no roof is built, there is no way down to it any more.
fn ripe(world: &World, set: &HashSet<Pos>, c: Pos) -> bool {
    let under = (c.0, c.1 - 1, c.2);
    !(wet(world, under) && set.contains(&under) && !hard(world, under))
}

/// A block can go into `c` now: there is one beside it to put it against, and it shuts nothing in.
fn works(world: &World, set: &HashSet<Pos>, c: Pos) -> bool {
    !full(world, c) && ripe(world, set, c) && world.find_place_support(c.0, c.1, c.2).is_some()
}

/// A click on it does something else than put the block there.
fn opens_on_click(name: &str) -> bool {
    name.ends_with("chest")
        || name.ends_with("shulker_box")
        || name.ends_with("_door")
        || name.ends_with("trapdoor")
        || name.ends_with("_gate")
        || matches!(name, "barrel" | "furnace" | "crafting_table")
}

/// How long without headway until a bot looks somewhere else, and how often from then on: 8 and 4 s, and over deep water the way
/// down and up again (4.5 ticks a block each) and a breath on top.
fn patience(depth: i32) -> (u64, u64) {
    let dive = u64::try_from(depth - 8).unwrap_or(0) * 12;
    (160 + dive, 80 + dive)
}

/// How long the sea goes on without a cell less, and how long when only holes of air are left: a minute and half of one, over
/// deep water three dives and two. (Two dives into water 30 deep took the minute, and 1,862 cells were left to the slow way: sea-01)
fn time_for(depth: i32) -> (u64, u64) {
    let (first, every) = patience(depth);
    (
        (3 * (first + every)).max(1200),
        (2 * (first + every)).max(600),
    )
}

/// How deep a cell is under the top of its water.
fn under_top(top: &HashMap<(i32, i32), i32>, c: &Pos) -> i32 {
    top.get(&(c.0, c.2)).map_or(0, |t| t - c.1)
}

impl WorkerState {
    /// One tick of filling open water. False: there is none left here, or it is not to be filled this way.
    pub(super) async fn step_sea(
        &mut self,
        tx: &mut WireWriter,
        boxes: &[Box3],
        block: Option<&str>,
    ) -> Result<bool> {
        let now = self.tick_num;
        let mut sea = match self.job_sea().take() {
            Some(s) => s,
            None => Box::new(Sea::look(&self.world, boxes, now, None)),
        };
        if now > sea.seen + 5 {
            let away = now - sea.seen;
            if away < 300 && self.stepper.in_water && self.trip.is_none() {
                sea.dives += 1;
            }
            sea.since += away;
            sea.still.1 += away;
            sea.down_since += away;
        }
        sea.seen = now;
        if sea.over
            && sea.cells.iter().any(|c| hard(&self.world, *c))
            && self.active_lease.is_some()
        {
            // (the old way knows only fluid: for it those are done)
            let n = sea.cells.iter().filter(|c| hard(&self.world, **c)).count();
            *self.job_sea() = Some(sea);
            self.finish_sea(tx, format!("{n} block(s) that hold water left"))
                .await?;
            return Ok(true);
        }
        let r = if sea.over {
            Ok(false)
        } else {
            self.fill_sea(tx, &mut sea, block).await
        };
        if self.active_lease.is_some() {
            *self.job_sea() = Some(sea);
        }
        r
    }

    async fn fill_sea(
        &mut self,
        tx: &mut WireWriter,
        sea: &mut Sea,
        block: Option<&str>,
    ) -> Result<bool> {
        let now = self.tick_num;
        let open: Vec<Pos> = sea
            .cells
            .iter()
            .copied()
            .filter(|c| !full(&self.world, *c))
            .collect();
        sea.left = open.len();
        if sea.left < sea.best {
            sea.best = sea.left;
            sea.since = now;
            sea.dives = 0;
        }
        self.sea_left(open.len());
        if open.is_empty() {
            // (all of it is there as the bot sees it: wait for the server's word)
            return Ok(!self.pending_places.is_empty());
        }
        let (me, at) = (self.pose.xyz, sea.still.0);
        let acts = self.pending_break.is_some()
            || !self.pending_places.is_empty()
            || now <= self.last_dig_tick.max(self.last_place_tick) + 5;
        if acts || (0..3).any(|k| (me[k] - at[k]).abs() > 1.5) {
            sea.still = (me, now);
        }
        // (it stood for the whole minute where there was no way to the last cells: 22 % of the S1 Airport's fill)
        let deepest = open
            .iter()
            .map(|c| under_top(&sea.top, c))
            .max()
            .unwrap_or(0);
        let (long, short) = time_for(deepest);
        let idle =
            now > sea.still.1.max(sea.since) + 300 && !open.iter().any(|c| hard(&self.world, *c));
        let air = now > sea.since + short && !open.iter().any(|c| wet(&self.world, *c));
        // (too deep for one breath: seven bots went half the way down a waterfall 40 high and up again, for a minute or two
        // each. The old way builds a dry one: S1 Airport)
        let deep = sea.dives >= 3
            && sea.down.is_none()
            && self.stepper.in_water
            && open.iter().all(|c| under_top(&sea.top, c) > ONE_BREATH);
        if idle || air || deep || now > sea.since + long {
            crate::ledger::emit(
                json!({"event":"sea_over","worker":self.name,"why":if deep { "deep" } else if idle { "idle" } else { "time" },"left":open.len(),"cells":open.iter().take(5).collect::<Vec<_>>(),"pos":self.pose.xyz}),
            );
            sea.over = true;
            return Ok(false);
        }
        self.stepper.swim_up = false;
        if sea
            .down
            .is_some_and(|d| full(&self.world, d.1) && !wet(&self.world, d.1))
        {
            sea.down = None;
        }
        let have = match block {
            Some(b) => self.inv.find_exact_placeable_block(b).is_some(),
            None => self.inv.has_placeable_block(None),
        };
        if !have {
            return self.out_of_blocks(tx, block, open.len()).await;
        }
        let me = self.pose.xyz;
        let feet = self.pose.block_pos();
        let mut ready: Vec<Pos> = open
            .iter()
            .copied()
            .filter(|c| !sea.waits(c, now))
            .collect();
        // the last blocks are for the cells the server refused: over them it is shut once the bot is gone
        if let Some(b) = block {
            let few =
                self.inv
                    .count_kind(b.strip_prefix("minecraft:").unwrap_or(b)) as usize;
            if few <= RESERVE && open.len() > few {
                ready.retain(|c| self.buried(sea, c));
                if ready.is_empty() {
                    return self.out_of_blocks(tx, block, open.len()).await;
                }
            }
        }
        if ready.is_empty() {
            return Ok(true);
        }
        // a shaft that is begun is dug, used and only then filled again
        if let Some((col, cell)) = sea.down {
            if now % 40 == 0 && now > sea.down_since + 60 {
                crate::ledger::emit(
                    json!({"event":"sea_down","worker":self.name,"cell":cell,"is":self.world.block_name(cell.0, cell.1, cell.2),"column":col,"since":sea.down_since,"tick":now,
                    "pos":me,"path":self.stepper.waypoints.iter().take(4).collect::<Vec<_>>(),"said":sea.said,"try":sea.tries.get(&cell),"mob":self.mob_in_cell(cell),
                    "at_column":(-1..=3).map(|y| self.world.block_name(col.0, cell.1 + y, col.1)).collect::<Vec<_>>(),
                    "round":(-1..=2).map(|y| [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)].map(|d| self.world.block_name(feet.0 + d.0, feet.1 + y, feet.2 + d.1))).collect::<Vec<_>>()}),
                );
            }
            if now > sea.down_since + 600 {
                let t = sea.tries.entry(cell).or_insert((0, 0));
                *t = (t.0 + 1, now + 600);
                // (its whole piece is put off: the lowest cell of it was the same one again, and the bot did nothing else.
                // What is hard is not: with that out of the way there is a way down)
                for c in ready
                    .iter()
                    .filter(|c| Sea::tile_of(**c) == Sea::tile_of(cell) && !hard(&self.world, **c))
                {
                    let t = sea.tries.entry(*c).or_insert((0, 0));
                    *t = (t.0, t.1.max(now + 300));
                }
                sea.tile = None;
                sea.down = None;
            } else if wet(&self.world, (cell.0, cell.1 - 1, cell.2))
                && sea.set.contains(&(cell.0, cell.1 - 1, cell.2))
                && !hard(&self.world, (cell.0, cell.1 - 1, cell.2))
            {
                // (more water under it: that first)
                sea.down = Some((col, (cell.0, cell.1 - 1, cell.2)));
            } else if self.open_way(tx, sea, cell).await? {
                if self.hit_near(tx, cell).await? {
                    // (first what swims in it)
                } else if (feet.0, feet.2) == (cell.0, cell.2) && feet.1 <= cell.1 + 1 {
                    // (it stands in the cell itself: filled from above, under its feet)
                    self.climb(tx).await?;
                } else {
                    self.fill_in_reach(tx, sea, &[cell], block).await?;
                }
            }
            return Ok(true);
        }
        // what is hard to dig under water comes last
        let last = ready.iter().all(|c| hard(&self.world, *c));
        if !last {
            ready.retain(|c| !hard(&self.world, *c));
        }
        // in a dry shaft it goes up as on any pillar
        let shaft = (feet.0, feet.1, feet.2);
        if sea.down.is_none()
            && !last
            && !self.stepper.in_water
            && sea.set.contains(&shaft)
            && !full(&self.world, shaft)
            && !wet(&self.world, shaft)
            && full(&self.world, (feet.0, feet.1 - 1, feet.2))
        {
            self.stepper.clear_path();
            // (filled over while the bot was off the server: no room to jump, and it stood there until it gave the section up)
            let roof = (feet.0, feet.1 + 2, feet.2);
            if self.world.is_solid(roof.0, roof.1, roof.2) && sea.set.contains(&roof) {
                if now % 20 == 0 {
                    crate::ledger::emit(
                        json!({"event":"sea_roof","worker":self.name,"roof":roof,"is":self.world.block_name(roof.0, roof.1, roof.2),"pos":me}),
                    );
                }
                self.dig_up(tx, roof).await?;
                return Ok(true);
            }
            self.try_place_block_opts(tx, shaft, block, block.is_some())
                .await?;
            self.world.own_placed.remove(&shaft);
            return Ok(true);
        }
        // the piece at hand until it is full, then the nearest
        if !sea
            .tile
            .is_some_and(|t| ready.iter().any(|c| Sea::tile_of(*c) == t))
        {
            let d = |c: &Pos| {
                (f64::from(c.0) + 0.5 - me[0]).powi(2) + (f64::from(c.2) + 0.5 - me[2]).powi(2)
            };
            sea.tile = ready
                .iter()
                .min_by(|a, b| d(a).total_cmp(&d(b)))
                .map(|c| Sea::tile_of(*c));
            sea.column = None;
        }
        let mut tile = sea.tile.unwrap();
        // no headway for 8 s: somewhere else first
        // (over deep water after the time a dive takes: on its way down through 30 of water a bot was sent to the other half of
        // its section every 4 s, turned round at the same depth each time, and got nothing done in 5 minutes)
        let depth = ready
            .iter()
            .filter(|c| Sea::tile_of(**c) == tile)
            .map(|c| under_top(&sea.top, c))
            .max()
            .unwrap_or(0);
        let (first, every) = patience(depth);
        // (the time is for the way down: one that hangs in its place goes on as over shallow water)
        let hangs = now > sea.since + 160 && now > sea.still.1 + 80 && (now - sea.since) % 80 == 0;
        if hangs || now > sea.since + first && (now - sea.since) % every == 0 {
            // (only when there is one: with the last piece put off, nothing at all was done any more)
            if let Some(other) = ready.iter().map(|c| Sea::tile_of(*c)).find(|t| *t != tile) {
                for c in ready.iter().filter(|c| Sea::tile_of(**c) == tile) {
                    let t = sea.tries.entry(*c).or_insert((0, 0));
                    *t = (t.0, now + 2 * every);
                }
                tile = other;
                sea.tile = Some(tile);
            }
            sea.column = None;
        }
        let here: Vec<Pos> = ready
            .iter()
            .copied()
            .filter(|c| Sea::tile_of(*c) == tile)
            .collect();

        let placed = self.fill_in_reach(tx, sea, &ready, block).await?;

        // where to be next: over the lowest open cell of the piece
        let Some(mut low) = here
            .iter()
            .copied()
            .filter(|c| !full(&self.world, *c))
            .min_by_key(|c| if last { -c.1 } else { c.1 })
        else {
            return Ok(true);
        };
        // (to the bottom of its water, also when the cells down there are put off: in a last narrow column the bot aimed at
        // the cell under the surface, for which there is no diving, and stood beside it for good)
        if !last {
            low = sea.bottom(&self.world, low);
            // (where the area ends over deeper water nothing holds a block down there yet: from the side, where there is
            // rock or fill. The bot waited over the middle of it until it was out of air)
            // (nor a cell beside rock with open water under it: nothing is put there, and bots hung over one such for ten minutes,
            // with fifteen waiting for their section. S1 Airport: a cave that goes on under the box)
            let can = |c: &Pos| works(&self.world, &sea.set, *c);
            if !can(&low) {
                match here.iter().copied().filter(can).min_by_key(|c| c.1) {
                    Some(c) => low = c,
                    None => {
                        if let Some(c) = ready.iter().filter(|c| can(c)).min_by_key(|c| c.1) {
                            sea.tile = Some(Sea::tile_of(*c));
                            sea.column = None;
                            return Ok(true);
                        }
                        if now > sea.since + 60
                            && self.pending_places.is_empty()
                            && !open.iter().any(|c| can(c) || hard(&self.world, *c))
                        {
                            crate::ledger::emit(
                                json!({"event":"sea_over","worker":self.name,"why":"no hold","left":open.len(),"cells":open.iter().take(5).collect::<Vec<_>>(),"pos":me}),
                            );
                            sea.over = true;
                            return Ok(false);
                        }
                    }
                }
            }
        }
        let to = self.over(sea, tile, low);
        if now % 40 == 0 && now > sea.since + 30 {
            crate::ledger::emit(
                json!({"event":"sea_waits","worker":self.name,"left":open.len(),"ready":ready.len(),"low":low,"is":self.world.block_name(low.0, low.1, low.2),
                "to":to,"column":sea.column,"tile":tile,"pos":me,"placed":placed,"pending":self.pending_places.len(),"path":self.stepper.waypoints.iter().take(4).collect::<Vec<_>>(),
                "try":sea.tries.get(&low),"said":sea.said,"support":support(&self.world, [me[0], me[1] + 1.62, me[2]], low).map(|s| s.0),"below":self.world.block_name(low.0, low.1 - 1, low.2),"air":self.air_supply,"to_air":self.to_air,"surfacing":self.surfacing,
                "near":self.entities.by_id.values().filter(|e| (e.xyz[0] - f64::from(low.0) - 0.5).abs() < 1.5 && (e.xyz[2] - f64::from(low.2) - 0.5).abs() < 1.5 && (e.xyz[1] - f64::from(low.1)).abs() < 8.0).map(|e| (e.name, e.xyz)).collect::<Vec<_>>(),
                "round":(-1..=2).map(|y| [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)].map(|d| self.world.block_name(feet.0 + d.0, feet.1 + y, feet.2 + d.1))).collect::<Vec<_>>()}),
            );
        }
        let Some(to) = to else {
            if self.buried(sea, &low) || self.iced(sea, &low) || in_the_way(&self.world, low) {
                sea.down_since = now;
                self.open_way(tx, sea, low).await?;
                return Ok(true);
            }
            // only the hole the bot is in (or was) is left: onto the fill beside it
            if !placed && !self.stepper.has_path() {
                if let Some(c) = self.beside(low) {
                    if feet != c {
                        self.go_to(tx, c).await?;
                    } else {
                        let t = sea.tries.entry(low).or_insert((0, 0));
                        *t = (t.0 + 1, now + 10);
                    }
                } else {
                    let t = sea.tries.entry(low).or_insert((0, 0));
                    *t = (t.0 + 1, now + 40);
                }
            }
            return Ok(true);
        };
        if feet != to
            || (me[0] - f64::from(to.0) - 0.5).abs() > 0.05
            || (me[2] - f64::from(to.2) - 0.5).abs() > 0.05
            || me[1] - f64::from(to.1) > 0.3
        {
            self.go_to(tx, to).await?;
        }
        Ok(true)
    }

    /// Where to be to fill `low` and what is round it; None when that is in the bot's own way.
    fn over(&self, sea: &mut Sea, tile: (i32, i32), low: Pos) -> Option<Pos> {
        // the column's water must be open from over the cell up to the air
        let up = |x: i32, z: i32| -> Option<i32> {
            let top = *sea.top.get(&(x, z))?;
            (low.1 + 1..=top + 2)
                .all(|y| is_open_for_body(&self.world, x, y, z))
                .then_some(top)
        };
        let mid = (
            f64::from(tile.0 * TILE) + f64::from(TILE) / 2.0,
            f64::from(tile.1 * TILE) + f64::from(TILE) / 2.0,
        );
        let off = |x: i32, z: i32| (f64::from(x) + 0.5 - mid.0).hypot(f64::from(z) + 0.5 - mid.1);
        let flat = |x: i32, z: i32| f64::from(x - low.0).hypot(f64::from(z - low.2));
        let keep = sea
            .column
            .filter(|c| flat(c.0, c.1) <= 4.6 && up(c.0, c.1).is_some());
        let col = keep.or_else(|| {
            sea.top
                .keys()
                .copied()
                .filter(|c| {
                    Sea::tile_of((c.0, 0, c.1)) == tile
                        && flat(c.0, c.1) <= 4.6
                        && up(c.0, c.1).is_some()
                })
                .min_by(|a, b| off(a.0, a.1).total_cmp(&off(b.0, b.1)).then(a.cmp(b)))
        })?;
        sea.column = Some(col);
        let top = up(col.0, col.1)?;
        let (x, z) = col;
        // as high as the cell is still in reach: a tick saved for every block risen
        let rise = if flat(x, z) <= 1.5 { 3 } else { 2 };
        let y = (low.1 + rise).min(if full(&self.world, (x, top, z)) {
            top + 1
        } else {
            top
        });
        if y <= low.1 + 1 && (x, z) == (low.0, low.2) {
            // at the surface, in the hole that is left
            sea.column = None;
            return None;
        }
        Some((x, y, z))
    }

    /// Left under what is filled already: no way for the bot down to it.
    fn buried(&self, sea: &Sea, c: &Pos) -> bool {
        let top = sea.top.get(&(c.0, c.2)).copied().unwrap_or(c.1 + 1);
        (c.1 + 1..=top).any(|y| full(&self.world, (c.0, y, c.2)))
    }

    /// Under ice nobody has opened: no way down either.
    fn iced(&self, sea: &Sea, c: &Pos) -> bool {
        let top = sea.top.get(&(c.0, c.2)).copied().unwrap_or(c.1 + 1);
        (c.1 + 1..=top).any(|y| self.world.block_name(c.0, y, c.2) == Some("ice"))
    }

    /// Down through the fill (or the ice) to a cell left under it. What is dug open is filled again with the rest.
    /// True: the bot is at the bottom, the cell in reach.
    async fn open_way(&mut self, tx: &mut WireWriter, sea: &mut Sea, low: Pos) -> Result<bool> {
        let now = self.tick_num;
        // (a mob in the cell is hit from right beside it)
        let (deep, wide) = if self.mob_in_cell(low).is_some() {
            (1, 1)
        } else {
            (2, 2)
        };
        let shut = |x: i32, z: i32, top: i32| {
            (low.1 + deep..=top)
                .filter(|&y| !is_open_for_body(&self.world, x, y, z))
                .collect::<Vec<_>>()
        };
        let col = sea
            .down
            .map(|d| d.0)
            .filter(|c| sea.top.contains_key(c))
            .or_else(|| {
                sea.top
                    .iter()
                    .filter(|(c, _)| (c.0 - low.0).abs().max((c.1 - low.2).abs()) <= wide)
                    .map(|(c, top)| (c, shut(c.0, c.1, *top)))
                    .filter(|(c, ys)| {
                        ys.iter().all(|&y| {
                            sea.set.contains(&(c.0, y, c.1)) && !self.world.is_kept(c.0, y, c.1)
                        })
                    })
                    .min_by_key(|(c, ys)| {
                        (
                            way_cost(&self.world, **c, ys)
                                + way_cost(&self.world, **c, &foot(low.1, deep)),
                            **c == (low.0, low.2),
                            (c.0 - low.0).abs() + (c.1 - low.2).abs(),
                            c.0,
                            c.1,
                        )
                    })
                    .map(|(c, _)| *c)
            });
        let Some(col) = col else {
            let t = sea.tries.entry(low).or_insert((0, 0));
            *t = (t.0 + 1, now + 100);
            return Ok(false);
        };
        sea.down = Some((col, low));
        sea.column = Some(col);
        let top = sea.top[&col];
        let next = shut(col.0, col.1, top).into_iter().max();
        let feet = self.pose.block_pos();
        let stand = next.map_or_else(
            || {
                (low.1 + 1..=top + 1)
                    .find(|&y| {
                        self.world.is_solid(col.0, y - 1, col.1)
                            && !self.world.is_solid(col.0, y, col.1)
                    })
                    .unwrap_or(low.1 + deep)
            },
            |y| y + 1,
        );
        if (feet.0, feet.2) != col || self.pose.xyz[1] > f64::from(stand) + 1.2 {
            self.go_to(tx, (col.0, stand, col.1)).await?;
            return Ok(false);
        }
        if let Some(y) = next {
            self.cut(tx, sea, (col.0, y, col.1)).await?;
        }
        Ok(next.is_none())
    }

    /// Digs a block of the fill's own cells, wet or not.
    async fn cut(&mut self, tx: &mut WireWriter, sea: &mut Sea, c: Pos) -> Result<bool> {
        let old = self.wade.replace(c);
        let path = std::mem::take(&mut self.stepper.waypoints);
        let r = self.drive_break(tx, c).await;
        self.stepper.waypoints = path;
        self.wade = old;
        let r = r?;
        sea.cutting = true;
        if matches!(r, DigResult::Breaking | DigResult::Done) {
            return Ok(true);
        }
        let t = sea.tries.entry(c).or_insert((0, 0));
        *t = (t.0 + 1, self.tick_num + 40);
        crate::ledger::emit(
            json!({"event":"sea_cut","worker":self.name,"cell":c,"is":self.world.block_name(c.0, c.1, c.2),"said":format!("{r:?}"),"pos":self.pose.xyz}),
        );
        Ok(false)
    }

    /// A place on dry ground from which `c` is in reach.
    fn beside(&self, c: Pos) -> Option<Pos> {
        let me = self.pose.xyz;
        let mut out: Vec<(f64, Pos)> = Vec::new();
        for dx in -2i32..=2 {
            for dz in -2i32..=2 {
                for dy in 0..=3 {
                    let p = (c.0 + dx, c.1 + dy, c.2 + dz);
                    if (dx, dz) != (0, 0)
                        && self.world.is_solid(p.0, p.1 - 1, p.2)
                        && is_standable(&self.world, p.0, p.1, p.2)
                        && !self.cell_taken(p)
                    {
                        out.push((
                            (f64::from(p.0) + 0.5 - me[0]).hypot(f64::from(p.2) + 0.5 - me[2])
                                + f64::from(dy),
                            p,
                        ));
                    }
                }
            }
        }
        out.into_iter()
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|p| p.1)
    }

    /// Straight there where only water and air are in between, else by a path.
    async fn go_to(&mut self, tx: &mut WireWriter, to: Pos) -> Result<()> {
        let feet = self.pose.block_pos();
        if (feet.0, feet.2) == (to.0, to.2)
            || (feet.0 - to.0).abs().max((feet.2 - to.2).abs()) <= 1 && to.1 >= feet.1
        {
            // up or down its own column, or out of it onto the fill beside
            let mut way = Vec::new();
            let mut y = feet.1;
            while y != to.1 {
                y += (to.1 - y).signum();
                way.push((feet.0, y, feet.2));
            }
            way.push(to);
            // (up only as far as there is water to swim in: a dry hole is climbed on blocks)
            // (and not from the top of a jump, where it looks one block higher than it stands)
            let swims = (self.stepper.on_ground
                || self.world.is_water(feet.0, feet.1 - 1, feet.2)
                || to.1 <= feet.1)
                && (feet.1..to.1 - 1).all(|y| self.world.is_water(feet.0, y, feet.2));
            if swims
                && way
                    .iter()
                    .all(|c| is_open_for_body(&self.world, c.0, c.1, c.2))
            {
                self.stepper.set_path(way);
                self.path_target = None;
                return Ok(());
            }
        }
        if self.stepper.has_path() && self.path_target == Some(to) {
            return Ok(());
        }
        // along the surface to the column, then down it
        let top = (to.1..to.1 + 70)
            .find(|&y| !self.world.is_water(to.0, y + 1, to.2))
            .unwrap_or(to.1);
        let start = nearest_standable(&self.world, self.grounded_block_pos());
        let goal = (to.0, top, to.2);
        if self.tick_num < self.repath_cooldown_until && self.path_target == Some(to) {
            return Ok(());
        }
        self.repath_cooldown_until = self.tick_num + 10;
        let path = movement::find_path(
            &self.world,
            start,
            |x, y, z| (x, z) == (goal.0, goal.2) && (y - goal.1).abs() <= 1,
            |x, y, z| ((x - goal.0).abs() + (z - goal.2).abs()) * 10 + (y - goal.1).abs() * 5,
            path_budget(start, goal, TRAVEL_NODES),
        );
        if let Some(mut p) = path {
            let end = p.last().copied().unwrap_or(start);
            if (end.0, end.2) == (to.0, to.2) {
                p.extend((to.1..end.1).rev().map(|y| (to.0, y, to.2)));
            }
            if (end.0, end.2) == (to.0, to.2) && !p.is_empty() {
                self.stepper.set_path(p);
                self.path_target = Some(to);
                return Ok(());
            }
        }
        if self.break_out(tx).await? {
            return Ok(());
        }
        // no way there on foot: as on every other way to a section (never from the fill itself: that way digs)
        if self.in_sea(feet) {
            // (climbing fills the hole it is in; over the surface there is none: with no way to the place it stood on a pillar
            // 370 blocks high in the end)
            let level = self.active_lease.as_ref().and_then(|l| l.job.level);
            if level.is_some_and(|l| feet.1 > l + 1) {
                return Ok(());
            }
            return self.climb(tx).await;
        }
        self.step_travel(tx, goal).await
    }

    /// In the section being filled, or on what is filled of it.
    fn in_sea(&self, c: Pos) -> bool {
        self.active_lease.as_ref().is_some_and(|l| {
            l.boxes.iter().any(|b| {
                (b.x..=b.east).contains(&c.0) && (b.z..=b.south).contains(&c.2) && c.1 >= b.y
            })
        })
    }

    /// Out of the water it is in: up its column, and onto the fill beside. False: it is out, or shut in.
    fn rise(&mut self) -> bool {
        let feet = self.pose.block_pos();
        // (in whichever water it is: on the way it may be in a neighbour's section. The top of a hole may hold only air)
        let wet_at = |y: i32| self.world.is_water(feet.0, y, feet.2);
        if !(wet_at(feet.1) || wet_at(feet.1 - 1)) {
            return false;
        }
        let mut top = feet.1;
        while wet_at(top + 1) {
            top += 1;
        }
        let open = |y: i32| is_open_for_body(&self.world, feet.0, y, feet.2);
        let out = (feet.1..=top + 1).filter(|&y| open(y)).find_map(|y| {
            [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .map(|(dx, dz)| (feet.0 + dx, y, feet.2 + dz))
                .into_iter()
                .find(|c| {
                    self.world.is_solid(c.0, c.1 - 1, c.2)
                        && is_standable(&self.world, c.0, c.1, c.2)
                        && !self.world.is_water(c.0, c.1, c.2)
                })
        });
        let to = out.map_or(top, |c| c.1);
        let mut way: Vec<Pos> = (feet.1 + 1..=to).map(|y| (feet.0, y, feet.2)).collect();
        way.extend(out);
        if way.is_empty() {
            return false;
        }
        self.stepper.set_path(way);
        self.path_target = None;
        true
    }

    /// Digs the block of the fill over the bot's head.
    pub(super) async fn dig_up(&mut self, tx: &mut WireWriter, roof: Pos) -> Result<()> {
        self.stepper.clear_path();
        self.way_up = Some(roof);
        let old = self.wade.replace(roof);
        let r = self.drive_break(tx, roof).await;
        self.way_up = None;
        self.wade = old;
        r.map(|_| ())
    }

    /// Shut in by the fill on every side (it was in a column of the section beside when that was closed): straight up,
    /// where there was water, on blocks that close the hole again. False: it is not shut in.
    pub(super) async fn break_out(&mut self, tx: &mut WireWriter) -> Result<bool> {
        let feet = self.grounded_block_pos();
        if !walled_in(&self.world, feet)
            && (self.active_lease.is_some() || !in_hole(&self.world, feet))
        {
            return Ok(false);
        }
        let top = match &self.active_lease {
            Some(l) if l.job.in_job(feet) => l.boxes.iter().map(|b| b.top).max(),
            Some(_) => None,
            None => filled_here(feet).or_else(|| fill_over(&self.world, feet)),
        };
        let Some(top) = top else { return Ok(false) };
        let solid = |y: i32| self.world.is_solid(feet.0, y, feet.2);
        // (one without a section has no other way to climb out of an open hole either)
        if self.active_lease.is_some() && !(feet.1 + 2..=top).any(solid) {
            return Ok(false);
        }
        let roof = (feet.0, feet.1 + 2, feet.2);
        if solid(roof.1) {
            self.dig_up(tx, roof).await?;
        } else {
            self.climb(tx).await?;
        }
        Ok(true)
    }

    /// Hits the mob in a cell at hand. False: there is none, or it is too far off.
    async fn hit_near(&mut self, tx: &mut WireWriter, c: Pos) -> Result<bool> {
        let p = self.pose.xyz;
        if self.mob_in_cell(c).is_none()
            || dist_to_block(p[0], p[1] + 1.62, p[2], c.0, c.1, c.2) > HIT_REACH + 0.3
        {
            return Ok(false);
        }
        self.hit_in_cell(tx, c).await
    }

    /// No way on from here: up out of the water, or up on blocks under its feet, which fills the hole it is in.
    pub(super) async fn climb(&mut self, tx: &mut WireWriter) -> Result<()> {
        if self.rise() {
            return Ok(());
        }
        let feet = self.pose.block_pos();
        let block = self
            .active_lease
            .as_ref()
            .and_then(|l| l.block.clone())
            .filter(|b| !b.trim().is_empty());
        // (in the middle of a jump: the lowest open cell is still the one to fill)
        let mut under = feet;
        while feet.1 - under.1 < 2 && !self.world.is_solid(under.0, under.1 - 1, under.2) {
            under.1 -= 1;
        }
        if wet(&self.world, under) {
            // (no jump gets it out of water one deep: up to its surface, and the block under the feet the next tick)
            if self.pose.xyz[1] < f64::from(under.1 + 1) {
                let up = if is_open_for_body(&self.world, under.0, under.1 + 2, under.2) {
                    2
                } else {
                    1
                };
                self.stepper
                    .set_path((1..=up).map(|y| (under.0, under.1 + y, under.2)).collect());
                self.path_target = None;
                return Ok(());
            }
        } else if !self.world.is_solid(under.0, under.1 - 1, under.2) {
            return Ok(());
        }
        // (the server takes no block where a squid is)
        if self.hit_near(tx, under).await? {
            return Ok(());
        }
        let r = self
            .try_place_block_opts(tx, under, block.as_deref(), block.is_some())
            .await?;
        self.world.own_placed.remove(&under);
        if self.tick_num % 20 == 0 {
            crate::ledger::emit(
                json!({"event":"sea_climb","worker":self.name,"under":under,"said":format!("{r:?}"),"pos":self.pose.xyz,"ground":self.stepper.on_ground}),
            );
        }
        Ok(())
    }

    /// Nothing left to place: up its own column and onto the fill or the shore, and only then to the chests. (A trip
    /// that began in the hole dug its way out through what was filled.)
    async fn out_of_blocks(
        &mut self,
        tx: &mut WireWriter,
        block: Option<&str>,
        left: usize,
    ) -> Result<bool> {
        if !self.pending_places.is_empty() {
            return Ok(true);
        }
        if self.rise() {
            return Ok(true);
        }
        if self.far_off() {
            let what = block.unwrap_or("blocks").to_owned();
            self.hand_over(tx, &what, left).await?;
            return Ok(true);
        }
        let want = self.load_of(left);
        let need = match block {
            Some(b) => vec![(b.strip_prefix("minecraft:").unwrap_or(b).to_owned(), want)],
            None => self.fill_need(want),
        };
        if !self.fetch_blocks(need) {
            let what = block.unwrap_or("blocks").to_owned();
            self.finish_sea(
                tx,
                format!("supplies short: out of {what}, {left} fluid cell(s) left"),
            )
            .await?;
        }
        Ok(true)
    }

    /// Blocks into every open cell in reach, the lowest first, the nearest first in a layer. True when one was sent.
    async fn fill_in_reach(
        &mut self,
        tx: &mut WireWriter,
        sea: &mut Sea,
        ready: &[Pos],
        block: Option<&str>,
    ) -> Result<bool> {
        let now = self.tick_num;
        let me = self.pose.xyz;
        let eye = [me[0], me[1] + 1.62, me[2]];
        // over its feet nothing goes into the columns its body is in: the way up
        let mine = |c: &Pos| {
            let hit = |p: f64, b: i32| p + 0.3 > f64::from(b) && p - 0.3 < f64::from(b + 1);
            hit(me[0], c.0) && hit(me[2], c.2) && f64::from(c.1 + 1) + 0.02 > me[1]
        };
        // a dig that is on goes on: every change of tool or block starts it anew
        if let Some(c) = self
            .pending_break
            .as_ref()
            .map(|p| p.pos)
            .filter(|c| sea.set.contains(c) && in_the_way(&self.world, *c))
        {
            if sea.down.is_none()
                && dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= dig_reach()
                && self.cut(tx, sea, c).await?
            {
                return Ok(true);
            }
        }
        // nor over another bot that is in the water or in a hole of the fill: one was shut in at the border of two
        // sections, one that came back after a restart of the Engine in the hole it had been in
        let divers: Vec<[f64; 3]> = super::bot_positions().lock().map_or(Vec::new(), |m| {
            m.iter()
                .filter(|(n, p)| {
                    **n != self.name && (p[0] - me[0]).abs() < 8.0 && (p[2] - me[2]).abs() < 8.0
                })
                .map(|(_, p)| *p)
                .filter(|p| {
                    let c = (
                        p[0].floor() as i32,
                        p[1].floor() as i32,
                        p[2].floor() as i32,
                    );
                    self.world.is_water(c.0, c.1 + 1, c.2) || sea.set.contains(&c)
                })
                .collect()
        });
        let theirs = |c: &Pos| {
            let hit = |p: f64, b: i32| p + 0.3 > f64::from(b) && p - 0.3 < f64::from(b + 1);
            let there = divers
                .iter()
                .any(|p| hit(p[0], c.0) && hit(p[2], c.2) && f64::from(c.1 + 1) + 0.02 > p[1]);
            // (one that stands in the cell itself is asked to move off: it stood in the last hole of a section for good)
            if there {
                self.cell_taken(*c);
            }
            there
        };
        let down = sea.down;
        let mut dig = None;
        let mut hit = None;
        let in_reach = |c: Pos| dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= dig_reach();
        let mut near: Vec<Pos> = ready
            .iter()
            .copied()
            .filter(|c| {
                (f64::from(c.0) + 0.5 - eye[0]).abs() < 6.5
                    && (f64::from(c.1) + 0.5 - eye[1]).abs() < 6.5
                    && (f64::from(c.2) + 0.5 - eye[2]).abs() < 6.5
                    && !mine(c)
                    && !theirs(c)
                    && !down.is_some_and(|d| d.0 == (c.0, c.2) && c.1 > d.1.1)
            })
            .collect();
        let flat = |c: &Pos| {
            (f64::from(c.0) + 0.5 - me[0]).powi(2) + (f64::from(c.2) + 0.5 - me[2]).powi(2)
        };
        near.sort_by(|a, b| a.1.cmp(&b.1).then(flat(a).total_cmp(&flat(b))));
        if sea.cutting {
            if let Some(c) = near.iter().copied().find(|&c| {
                in_the_way(&self.world, c) && ripe(&self.world, &sea.set, c) && in_reach(c)
            }) {
                return self.cut(tx, sea, c).await;
            }
            sea.cutting = false;
        }
        let mut sent = 0;
        // (a cell may get its neighbour only in the same tick: once more over those left)
        for _ in 0..3 {
            let before = sent;
            let mut rest = Vec::new();
            for &c in &near {
                if sent >= A_TICK || self.pending_places.len() >= AHEAD {
                    return Ok(sent > 0);
                }
                if full(&self.world, c) || self.pending_places.iter().any(|p| p.target == c) {
                    continue;
                }
                // never a roof over open water: there is no way down to it any more
                if !ripe(&self.world, &sea.set, c) {
                    rest.push(c);
                    continue;
                }
                if in_the_way(&self.world, c) {
                    if dig.is_none() && in_reach(c) {
                        dig = Some(c);
                    }
                    continue;
                }
                let tries = sea.tries.get(&c).map_or(0, |t| t.0);
                if tries > 2 && self.mob_in_cell(c).is_some() {
                    hit = hit.or(Some(c));
                    continue;
                }
                let Some(at) = support(&self.world, eye, c) else {
                    rest.push(c);
                    continue;
                };
                self.click_on = Some(at);
                let r = self
                    .try_place_block_opts(tx, c, block, block.is_some())
                    .await;
                self.click_on = None;
                let r = r?;
                if !matches!(r, PlaceOutcome::Placed) {
                    sea.said = format!("{r:?} {c:?} {at:?}");
                }
                match r {
                    PlaceOutcome::Placed => {
                        sent += 1;
                        self.world.own_placed.remove(&c);
                        let t = sea.tries.entry(c).or_insert((0, 0));
                        // (refused before: somebody is in it)
                        *t = (t.0 + 1, if t.0 > 0 { now + 10 } else { 0 });
                    }
                    PlaceOutcome::NoBlocks | PlaceOutcome::Cooldown => return Ok(sent > 0),
                    _ => {
                        let t = sea.tries.entry(c).or_insert((0, 0));
                        *t = (t.0 + 1, now + 20);
                    }
                }
            }
            if sent == before || rest.is_empty() {
                break;
            }
            near = rest;
        }
        if let Some(c) = hit.filter(|_| sent == 0 && dig.is_none()) {
            if dist_to_block(eye[0], eye[1], eye[2], c.0, c.1, c.2) <= HIT_REACH + 0.3 {
                return self.hit_in_cell(tx, c).await;
            }
            // (down to it as to any cell left under the fill)
            if sea.down.is_none() {
                sea.down_since = now;
                self.open_way(tx, sea, c).await?;
            }
            return Ok(true);
        }
        if let Some(c) = dig.filter(|_| sent == 0) {
            return self.cut(tx, sea, c).await;
        }
        Ok(sent > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> u32 {
        registry::state_id(name, std::iter::empty()).unwrap()
    }

    /// Water three deep (y 60 to 62) on stone, in one chunk of air.
    fn pool() -> (World, Vec<Box3>) {
        let mut w = World::default();
        let sections = vec![crate::world::SectionStorage::Uniform(0); 8];
        w.chunks
            .insert((0, 0), crate::world::ChunkColumn { min_y: 0, sections });
        for x in 2..6 {
            for z in 2..6 {
                w.set_block(x, 59, z, id("stone"));
                for y in 60..63 {
                    w.set_block(x, y, z, id("water"));
                }
            }
        }
        (
            w,
            vec![Box3 {
                x: 2,
                y: 59,
                z: 2,
                east: 5,
                top: 63,
                south: 5,
            }],
        )
    }

    #[test]
    fn open_water_is_the_sea_and_water_under_rock_is_not() {
        let (mut w, boxes) = pool();
        w.set_block(3, 64, 3, id("stone"));
        let sea = Sea::look(&w, &boxes, 0, None);
        assert_eq!(sea.cells().len(), 15 * 3);
        assert!(
            sea.has((2, 60, 2))
                && !sea.has((3, 60, 3))
                && !sea.has((2, 59, 2))
                && !sea.has((2, 63, 2))
        );
    }

    #[test]
    fn a_bot_that_takes_over_knows_the_water_and_the_holes_under_the_fill() {
        let (mut w, boxes) = pool();
        let first = Sea::look(&w, &boxes, 0, None);
        let key = ("job of this test".to_owned(), "t/0,0".to_owned());
        remember(key.clone(), Some(&first), &HashSet::new(), &HashSet::new());
        for (x, y, z) in first.cells().to_vec() {
            w.set_block(x, y, z, id("dirt"));
        }
        w.set_block(3, 60, 3, id("water"));
        w.set_block(4, 61, 4, 0);
        assert!(Sea::look(&w, &boxes, 0, None).cells().is_empty());
        let next = Sea::look(&w, &boxes, 0, before(&key).as_deref());
        let open: Vec<Pos> = next
            .cells()
            .iter()
            .copied()
            .filter(|c| !full(&w, *c))
            .collect();
        assert_eq!(open, [(3, 60, 3), (4, 61, 4)]);
        forget(&key);
        assert!(before(&key).is_none());
    }

    #[test]
    fn what_holds_water_is_hard_and_the_fill_is_not() {
        let (mut w, _) = pool();
        let fence = registry::state_id("oak_fence", [("waterlogged", "true")]).unwrap();
        w.set_block(2, 60, 2, fence);
        w.set_block(3, 60, 3, id("dirt"));
        assert!(hard(&w, (2, 60, 2)) && !full(&w, (2, 60, 2)));
        assert!(!hard(&w, (3, 60, 3)) && full(&w, (3, 60, 3)));
        assert!(!hard(&w, (4, 60, 4)));
    }

    #[test]
    fn water_in_a_cave_is_no_open_water() {
        let (mut w, boxes) = pool();
        assert!(open_water(&w, &boxes));
        for x in 2..6 {
            for z in 2..6 {
                w.set_block(x, 63, z, id("stone"));
            }
        }
        assert!(!open_water(&w, &boxes));
    }

    #[test]
    fn the_sea_goes_on_under_a_cliff_and_a_cave_does_not_count() {
        let (mut w, boxes) = pool();
        w.set_block(3, 65, 3, id("stone"));
        w.set_block(4, 64, 4, id("stone"));
        assert_eq!(level(&w, &boxes), Some(62));
        let sea = Sea::look(&w, &boxes, 0, None);
        assert!(sea.has((3, 60, 3)) && !sea.has((4, 60, 4)));
        // the same roof over water that lies lower than the sea
        w.set_block(3, 62, 3, 0);
        assert!(!Sea::look(&w, &boxes, 0, None).has((3, 60, 3)));
    }

    #[test]
    fn the_way_down_goes_round_a_fence() {
        let (mut w, _) = pool();
        w.set_block(
            2,
            61,
            2,
            registry::state_id("oak_fence", [("waterlogged", "true")]).unwrap(),
        );
        for y in 60..63 {
            w.set_block(3, y, 3, id("dirt"));
        }
        assert!(way_cost(&w, (2, 2), &[61]) > way_cost(&w, (3, 3), &[60, 61, 62]));
    }

    #[test]
    fn water_under_a_step_in_the_surface_is_the_sea() {
        let (mut w, boxes) = pool();
        w.set_block(3, 62, 3, id("dirt"));
        w.set_block(4, 62, 4, id("stone"));
        w.set_block(4, 63, 4, id("stone"));
        let sea = Sea::look(&w, &boxes, 0, None);
        assert!(sea.has((3, 60, 3)) && sea.has((3, 61, 3)) && !sea.has((3, 62, 3)));
        assert!(!sea.has((4, 60, 4)));
    }

    #[test]
    fn a_neighbours_fill_dug_open_is_closed_by_who_dug_it() {
        let (mut w, boxes) = pool();
        let key = ("job-reopen".to_owned(), "a".to_owned());
        let mut sea = Sea::look(&w, &boxes, 0, None);
        remember(key.clone(), Some(&sea), &HashSet::new(), &HashSet::new());
        note_wanted(&key.0, [(10, 60, 10)].into_iter());
        assert!(
            is_wanted(&key.0, (10, 60, 10))
                && is_wanted(&key.0, (2, 60, 2))
                && !is_wanted(&key.0, (10, 64, 10))
        );
        for x in 0..8 {
            for z in 0..8 {
                for y in 60..63 {
                    w.set_block(x, y, z, id("dirt"));
                }
            }
        }
        w.set_block(10, 60, 10, 0);
        assert_eq!(sea.missing(&w), 0);
        sea.also((10, 60, 10), 62);
        sea.also((10, 60, 10), 62);
        assert_eq!(sea.missing(&w), 1);
        assert!(
            sea.cells()
                .windows(2)
                .all(|p| (p[0].1, p[0].0, p[0].2) < (p[1].1, p[1].0, p[1].2))
        );
        // the bot that takes the section over has it too
        reopen(&key, (10, 60, 10), 62);
        let next = Sea::look(&w, &boxes, 0, before(&key).as_deref());
        assert_eq!(next.missing(&w), 1);
        assert!(before(&key).unwrap().was.contains(&(10, 60, 10)));
        forget(&key);
    }

    #[test]
    fn a_glow_lichen_in_the_water_is_no_hard_block() {
        let (mut w, _) = pool();
        w.set_block(
            2,
            60,
            2,
            registry::state_id("glow_lichen", [("down", "true"), ("waterlogged", "true")]).unwrap(),
        );
        w.set_block(
            3,
            60,
            3,
            registry::state_id("oak_fence", [("waterlogged", "true")]).unwrap(),
        );
        assert!(!hard(&w, (2, 60, 2)) && !full(&w, (2, 60, 2)) && in_the_way(&w, (2, 60, 2)));
        assert!(hard(&w, (3, 60, 3)));
    }

    #[test]
    fn a_cell_with_open_water_under_it_is_not_gone_for() {
        // a cave that goes on under the box, with rock beside it only higher up
        let mut w = super::super::tests::world_with_floor();
        for y in 66..=71 {
            w.set_block(4, y, 4, id("water"));
        }
        w.set_block(5, 70, 4, id("stone"));
        let set = (67..=71).map(|y| (4, y, 4)).collect();
        assert!((67..=71).all(|y| !works(&w, &set, (4, y, 4))));
        w.set_block(5, 67, 4, id("stone"));
        assert!(works(&w, &set, (4, 67, 4)) && !works(&w, &set, (4, 70, 4)));
    }

    #[test]
    fn over_deep_water_the_sea_goes_on_for_longer() {
        assert_eq!(time_for(5), (1200, 600));
        assert_eq!(time_for(12), (1200, 672));
        assert_eq!(time_for(30), (2304, 1536));
    }

    #[test]
    fn over_deep_water_there_is_time_for_a_dive() {
        assert_eq!(patience(0), (160, 80));
        assert_eq!(patience(8), (160, 80));
        // 30 deep: down and up are 270 ticks
        assert!(patience(30).1 > 270);
        // (and twice within the minute after which the sea is given up)
        assert!(patience(40).0 + patience(40).1 < 1200);
    }

    #[test]
    fn a_narrow_column_is_filled_from_its_bottom() {
        let (mut w, boxes) = pool();
        let sea = Sea::look(&w, &boxes, 0, None);
        assert_eq!(sea.bottom(&w, (2, 62, 2)), (2, 60, 2));
        w.set_block(2, 60, 2, id("dirt"));
        assert_eq!(sea.bottom(&w, (2, 62, 2)), (2, 61, 2));
    }

    #[test]
    fn a_bot_buried_in_a_filled_pool_knows_it() {
        let mut w = crate::worker::tests::world_with_floor();
        let dirt = crate::registry::find_block_by_name("dirt")
            .unwrap()
            .start_id as u32;
        for y in 73..=75 {
            w.set_block(7, y, 7, dirt);
        }
        // (the ground over a cave is not)
        assert_eq!(fill_over(&w, (7, 71, 7)), None);
        note_filled((7, 73, 7));
        note_filled((7, 74, 7));
        assert_eq!(fill_over(&w, (7, 71, 7)), None);
        w.set_block(8, 71, 7, dirt);
        note_filled((8, 71, 7));
        assert_eq!(fill_over(&w, (7, 71, 7)), Some(74));
        // (it has dug the first one open, and stopped there: three cells were left in place of two)
        w.set_block(7, 73, 7, 0);
        assert_eq!(fill_over(&w, (7, 71, 7)), Some(74));
        // all the way up, to the last cell and not over it
        for y in 72..=76 {
            w.set_block(8, y, 7, dirt);
            note_filled((8, y, 7));
            assert_eq!(fill_over(&w, (7, y, 7)), (y <= 74).then_some(74), "at {y}");
        }
        // one deep, with room to every side over it
        for d in [(7, 6), (7, 8), (6, 7)] {
            w.set_block(d.0, 74, d.1, dirt);
        }
        w.set_block(7, 74, 7, 0);
        assert!(in_hole(&w, (7, 74, 7)) && !walled_in(&w, (7, 74, 7)) && !in_hole(&w, (7, 75, 7)));
        // the pit dug there later is no fill
        note_digging(&[Box3 {
            x: 0,
            y: 64,
            z: 0,
            east: 15,
            top: 79,
            south: 15,
        }]);
        assert_eq!(fill_over(&w, (7, 74, 7)), None);
    }

    #[test]
    fn bots_on_two_servers_do_not_share_their_fills() {
        use crate::worker::{SERVER, server_id};
        let (one, two) = (
            server_id("One.example", 25565),
            server_id("two.example", 25565),
        );
        assert_eq!(one, server_id("one.example", 25565));
        let (key, c) = (("1".to_owned(), "fill/0,0".to_owned()), (9001, 60, 9001));
        let boxes = [Box3 {
            x: c.0,
            y: c.1,
            z: c.2,
            east: c.0,
            top: c.1,
            south: c.2,
        }];
        SERVER.sync_scope(one, || {
            remember(key.clone(), None, &HashSet::from([c]), &HashSet::new());
            note_filled(c);
            note_digging(&boxes);
        });
        let all = || {
            (
                before(&key).is_some(),
                is_wanted("1", c),
                is_filled(c),
                is_dug_area(c),
            )
        };
        assert_eq!(SERVER.sync_scope(one, all), (true, true, true, true));
        assert_eq!(SERVER.sync_scope(two, all), (false, false, false, false));
        SERVER.sync_scope(two, || forget(&key));
        assert!(SERVER.sync_scope(one, || before(&key).is_some()));
    }

    #[test]
    fn a_waterfall_that_dried_up_is_no_hole() {
        let mut w = crate::worker::tests::world_with_floor();
        let water = crate::registry::find_block_by_name("water")
            .unwrap()
            .start_id as u32;
        // (the first state is a spring, the eighth after it falls)
        w.set_block(3, 70, 3, water);
        w.set_block(3, 69, 3, water + 8);
        assert!(!runs(&w, (3, 70, 3)) && runs(&w, (3, 69, 3)) && !runs(&w, (3, 71, 3)));
        let ran = HashSet::from([(3, 69, 3)]);
        assert_eq!(dried(&w, &ran).count(), 0);
        w.set_block(3, 69, 3, 0);
        assert_eq!(dried(&w, &ran).count(), 1);
    }
}
