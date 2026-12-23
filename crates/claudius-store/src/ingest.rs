//! Soho snapshots and world folders -> block store.

use crate::codec::{self, RawSection};
use crate::day_source::{DaySource, WorldDir};
use crate::{open_db, END, NETHER, OVERWORLD};
use anyhow::{Context, Result};
use claudius_core::RegionPos;
use claudius_world::chunk::parse_chunk;
use rayon::prelude::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use soho::Repo;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub struct IngestOptions {
    pub soho: PathBuf,
    pub store: PathBuf,
    /// Day numbers to ingest; `None` = every snapshot.
    pub days: Option<HashSet<u32>>,
    /// Snapshot ids to ingest; `None` = every snapshot.
    pub snapshots: Option<HashSet<String>>,
}

/// What one day added.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DayReport {
    pub day: u32,
    pub snapshot: String,
    /// Regions per dimension.
    pub dimensions: BTreeMap<String, u32>,
    pub unchanged_regions: u32,
    pub decoded_chunks: u32,
    pub new_sections: u32,
    pub new_section_bytes: u64,
    pub errors: u32,
    pub first_error: Option<String>,
    pub seconds: f64,
}

/// Flags another thread sets to stop or hold an ingest. Both take effect after the batch of
/// regions being read; what was decoded is kept.
#[derive(Debug, Clone, Copy, Default)]
pub struct Control<'a> {
    pub cancel: Option<&'a AtomicBool>,
    pub pause: Option<&'a AtomicBool>,
}

impl Control<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|f| f.load(Ordering::Relaxed))
    }

    fn paused(&self) -> bool {
        self.pause.is_some_and(|f| f.load(Ordering::Relaxed))
    }

    fn interrupted(&self) -> bool {
        self.cancelled() || self.paused()
    }
}

/// One region of one dimension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MapCell {
    pub dim: String,
    pub x: i32,
    pub z: i32,
}

/// What an ingest is doing.
#[derive(Debug, Clone)]
pub enum IngestProgress {
    /// Measuring the work ahead.
    Planning {
        checked: usize,
        total: usize,
    },
    /// `mapped` days are already in the store; `days` are to be added, which takes
    /// reading `regions` region files.
    Planned {
        mapped: usize,
        days: usize,
        regions: u64,
    },
    DayStart {
        day: u32,
        snapshot: String,
        unchanged: Vec<MapCell>,
        changed: Vec<MapCell>,
    },
    /// Changed regions of the current day that are now read.
    Regions(Vec<MapCell>),
    Day(DayReport),
    /// Held; the Soho repository is free meanwhile.
    Paused,
    Resumed,
}

/// How a pass over the repository ended.
#[derive(PartialEq, Eq)]
enum Pass {
    Done,
    Cancelled,
    Paused,
}

impl IngestOptions {
    fn selected(&self, day: u32, id: &str) -> bool {
        self.days.as_ref().is_none_or(|f| f.contains(&day))
            && self.snapshots.as_ref().is_none_or(|f| f.contains(id))
    }
}

/// Explicit day label or a legacy snapshot ID made up entirely of digits.
fn day_of(id: &str) -> Option<u32> {
    if let Some((_, rest)) = id
        .split_once('_')
        .filter(|(prefix, _)| prefix.eq_ignore_ascii_case("day"))
    {
        return rest.split('_').next()?.parse().ok();
    }
    id.parse().ok()
}

/// Dimension and region of a block region file (`.../region/r.x.z.mca`); `None` for anything
/// else, including entity and POI region files.
fn classify(path: &str) -> Option<(String, RegionPos)> {
    let parts: Vec<&str> = path.split('/').collect();
    let n = parts.len();
    if n >= 2 && parts[n - 2] != "region" {
        return None;
    }
    let pos = RegionPos::parse_file_name(parts[n - 1])?;
    let dirs = &parts[..n.saturating_sub(2)];
    let dim = if let Some(i) = dirs.iter().position(|d| *d == "dimensions") {
        format!("{}:{}", dirs.get(i + 1)?, dirs.get(i + 2)?)
    } else if dirs.contains(&"DIM-1") {
        NETHER.into()
    } else if dirs.contains(&"DIM1") {
        END.into()
    } else {
        OVERWORLD.into()
    };
    Some((dim, pos))
}

struct RegionFile {
    path: String,
    digest: [u8; 32],
    pos: RegionPos,
}

/// The region files of a snapshot, per dimension. If an archive holds several worlds, the one
/// with the most data wins for each dimension.
fn region_files<S: DaySource>(snap: &S) -> BTreeMap<String, Vec<RegionFile>> {
    let mut by_dir: BTreeMap<(String, String), (u64, Vec<RegionFile>)> = BTreeMap::new();
    for f in snap.files() {
        if f.size == 0 {
            continue;
        }
        let Some((dim, pos)) = classify(f.name) else {
            continue;
        };
        let dir = f.name.rsplit_once('/').map_or("", |x| x.0).to_string();
        let e = by_dir.entry((dim, dir)).or_default();
        e.0 += f.size;
        e.1.push(RegionFile {
            path: f.name.to_string(),
            digest: f.digest,
            pos,
        });
    }
    let mut best: BTreeMap<String, (u64, Vec<RegionFile>)> = BTreeMap::new();
    for ((dim, _), v) in by_dir {
        if best.get(&dim).is_none_or(|b| b.0 < v.0) {
            best.insert(dim, v);
        }
    }
    best.into_iter().map(|(d, (_, f))| (d, f)).collect()
}

/// A name -> id table of the database, cached in memory.
struct Dictionary {
    insert: &'static str,
    ids: HashMap<String, u32>,
}

impl Dictionary {
    fn load(db: &Connection, select: &str, insert: &'static str) -> Result<Self> {
        let mut q = db.prepare(select)?;
        let ids = q
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, u32>(0)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self { insert, ids })
    }

    fn id(&mut self, db: &Connection, name: &str) -> Result<u32> {
        if let Some(id) = self.ids.get(name) {
            return Ok(*id);
        }
        db.prepare_cached(self.insert)?.execute([name])?;
        let id = u32::try_from(db.last_insert_rowid())?;
        self.ids.insert(name.to_string(), id);
        Ok(id)
    }
}

/// Id of the row of `table` with this content, adding it if needed. Also the number of bytes
/// added (0 if it was already there).
fn intern(db: &Connection, table: &str, raw: &[u8]) -> Result<(u32, usize)> {
    let hash = blake3::hash(raw);
    let found: Option<u32> = db
        .prepare_cached(&format!("SELECT id FROM {table} WHERE hash = ?1"))?
        .query_row([hash.as_bytes().as_slice()], |r| r.get(0))
        .optional()?;
    if let Some(id) = found {
        return Ok((id, 0));
    }
    let data = zstd::bulk::compress(raw, 3)?;
    db.prepare_cached(&format!("INSERT INTO {table}(hash, data) VALUES(?1, ?2)"))?
        .execute(params![hash.as_bytes().as_slice(), data])?;
    Ok((u32::try_from(db.last_insert_rowid())?, data.len()))
}

struct Writer<'a> {
    db: &'a Connection,
    states: &'a mut Dictionary,
    biomes: &'a mut Dictionary,
    report: DayReport,
}

impl Writer<'_> {
    fn column(&mut self, sections: &[RawSection]) -> Result<u32> {
        let mut list = Vec::with_capacity(sections.len());
        for s in sections {
            let states = s
                .states
                .iter()
                .map(|n| self.states.id(self.db, n))
                .collect::<Result<Vec<_>>>()?;
            let biomes = s
                .biomes
                .iter()
                .map(|n| self.biomes.id(self.db, n))
                .collect::<Result<Vec<_>>>()?;
            let raw = codec::encode_section(&states, &s.cells, &biomes, &s.biome_cells);
            let (id, added) = intern(self.db, "sections", &raw)?;
            if added > 0 {
                self.report.new_sections += 1;
                self.report.new_section_bytes += added as u64;
            }
            list.push((s.y, id));
        }
        Ok(intern(self.db, "columns", &codec::encode_column(&list))?.0)
    }

    fn error(&mut self, what: String) {
        self.report.errors += 1;
        self.report.first_error.get_or_insert(what);
    }

    fn memo(&self, sql: &str, key: &[u8; 32]) -> Result<Option<u32>> {
        Ok(self
            .db
            .prepare_cached(sql)?
            .query_row([key.as_slice()], |r| r.get(0))
            .optional()?)
    }

    fn add_region(&mut self, dim: &str, pos: RegionPos, region: u32) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO day_regions(day, dim, x, z, region)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![self.report.day, dim, pos.x, pos.z, region])?;
        *self.report.dimensions.entry(dim.to_string()).or_default() += 1;
        Ok(())
    }
}

/// Regions read together: enough to keep all cores busy, few enough that progress, pause and
/// stop respond within seconds.
const BATCH: usize = 8;

/// Threads of the ingest's own. Map tiles are drawn on rayon's global pool, and a build
/// queued behind them there crawls while its map is being watched.
fn pool() -> Result<&'static rayon::ThreadPool> {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    if let Some(pool) = POOL.get() {
        return Ok(pool);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("claudius-ingest-{i}"))
        .build()?;
    Ok(POOL.get_or_init(|| pool))
}

fn region_batch<S: DaySource>(
    w: &mut Writer,
    snap: &S,
    dim: &str,
    files: &[&RegionFile],
) -> Result<()> {
    let pool = pool()?;
    let refs: Vec<_> = pool.install(|| {
        files
            .par_iter()
            .map(|f| snap.region_chunks(&f.path))
            .collect()
    });

    // Split into chunks that are known, and chunks to decode.
    let mut columns: Vec<[u32; 1024]> = vec![[0; 1024]; files.len()];
    let mut todo: Vec<(usize, S::Chunk)> = Vec::new();
    let mut broken = vec![false; files.len()];
    for (i, r) in refs.into_iter().enumerate() {
        match r {
            Ok(chunks) => {
                for c in chunks {
                    match w.memo("SELECT col FROM chunk_memo WHERE key = ?1", S::key(&c))? {
                        Some(col) => columns[i][usize::from(S::slot(&c))] = col,
                        None => todo.push((i, c)),
                    }
                }
            }
            Err(e) => {
                broken[i] = true;
                w.error(format!("{}: {e:#}", files[i].path));
            }
        }
    }

    for part in todo.chunks(4096) {
        let decoded: Vec<Result<Option<Vec<RawSection>>>> = pool.install(|| {
            part.par_iter()
                .map(|(i, c)| {
                    let nbt = snap.chunk_nbt(&files[*i].path, c)?;
                    let chunk = parse_chunk(&nbt)?;
                    Ok(chunk.is_full().then(|| codec::reduce(&chunk)))
                })
                .collect()
        });
        for ((i, c), d) in part.iter().zip(decoded) {
            let col = match d {
                Ok(Some(sections)) => w.column(&sections)?,
                Ok(None) => 0,
                Err(e) => {
                    broken[*i] = true;
                    w.error(format!("{} slot {}: {e:#}", files[*i].path, S::slot(c)));
                    continue;
                }
            };
            w.report.decoded_chunks += 1;
            columns[*i][usize::from(S::slot(c))] = col;
            w.db.prepare_cached("INSERT OR IGNORE INTO chunk_memo(key, col) VALUES(?1, ?2)")?
                .execute(params![S::key(c).as_slice(), col])?;
        }
    }

    for ((f, cols), broken) in files.iter().zip(&columns).zip(broken) {
        // A region with no generated chunk has no row: 0 in the memo.
        let id = if cols.iter().all(|&c| c == 0) {
            0
        } else {
            intern(w.db, "regions", &codec::encode_region(cols))?.0
        };
        if !broken {
            w.db.prepare_cached("INSERT OR IGNORE INTO file_memo(digest, region) VALUES(?1, ?2)")?
                .execute(params![f.digest.as_slice(), id])?;
        }
        if id != 0 {
            w.add_region(dim, f.pos, id)?;
        }
    }
    Ok(())
}

fn cell(dim: &str, pos: RegionPos) -> MapCell {
    MapCell {
        dim: dim.to_string(),
        x: pos.x,
        z: pos.z,
    }
}

/// Returns `false` if interrupted before every region was read.
fn ingest_day<S: DaySource>(
    w: &mut Writer,
    snap: &S,
    control: Control,
    on: &mut dyn FnMut(IngestProgress),
) -> Result<bool> {
    let mut unchanged = Vec::new();
    let mut todo = Vec::new();
    for (dim, files) in region_files(snap) {
        let mut changed = Vec::new();
        for f in files {
            match w.memo("SELECT region FROM file_memo WHERE digest = ?1", &f.digest)? {
                Some(region) => {
                    w.report.unchanged_regions += 1;
                    unchanged.push(cell(&dim, f.pos));
                    if region != 0 {
                        w.add_region(&dim, f.pos, region)?;
                    }
                }
                None => changed.push(f),
            }
        }
        todo.push((dim, changed));
    }
    on(IngestProgress::DayStart {
        day: w.report.day,
        snapshot: w.report.snapshot.clone(),
        unchanged,
        changed: todo
            .iter()
            .flat_map(|(dim, files)| files.iter().map(|f| cell(dim, f.pos)))
            .collect(),
    });

    for (dim, changed) in &todo {
        let changed: Vec<&RegionFile> = changed.iter().collect();
        for batch in changed.chunks(BATCH) {
            if control.interrupted() {
                return Ok(false);
            }
            region_batch(w, snap, dim, batch)?;
            // Keep what is decoded: an interrupted day does not start over.
            w.db.execute_batch("COMMIT; BEGIN IMMEDIATE")?;
            on(IngestProgress::Regions(
                batch.iter().map(|f| cell(dim, f.pos)).collect(),
            ));
        }
    }
    Ok(true)
}

/// Ingest the selected snapshots that are not in the store yet, oldest day first. An
/// interrupted run continues where it stopped.
pub fn ingest(o: &IngestOptions, done: impl FnMut(&DayReport)) -> Result<()> {
    ingest_with_cancel(o, None, done)?;
    Ok(())
}

/// Like [`ingest`], but stops soon after `cancel` is set and returns `true` if it did.
pub fn ingest_with_cancel(
    o: &IngestOptions,
    cancel: Option<&AtomicBool>,
    mut done: impl FnMut(&DayReport),
) -> Result<bool> {
    let control = Control {
        cancel,
        pause: None,
    };
    ingest_with_progress(o, control, |p| {
        if let IngestProgress::Day(report) = p {
            done(&report);
        }
    })
}

/// Like [`ingest`], reporting every step and obeying `control`. Returns `true` if cancelled.
pub fn ingest_with_progress(
    o: &IngestOptions,
    control: Control,
    mut on: impl FnMut(IngestProgress),
) -> Result<bool> {
    let db = open_db(&o.store, true)?;
    let mut planned = false;
    loop {
        match ingest_pass(&db, o, control, &mut planned, &mut on)? {
            Pass::Done => return Ok(false),
            Pass::Cancelled => return Ok(true),
            Pass::Paused => {
                on(IngestProgress::Paused);
                while control.paused() && !control.cancelled() {
                    std::thread::sleep(Duration::from_millis(100));
                }
                if control.cancelled() {
                    return Ok(true);
                }
                on(IngestProgress::Resumed);
            }
        }
    }
}

/// The snapshots that are selected and not in the store, with the day each one becomes.
fn pending_days<'a>(
    db: &Connection,
    repo: &'a Repo,
    o: &IngestOptions,
) -> Result<(usize, BTreeMap<u32, &'a str>)> {
    let mut existing_snapshots: HashSet<String> = HashSet::new();
    let mut used_days: HashSet<u32> = HashSet::new();
    {
        let mut q = db.prepare("SELECT day, snapshot FROM days")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (d, snap_name) = row?;
            used_days.insert(d);
            existing_snapshots.insert(snap_name);
        }
    }
    let mapped = used_days.len();
    let mut candidates: Vec<&str> = repo
        .ids()
        .filter(|id| !existing_snapshots.contains(*id) && !soho::is_extras(id))
        // One damaged snapshot must not keep the others off the map.
        .filter(|id| repo.is_readable(id))
        .collect();
    candidates.sort_by(|a, b| {
        let da = day_of(a);
        let db_num = day_of(b);
        da.is_none()
            .cmp(&db_num.is_none())
            .then_with(|| da.unwrap_or(u32::MAX).cmp(&db_num.unwrap_or(u32::MAX)))
            .then_with(|| a.cmp(b))
    });

    let mut days: BTreeMap<u32, &str> = BTreeMap::new();
    let mut unassigned: Vec<&str> = Vec::new();
    for id in candidates {
        if let Some(d) = day_of(id) {
            if !used_days.contains(&d) {
                used_days.insert(d);
                if o.selected(d, id) {
                    days.insert(d, id);
                }
                continue;
            }
        }
        unassigned.push(id);
    }

    let mut next_day = used_days
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    for id in unassigned {
        while used_days.contains(&next_day) {
            next_day = next_day.saturating_add(1);
        }
        let d = next_day;
        used_days.insert(d);
        next_day = next_day.saturating_add(1);
        if o.selected(d, id) {
            days.insert(d, id);
        }
    }

    Ok((mapped, days))
}

/// Region files the pending days will have to read. `None` if interrupted.
fn measure(
    db: &Connection,
    repo: &Repo,
    days: &BTreeMap<u32, &str>,
    control: Control,
    on: &mut dyn FnMut(IngestProgress),
) -> Result<Option<u64>> {
    let mut known = db.prepare("SELECT 1 FROM file_memo WHERE digest = ?1")?;
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    let mut regions = 0u64;
    for (checked, id) in days.values().enumerate() {
        if control.interrupted() {
            return Ok(None);
        }
        on(IngestProgress::Planning {
            checked,
            total: days.len(),
        });
        let snap = repo
            .snapshot(id)
            .with_context(|| format!("snapshot {id}"))?;
        let mut new = Vec::new();
        for f in region_files(&snap).into_values().flatten() {
            if !seen.contains(&f.digest) && !known.exists([f.digest.as_slice()])? {
                regions += 1;
                new.push(f.digest);
            }
        }
        seen.extend(new);
    }
    Ok(Some(regions))
}

/// Work through the pending days until done or interrupted. The repository is open, and so
/// locked, only for the duration of one pass.
fn ingest_pass(
    db: &Connection,
    o: &IngestOptions,
    control: Control,
    planned: &mut bool,
    on: &mut dyn FnMut(IngestProgress),
) -> Result<Pass> {
    let interrupted = || match control.cancelled() {
        true => Pass::Cancelled,
        false => Pass::Paused,
    };
    if control.interrupted() {
        return Ok(interrupted());
    }
    let repo = Repo::open(&o.soho)?;
    let (mapped, days) = pending_days(db, &repo, o)?;
    if !*planned {
        let Some(regions) = measure(db, &repo, &days, control, on)? else {
            return Ok(interrupted());
        };
        *planned = true;
        on(IngestProgress::Planned {
            mapped,
            days: days.len(),
            regions,
        });
    }

    let mut states = Dictionary::load(db, STATES.0, STATES.1)?;
    let mut biomes = Dictionary::load(db, BIOMES.0, BIOMES.1)?;
    for (day, id) in days {
        if control.interrupted() {
            return Ok(interrupted());
        }
        let present: Option<u32> = db
            .query_row("SELECT day FROM days WHERE day = ?1", [day], |r| r.get(0))
            .optional()?;
        if present.is_some() {
            continue;
        }
        let snap = repo
            .snapshot(id)
            .with_context(|| format!("snapshot {id}"))?;
        match write_day(db, &mut states, &mut biomes, &snap, day, id, control, on)? {
            Some(report) => on(IngestProgress::Day(report)),
            None => return Ok(interrupted()),
        }
    }
    Ok(Pass::Done)
}

/// Add one day to the store. The day is listed only once every region is in; `None` if
/// interrupted before that, with the decoded regions kept for the next attempt.
#[allow(clippy::too_many_arguments)]
fn write_day<S: DaySource>(
    db: &Connection,
    states: &mut Dictionary,
    biomes: &mut Dictionary,
    source: &S,
    day: u32,
    name: &str,
    control: Control,
    on: &mut dyn FnMut(IngestProgress),
) -> Result<Option<DayReport>> {
    let start = Instant::now();
    db.execute_batch("BEGIN IMMEDIATE")?;
    let mut w = Writer {
        db,
        states,
        biomes,
        report: DayReport {
            day,
            snapshot: name.to_string(),
            ..DayReport::default()
        },
    };
    let result = (|| -> Result<bool> {
        // Rows of an earlier, interrupted attempt at this day number.
        db.execute("DELETE FROM day_regions WHERE day = ?1", [day])?;
        let complete = ingest_day(&mut w, source, control, on)?;
        if complete {
            db.execute(
                "INSERT INTO days(day, snapshot, errors) VALUES(?1, ?2, ?3)",
                params![day, name, w.report.errors],
            )?;
        }
        db.execute_batch("COMMIT")?;
        Ok(complete)
    })();
    let complete = match result {
        Ok(complete) => complete,
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            return Err(e.context(format!("day {day}")));
        }
    };
    let mut report = w.report;
    report.seconds = start.elapsed().as_secs_f64();
    Ok(complete.then_some(report))
}

const STATES: (&str, &str) = (
    "SELECT id, key FROM states",
    "INSERT INTO states(key) VALUES(?1)",
);
const BIOMES: (&str, &str) = (
    "SELECT id, name FROM biomes",
    "INSERT INTO biomes(name) VALUES(?1)",
);

/// Take days with damaged chunks out of the store, so that the next ingest reads them again: a
/// newer version may understand what an older one could not. Only snapshots for which `keeps` is
/// true go, which must be those that can still be read. Intact chunks stay known.
pub fn forget_damaged(store: &Path, keeps: impl Fn(&str) -> bool) -> Result<Vec<u32>> {
    let mut db = open_db(store, true)?;
    let damaged: Vec<(u32, String)> = {
        let mut q = db.prepare("SELECT day, snapshot FROM days WHERE errors > 0 ORDER BY day")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let tx = db.transaction()?;
    let mut gone = Vec::new();
    for (day, _) in damaged.iter().filter(|(_, name)| keeps(name)) {
        tx.execute("DELETE FROM day_regions WHERE day = ?1", [day])?;
        tx.execute("DELETE FROM days WHERE day = ?1", [day])?;
        gone.push(*day);
    }
    tx.commit()?;
    Ok(gone)
}

/// Snapshot names in a Soho repository.
pub fn snapshot_names(soho: &Path) -> Result<HashSet<String>> {
    Ok(Repo::open(soho)?.ids().map(str::to_string).collect())
}

/// Add an unpacked world as the day `name`, numbered like a snapshot of that name. Returns
/// `None` if the store already holds `name`.
pub fn ingest_world_dir(store: &Path, world: &Path, name: &str) -> Result<Option<DayReport>> {
    let db = open_db(store, true)?;
    let present: Option<u32> = db
        .query_row("SELECT day FROM days WHERE snapshot = ?1", [name], |r| {
            r.get(0)
        })
        .optional()?;
    if present.is_some() {
        return Ok(None);
    }
    let source = WorldDir::scan(world)?;
    anyhow::ensure!(
        !region_files(&source).is_empty(),
        "no Minecraft region files found in {}",
        world.display()
    );

    let taken = |d: u32| -> Result<bool> {
        Ok(db
            .query_row("SELECT day FROM days WHERE day = ?1", [d], |_| Ok(()))
            .optional()?
            .is_some())
    };
    let day = match day_of(name) {
        Some(d) if !taken(d)? => d,
        _ => db
            .query_row("SELECT COALESCE(MAX(day), 0) FROM days", [], |r| {
                r.get::<_, u32>(0)
            })?
            .saturating_add(1),
    };

    let mut states = Dictionary::load(&db, STATES.0, STATES.1)?;
    let mut biomes = Dictionary::load(&db, BIOMES.0, BIOMES.1)?;
    write_day(
        &db,
        &mut states,
        &mut biomes,
        &source,
        day,
        name,
        Control::default(),
        &mut |_| {},
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_damaged_days_are_forgotten() {
        let dir = std::env::temp_dir().join(format!("claudius-forget-{}", std::process::id()));
        let db = open_db(&dir, true).unwrap();
        db.execute_batch(
            "INSERT INTO days VALUES(1, 'a', 0), (2, 'b', 5), (3, 'c', 7);
             INSERT INTO day_regions VALUES(1, 'd', 0, 0, 1), (2, 'd', 0, 0, 1), (3, 'd', 0, 0, 1);",
        )
        .unwrap();
        assert_eq!(forget_damaged(&dir, |n| n != "c").unwrap(), [2]);
        let left: u32 = db
            .query_row("SELECT SUM(day) FROM day_regions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 4);
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn day_numbers() {
        assert_eq!(day_of("Day_700"), Some(700));
        assert_eq!(day_of("DAy_537"), Some(537));
        assert_eq!(day_of("07"), Some(7));
        assert_eq!(day_of("Day_714__archive-2026-12-12T102318Z"), Some(714));
        assert_eq!(day_of("Day_114__world_-_2024-09-21T210425.728"), Some(114));
        assert_eq!(day_of("archive-2026-12-12T102318Z"), None);
        assert_eq!(day_of("none"), None);
    }

    #[test]
    fn dimensions_from_paths() {
        let dim = |p| classify(p).map(|x| x.0);
        assert_eq!(dim("world/region/r.0.-1.mca").as_deref(), Some(OVERWORLD));
        assert_eq!(
            dim("world_nether/DIM-1/region/r.0.0.mca").as_deref(),
            Some(NETHER)
        );
        assert_eq!(
            dim("w/dimensions/minecraft/the_end/region/r.1.1.mca").as_deref(),
            Some(END)
        );
        assert_eq!(dim("world/entities/r.0.0.mca"), None);
        assert_eq!(dim("world/poi/r.0.0.mca"), None);
    }

    fn minimal_nbt_chunk(block_name: &str) -> Vec<u8> {
        let mut b = Vec::new();
        let push_str = |buf: &mut Vec<u8>, s: &str| {
            buf.extend((s.len() as u16).to_be_bytes());
            buf.extend(s.as_bytes());
        };
        let push_named_int = |buf: &mut Vec<u8>, k: &str, v: i32| {
            buf.push(3);
            push_str(buf, k);
            buf.extend(v.to_be_bytes());
        };
        let push_named_str = |buf: &mut Vec<u8>, k: &str, v: &str| {
            buf.push(8);
            push_str(buf, k);
            push_str(buf, v);
        };
        // Root compound
        b.push(10);
        push_str(&mut b, "");
        push_named_int(&mut b, "DataVersion", 3465);
        push_named_str(&mut b, "Status", "minecraft:full");
        push_named_int(&mut b, "xPos", 0);
        push_named_int(&mut b, "zPos", 0);
        push_named_int(&mut b, "yPos", -4);
        // sections: list of 1 compound
        b.push(9);
        push_str(&mut b, "sections");
        b.push(10);
        b.extend(1i32.to_be_bytes());
        // section compound
        b.push(1);
        push_str(&mut b, "Y");
        b.push(0); // section_y = 0
                   // block_states compound
        b.push(10);
        push_str(&mut b, "block_states");
        b.push(9);
        push_str(&mut b, "palette");
        b.push(10);
        b.extend(1i32.to_be_bytes());
        push_named_str(&mut b, "Name", block_name);
        b.push(0); // palette[0] end
        b.push(0); // block_states end
                   // biomes compound
        b.push(10);
        push_str(&mut b, "biomes");
        b.push(9);
        push_str(&mut b, "palette");
        b.push(8);
        b.extend(1i32.to_be_bytes());
        push_str(&mut b, "minecraft:plains");
        b.push(0); // biomes end
        b.push(0); // section end
        b.push(0); // root end
        b
    }

    fn minimal_region_bytes(block_name: &str) -> Vec<u8> {
        let nbt = minimal_nbt_chunk(block_name);
        let payload_len = 1usize + nbt.len();
        let total_rec = 4usize + payload_len;
        let sectors = total_rec.div_ceil(4096);
        let mut mca = vec![0u8; (2 + sectors) * 4096];
        mca[2] = 2;
        mca[3] = sectors as u8;
        mca[8192..8196].copy_from_slice(&(payload_len as u32).to_be_bytes());
        mca[8196] = 3; // uncompressed
        mca[8197..8197 + nbt.len()].copy_from_slice(&nbt);
        mca
    }

    #[test]
    fn dated_and_non_numeric_snapshot_ids_append_and_cancel() {
        let dir = std::env::temp_dir().join(format!(
            "claudius-store-ids-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = dir.join("soho");
        let store = dir.join("store");
        let world = dir.join("world");
        std::fs::create_dir_all(world.join("region")).unwrap();
        std::fs::write(world.join("level.dat"), b"test").unwrap();
        std::fs::write(
            world.join("region/r.0.0.mca"),
            minimal_region_bytes("minecraft:stone"),
        )
        .unwrap();
        soho::init(&repo).unwrap();
        for id in ["Day_01", "pre_raid", "2026-11-05", "2026-12-05"] {
            soho::backup_snapshot(
                &repo,
                &world,
                id.to_string(),
                soho::BackupMode::Zstd,
                None,
                &mut |_, _| {},
            )
            .unwrap();
        }

        let opts = IngestOptions {
            soho: repo.clone(),
            store: store.clone(),
            days: None,
            snapshots: None,
        };

        let cancelled = AtomicBool::new(true);
        let mut count = 0usize;
        assert!(ingest_with_cancel(&opts, Some(&cancelled), |_| count += 1).unwrap());
        assert_eq!(count, 0);

        assert!(!ingest_with_cancel(&opts, None, |_| count += 1).unwrap());
        assert_eq!(count, 4);

        let days = crate::StoreSource::snapshot_days(&store).unwrap();
        assert_eq!(days.len(), 4);
        let by_name: HashMap<String, u32> = days.into_iter().map(|d| (d.snapshot, d.day)).collect();
        assert_eq!(by_name.get("Day_01"), Some(&1));
        assert_eq!(by_name.get("2026-11-05"), Some(&2));
        assert_eq!(by_name.get("2026-12-05"), Some(&3));
        assert_eq!(by_name.get("pre_raid"), Some(&4));

        // Second run skips all already-ingested snapshots.
        let mut count2 = 0usize;
        assert!(!ingest_with_cancel(&opts, None, |_| count2 += 1).unwrap());
        assert_eq!(count2, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn world_folder_matches_soho_and_name_filter() {
        let dir = std::env::temp_dir().join(format!("claudius-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("soho");
        let store = dir.join("store");
        let world = dir.join("world");
        std::fs::create_dir_all(world.join("region")).unwrap();
        std::fs::write(world.join("level.dat"), b"test").unwrap();
        std::fs::write(
            world.join("region/r.0.0.mca"),
            minimal_region_bytes("minecraft:stone"),
        )
        .unwrap();

        let first = ingest_world_dir(&store, &world, "Day_07").unwrap().unwrap();
        assert_eq!((first.day, first.decoded_chunks, first.errors), (7, 1, 0));
        assert!(ingest_world_dir(&store, &world, "Day_07")
            .unwrap()
            .is_none());

        soho::init(&repo).unwrap();
        for id in ["Day_08", "Day_09"] {
            soho::backup_snapshot(
                &repo,
                &world,
                id.to_string(),
                soho::BackupMode::Zstd,
                None,
                &mut |_, _| {},
            )
            .unwrap();
        }
        let opts = IngestOptions {
            soho: repo,
            store: store.clone(),
            days: None,
            snapshots: Some(HashSet::from(["Day_09".to_string()])),
        };
        let mut reports = Vec::new();
        ingest(&opts, |r| {
            reports.push((r.day, r.unchanged_regions, r.new_sections))
        })
        .unwrap();
        // Same region file as the folder, so nothing is decoded again.
        assert_eq!(reports, [(9, 1, 0)]);

        // A colliding number moves to the next free one.
        let again = ingest_world_dir(&store, &world, "copy_7").unwrap().unwrap();
        assert_eq!(again.day, 10);

        assert!(ingest_world_dir(&store, &dir.join("nothing"), "x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stopping_mid_day_keeps_the_decoded_regions() {
        let dir = std::env::temp_dir().join(format!("claudius-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("soho");
        let world = dir.join("world");
        std::fs::create_dir_all(world.join("region")).unwrap();
        std::fs::write(world.join("level.dat"), b"test").unwrap();
        // Two and a bit batches, every region different.
        let total = BATCH * 2 + 6;
        for i in 0..total {
            std::fs::write(
                world.join(format!("region/r.{i}.0.mca")),
                minimal_region_bytes(&format!("test:block_{i}")),
            )
            .unwrap();
        }
        soho::init(&repo).unwrap();
        soho::backup_snapshot(
            &repo,
            &world,
            "Day_1".to_string(),
            soho::BackupMode::Zstd,
            None,
            &mut |_, _| {},
        )
        .unwrap();
        let opts = |store: &str| IngestOptions {
            soho: repo.clone(),
            store: dir.join(store),
            days: None,
            snapshots: None,
        };
        let listed = |store: &str| crate::StoreSource::days(&dir.join(store)).unwrap().len();

        // Cancel after the first batch: no day yet, and the next run only reads the rest.
        let cancel = AtomicBool::new(false);
        let control = Control {
            cancel: Some(&cancel),
            pause: None,
        };
        let cancelled = ingest_with_progress(&opts("a"), control, |p| {
            if let IngestProgress::Regions(_) = p {
                // The map stays readable while a day is being written.
                assert_eq!(listed("a"), 0);
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap();
        assert!(cancelled);
        assert_eq!(listed("a"), 0);

        let mut planned = None;
        let mut report = None;
        ingest_with_progress(&opts("a"), Control::default(), |p| match p {
            IngestProgress::Planned { regions, .. } => planned = Some(regions),
            IngestProgress::Day(r) => report = Some(r),
            _ => {}
        })
        .unwrap();
        let report = report.unwrap();
        assert_eq!(planned, Some((total - BATCH) as u64));
        assert_eq!(report.unchanged_regions as usize, BATCH);
        assert_eq!(report.decoded_chunks as usize, total - BATCH);
        assert_eq!(report.dimensions.values().sum::<u32>() as usize, total);

        // Pause, then resume in the same run: the repository is free while held.
        let pause = AtomicBool::new(false);
        let control = Control {
            cancel: None,
            pause: Some(&pause),
        };
        let mut resumed = false;
        let mut done = 0;
        let cancelled = ingest_with_progress(&opts("b"), control, |p| match p {
            IngestProgress::Regions(_) if !resumed => pause.store(true, Ordering::Relaxed),
            IngestProgress::Paused => {
                assert_eq!(soho::list(&repo).unwrap().snapshots.len(), 1);
                pause.store(false, Ordering::Relaxed);
            }
            IngestProgress::Resumed => resumed = true,
            IngestProgress::Day(_) => done += 1,
            _ => {}
        })
        .unwrap();
        assert!(!cancelled && resumed);
        assert_eq!((done, listed("b")), (1, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
