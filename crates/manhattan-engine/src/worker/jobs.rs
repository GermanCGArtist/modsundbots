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
    usable: impl Fn(Pos) -> bool,
) -> (Option<Pos>, usize) {
    let eye = [pose.xyz[0], pose.xyz[1] + 1.62, pose.xyz[2]];
    let (mut left, mut stick_ok) = (0, false);
    let mut best: Option<(f64, Pos, bool)> = None;
    for b in boxes {
        for y in b.y..=b.top {
            for z in b.z..=b.south {
                for x in b.x..=b.east {
                    if !world.is_fluid(x, y, z) {
                        continue;
                    }
                    let source = world.is_fluid_source(x, y, z);
                    if sources_only && !source {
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
                        + f64::from(y - b.y) * 4.0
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
fn sees(world: &World, eye: [f64; 3], to: [f64; 3]) -> bool {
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

impl WorkerState {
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
                json!({"event":"job_waits","worker":self.name,"kind":kind,"left":j.left,"pos":self.pose.xyz,
                    "path_target":self.path_target,"has_path":self.stepper.has_path(),"clicked":format!("{:?}", j.clicked),
                    "climb":format!("{:?}", j.climb),"wait_until":j.wait_until,"later":j.later.len(),"skipped":j.skipped.len(),
                    "own_placed":self.own_placed.iter().take(8).collect::<Vec<_>>(),"pending_places":self.pending_places.len(),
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
        Some((
            (b.x + b.east).div_euclid(2),
            b.top.saturating_add(1),
            (b.z + b.south).div_euclid(2),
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
        let keep: Vec<String> = base.keep.iter().map(|(k, _)| k.clone()).collect();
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
        let calm = self.job().calm_since;
        let pick = |sources: bool| {
            let j = &self.active_lease.as_ref().unwrap().job;
            next_fluid(&self.world, boxes, &self.pose, stick, sources, |c| {
                !j.skipped.contains_key(&c) && j.later.get(&c).is_none_or(|t| *t <= now)
            })
        };
        let (mut target, mut left) = pick(drain);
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
        if left == 0 {
            // the last clicks are answered and the fluid around has settled
            let since = calm.unwrap_or(now);
            self.job().calm_since = Some(since);
            if let Some(c) = self.next_teardown() {
                return self.job_dig(tx, c).await;
            }
            if now >= since + 20 && now >= self.settle_until_tick {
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
        match self
            .try_place_block_opts(tx, cell, block.as_deref(), block.is_some())
            .await?
        {
            PlaceOutcome::Placed => {
                // (a fill stays: the clear's teardown of this bot's own pillars must not open it again)
                self.own_placed.remove(&cell);
                self.settle_until_tick = now + 4;
                let tries = self.job().tries.entry(cell).or_default();
                *tries += 1;
                if *tries > MAX_TRIES {
                    self.job_skip(cell, "refused by the server");
                }
            }
            PlaceOutcome::TooFar => {
                if self.chase_out_of_reach(tx, cell).await? {
                    self.job_skip(cell, "out of reach");
                }
            }
            PlaceOutcome::NoSupport => self.job_skip(cell, "locked or without support"),
            PlaceOutcome::NeedJumpWait => {
                // floating in the cell it wants to fill: another one first, and out of this one
                if self.stepper.in_water || !self.stepper.on_ground {
                    self.job().later.insert(cell, now + 60);
                    self.step_aside();
                }
            }
            PlaceOutcome::NoBlocks if self.fetch_drop_for_blocks() => {}
            PlaceOutcome::NoBlocks => {
                let need = match &block {
                    Some(b) => vec![(
                        b.strip_prefix("minecraft:").unwrap_or(b).to_owned(),
                        (left as u32).clamp(1, 1280),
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

    /// The highest pillar or step this bot built nearby: taken down when the work is done.
    fn next_teardown(&self) -> Option<Pos> {
        let feet = self.pose.block_pos();
        let j = &self.active_lease.as_ref()?.job;
        self.own_placed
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
                self.own_placed.remove(&c);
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
                self.own_placed.remove(&cell);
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
            let ours = j.placed.contains(&c) || self.own_placed.contains(&c);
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
        self.own_placed.remove(&cell);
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

#[cfg(test)]
mod tests {
    use super::*;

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
