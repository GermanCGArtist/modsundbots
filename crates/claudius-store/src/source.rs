//! One day of a store as a `ChunkSource`, so extraction and shading work on it unchanged.

use crate::{codec, open_db_readonly};
use anyhow::Result;
use claudius_core::{ChunkPos, Error, RegionPos};
use claudius_world::anvil::DimensionLayout;
use claudius_world::{
    BlockState, ChunkColumn, ChunkSource, DimensionInfo, Paletted, RegionScan, Section,
};
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

type RegionMap = HashMap<(i32, i32), u32>;
/// `(section Y, section id)` pairs.
pub(crate) type Column = Arc<Vec<(i8, u32)>>;

/// The block and biome palette of one section.
type Names = (Vec<BlockState>, Vec<String>);

const MAX_REGION_HASHES: usize = 65_536;
const MAX_REGION_COLS: usize = 4_096;
const MAX_COLUMNS: usize = 150_000;
const MAX_WINDOW_KEYS: usize = 100_000;
const SQL_IN_CHUNK: usize = 500;

/// Caches shared across all days of an open Claudius block store.
pub struct SharedStore {
    pool: Mutex<Vec<Connection>>,
    file: PathBuf,
    states: RwLock<HashMap<u32, BlockState>>,
    biomes: RwLock<HashMap<u32, String>>,
    region_hashes: Mutex<HashMap<u32, [u8; 32]>>,
    region_cols: Mutex<HashMap<u32, Arc<Vec<u32>>>>,
    columns: Mutex<HashMap<u32, Column>>,
    keys: Mutex<HashMap<(u32, i32, i32), [u8; 32]>>,
}

impl SharedStore {
    pub fn open(store: &Path) -> Result<Arc<Self>> {
        let db = open_db_readonly(store)?;
        let (states, biomes) = Self::load_dicts(&db)?;
        Ok(Arc::new(Self {
            pool: Mutex::new(vec![db]),
            file: store.join("claudius.db"),
            states: RwLock::new(states),
            biomes: RwLock::new(biomes),
            region_hashes: Mutex::default(),
            region_cols: Mutex::default(),
            columns: Mutex::default(),
            keys: Mutex::default(),
        }))
    }

    fn load_dicts(db: &Connection) -> Result<(HashMap<u32, BlockState>, HashMap<u32, String>)> {
        let mut states = HashMap::new();
        let mut biomes = HashMap::new();
        {
            let mut q = db.prepare("SELECT id, key FROM states")?;
            for row in q.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))? {
                let (id, key) = row?;
                let (name, properties) = codec::parse_state_key(&key);
                states.insert(id, BlockState { name, properties });
            }
        }
        {
            let mut q = db.prepare("SELECT id, name FROM biomes")?;
            for row in q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (id, name) = row?;
                biomes.insert(id, name);
            }
        }
        Ok((states, biomes))
    }

    pub fn reload_dictionaries(&self) -> Result<()> {
        let (states, biomes) = self.query(Self::load_dicts)?;
        *self.states.write().map_err(|e| anyhow::anyhow!("{e}"))? = states;
        *self.biomes.write().map_err(|e| anyhow::anyhow!("{e}"))? = biomes;
        Ok(())
    }

    pub(crate) fn query<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let idle = self.pool.lock().map_err(|e| anyhow::anyhow!("{e}"))?.pop();
        let db = match idle {
            Some(db) => db,
            None => {
                let db = Connection::open_with_flags(&self.file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                db.busy_timeout(Duration::from_secs(10))?;
                // Map the file into memory: many small reads all over it.
                db.execute_batch(
                    "PRAGMA mmap_size=68719476736; PRAGMA cache_size=-65536; PRAGMA query_only=ON;",
                )?;
                db
            }
        };
        let out = f(&db);
        self.pool
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .push(db);
        out
    }

    /// The stored content of one region on every day, ascending: `None` where a day lacks it.
    /// Equal numbers mean equal blocks.
    pub fn region_days(&self, dim: &str, r: RegionPos) -> Result<Vec<(u32, Option<u32>)>> {
        self.query(|db| {
            let mut q = db.prepare_cached(
                "SELECT d.day, r.region FROM days d LEFT JOIN day_regions r
                 ON r.day = d.day AND r.dim = ?1 AND r.x = ?2 AND r.z = ?3 ORDER BY d.day",
            )?;
            let rows = q.query_map(params![dim, r.x, r.z], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub(crate) fn region_hash(&self, id: u32) -> Result<[u8; 32]> {
        if let Some(h) = self
            .region_hashes
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .get(&id)
        {
            return Ok(*h);
        }
        let hash_bytes: Vec<u8> = self.query(|db| {
            let mut q = db.prepare_cached("SELECT hash FROM regions WHERE id = ?1")?;
            Ok(q.query_row([id], |r| r.get(0))?)
        })?;
        let arr: [u8; 32] = hash_bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid region hash length"))?;
        let mut map = self
            .region_hashes
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if map.len() >= MAX_REGION_HASHES {
            map.clear();
        }
        map.insert(id, arr);
        Ok(arr)
    }

    pub(crate) fn region_data(&self, id: u32) -> Result<Arc<Vec<u32>>> {
        if let Some(cols) = self
            .region_cols
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .get(&id)
        {
            return Ok(cols.clone());
        }
        let data: Vec<u8> = self.query(|db| {
            let mut q = db.prepare_cached("SELECT data FROM regions WHERE id = ?1")?;
            Ok(q.query_row([id], |r| r.get(0))?)
        })?;
        let cols: Arc<Vec<u32>> = codec::unpacked(&data, |raw| {
            Ok(Arc::new(codec::decode_region(raw).collect()))
        })?;
        let mut map = self
            .region_cols
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if map.len() >= MAX_REGION_COLS {
            map.clear();
        }
        map.insert(id, cols.clone());
        Ok(cols)
    }

    pub(crate) fn column(&self, col: u32) -> Result<Column> {
        if let Some(c) = self
            .columns
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .get(&col)
        {
            return Ok(c.clone());
        }
        let data: Vec<u8> = self.query(|db| {
            let mut q = db.prepare_cached("SELECT data FROM columns WHERE id = ?1")?;
            Ok(q.query_row([col], |r| r.get(0))?)
        })?;
        let list: Column = codec::unpacked(&data, |raw| {
            Ok(Arc::new(codec::decode_column(raw).collect()))
        })?;
        let mut map = self.columns.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
        if map.len() >= MAX_COLUMNS {
            map.clear();
        }
        map.insert(col, list.clone());
        Ok(list)
    }

    /// Batch-fetch and cache any missing non-zero column IDs in a single SQLite checkout.
    pub(crate) fn prefetch_columns(&self, cols: &[u32]) -> Result<()> {
        let mut missing: Vec<u32> = {
            let cache = self.columns.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for &c in cols {
                if c != 0 && !cache.contains_key(&c) && seen.insert(c) {
                    out.push(c);
                }
            }
            out
        };
        if missing.is_empty() {
            return Ok(());
        }
        missing.sort_unstable();

        let fetched: Vec<(u32, Column)> = self.query(|db| {
            let mut out = Vec::with_capacity(missing.len());
            for chunk in missing.chunks(SQL_IN_CHUNK) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!("SELECT id, data FROM columns WHERE id IN ({placeholders})");
                let mut stmt = db.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
                while let Some(row) = rows.next()? {
                    let id: u32 = row.get(0)?;
                    let data: Vec<u8> = row.get(1)?;
                    let list: Column = codec::unpacked(&data, |raw| {
                        Ok(Arc::new(codec::decode_column(raw).collect()))
                    })?;
                    out.push((id, list));
                }
            }
            Ok(out)
        })?;

        let mut cache = self.columns.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
        if cache.len() + fetched.len() > MAX_COLUMNS {
            cache.clear();
        }
        for (id, list) in fetched {
            cache.insert(id, list);
        }
        Ok(())
    }

    pub(crate) fn section_blob(&self, id: u32) -> Result<Vec<u8>> {
        self.query(|db| {
            let mut q = db.prepare_cached("SELECT data FROM sections WHERE id = ?1")?;
            Ok(q.query_row([id], |r| r.get(0))?)
        })
    }

    /// Batch-load compressed section blobs for unique `ids` in a single SQLite checkout.
    pub(crate) fn load_sections_batch(&self, ids: &[u32]) -> Result<HashMap<u32, Vec<u8>>> {
        let mut unique: Vec<u32> = ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        if unique.is_empty() {
            return Ok(HashMap::new());
        }
        self.query(|db| {
            let mut map = HashMap::with_capacity(unique.len());
            for chunk in unique.chunks(SQL_IN_CHUNK) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let sql = format!("SELECT id, data FROM sections WHERE id IN ({placeholders})");
                let mut stmt = db.prepare(&sql)?;
                let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
                while let Some(row) = rows.next()? {
                    let id: u32 = row.get(0)?;
                    let data: Vec<u8> = row.get(1)?;
                    map.insert(id, data);
                }
            }
            Ok(map)
        })
    }

    /// Block states and biomes of decoded sections; `None` if an id is not known (yet).
    fn names(&self, sections: &[(i8, codec::Decoded)]) -> Result<Option<Vec<Names>>> {
        let states = self.states.read().map_err(|e| anyhow::anyhow!("{e}"))?;
        let biomes = self.biomes.read().map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(sections
            .iter()
            .map(|(_, d)| {
                Some((
                    d.states
                        .iter()
                        .map(|id| states.get(id).cloned())
                        .collect::<Option<_>>()?,
                    d.biomes
                        .iter()
                        .map(|id| biomes.get(id).cloned())
                        .collect::<Option<_>>()?,
                ))
            })
            .collect())
    }

    pub(crate) fn get_key(&self, memo: &(u32, i32, i32)) -> Result<Option<[u8; 32]>> {
        Ok(self
            .keys
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .get(memo)
            .copied())
    }

    pub(crate) fn put_key(&self, memo: (u32, i32, i32), key: [u8; 32]) -> Result<()> {
        let mut keys = self.keys.lock().map_err(|e| anyhow::anyhow!("{e}"))?;
        if keys.len() >= MAX_WINDOW_KEYS {
            keys.clear();
        }
        keys.insert(memo, key);
        Ok(())
    }
}

pub struct StoreSource {
    pub(crate) shared: Arc<SharedStore>,
    day: u32,
    dimensions: Vec<DimensionInfo>,
    /// Dimension -> (x, z) -> region id, loaded on first use.
    maps: Mutex<HashMap<String, Arc<RegionMap>>>,
}

fn fail(e: impl std::fmt::Display) -> Error {
    Error::World(format!("block store: {e}"))
}

/// Compressed sections of one column with their section Y.
pub(crate) type Blobs = Vec<(i8, Vec<u8>)>;

/// Summary row from the `days` table of a Claudius block store.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoreDay {
    pub day: u32,
    pub snapshot: String,
    pub errors: u32,
}

impl StoreSource {
    /// Days that have been ingested, ascending.
    pub fn days(store: &Path) -> Result<Vec<u32>> {
        let db = open_db_readonly(store)?;
        let mut q = db.prepare("SELECT day FROM days ORDER BY day")?;
        let days = q
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(days)
    }

    /// Days with their original snapshot names and error counts, ascending by day.
    pub fn snapshot_days(store: &Path) -> Result<Vec<StoreDay>> {
        let db = open_db_readonly(store)?;
        let mut q = db.prepare("SELECT day, snapshot, errors FROM days ORDER BY day")?;
        let rows = q
            .query_map([], |r| {
                Ok(StoreDay {
                    day: r.get(0)?,
                    snapshot: r.get(1)?,
                    errors: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn open(store: &Path, day: u32) -> Result<Self> {
        let shared = SharedStore::open(store)?;
        Self::open_shared(shared, day)
    }

    /// Open a day sharing dictionaries, connection pool, and content caches with other days.
    pub fn open_shared(shared: Arc<SharedStore>, day: u32) -> Result<Self> {
        let dimensions = shared.query(|db| {
            db.query_row("SELECT day FROM days WHERE day = ?1", [day], |_| Ok(()))
                .optional()?
                .ok_or_else(|| anyhow::anyhow!("day {day} is not in the store"))?;
            let mut dims = Vec::new();
            let mut q = db.prepare_cached("SELECT DISTINCT dim FROM day_regions WHERE day = ?1")?;
            for row in q.query_map([day], |r| r.get::<_, String>(0))? {
                dims.push(DimensionInfo {
                    id: row?,
                    region_dir: PathBuf::new(),
                    layout: DimensionLayout::Namespaced,
                });
            }
            Ok(dims)
        })?;
        Ok(Self {
            shared,
            day,
            dimensions,
            maps: Mutex::default(),
        })
    }

    fn region_map(&self, dim: &str) -> Result<Arc<RegionMap>> {
        if let Some(m) = self
            .maps
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .get(dim)
        {
            return Ok(m.clone());
        }
        let map: RegionMap = self.shared.query(|db| {
            let mut q = db.prepare_cached(
                "SELECT x, z, region FROM day_regions WHERE day = ?1 AND dim = ?2",
            )?;
            let rows = q.query_map(params![self.day, dim], |r| {
                Ok(((r.get(0)?, r.get(1)?), r.get(2)?))
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        let map = Arc::new(map);
        self.maps
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .insert(dim.to_string(), map.clone());
        Ok(map)
    }

    pub(crate) fn region_id(&self, dim: &str, r: RegionPos) -> Result<Option<u32>> {
        Ok(self.region_map(dim)?.get(&(r.x, r.z)).copied())
    }

    /// Lowest and highest block height of a dimension. The store leaves out sections of nothing
    /// but air, so this starts from the usual heights and widens them by what a sample of the
    /// chunks holds (data packs may make a world taller).
    pub fn y_range(&self, dim: &str) -> Result<(i32, i32)> {
        const REGIONS: usize = 8;
        let (mut low, mut high) = if dim == crate::OVERWORLD {
            (-64, 319)
        } else {
            (0, 255)
        };
        let map = self.region_map(dim)?;
        let mut at: Vec<_> = map.iter().map(|(&pos, &id)| (pos, id)).collect();
        at.sort_unstable();
        let step = at.len().div_ceil(REGIONS).max(1);
        for (_, id) in at.into_iter().step_by(step) {
            for &col in self.region_data(id)?.iter().step_by(37) {
                if col == 0 {
                    continue;
                }
                for &(y, _) in self.column(col)?.iter() {
                    low = low.min(i32::from(y) * 16);
                    high = high.max(i32::from(y) * 16 + 15);
                }
            }
        }
        Ok((low, high))
    }

    /// The 1024 column ids of a region.
    pub(crate) fn region_data(&self, id: u32) -> Result<Arc<Vec<u32>>> {
        self.shared.region_data(id)
    }

    /// The `(section Y, section id)` list of a column.
    pub(crate) fn column(&self, col: u32) -> Result<Column> {
        self.shared.column(col)
    }

    pub(crate) fn section_blob(&self, id: u32) -> Result<Vec<u8>> {
        self.shared.section_blob(id)
    }

    pub(crate) fn chunk(&self, pos: ChunkPos, blobs: Blobs) -> Result<ChunkColumn> {
        let sections = self.sections(blobs.iter().map(|(y, blob)| (*y, blob.as_slice())))?;
        Ok(column_of(pos, sections))
    }

    /// Decode sections, given with their section Y.
    pub(crate) fn sections<'b>(
        &self,
        blobs: impl Iterator<Item = (i8, &'b [u8])>,
    ) -> Result<Vec<Section>> {
        let decoded = blobs
            .map(|(y, blob)| Ok((y, codec::unpacked(blob, codec::decode_section)?)))
            .collect::<Result<Vec<_>>>()?;
        let names = match self.shared.names(&decoded)? {
            Some(names) => names,
            None => {
                // Live ingest may have added new states/biomes after SharedStore opened.
                self.shared.reload_dictionaries()?;
                self.shared
                    .names(&decoded)?
                    .ok_or_else(|| anyhow::anyhow!("unknown block state or biome id"))?
            }
        };
        Ok(decoded
            .into_iter()
            .zip(names)
            .map(|((y, d), (states, biomes))| Section {
                y,
                blocks: Paletted::new(states, d.cells),
                biomes: Paletted::new(biomes, d.biome_cells),
                block_light: None,
                sky_light: None,
            })
            .collect())
    }
}

/// A chunk of the store: what it lacks (light, data version) is not kept.
pub(crate) fn column_of(pos: ChunkPos, sections: Vec<Section>) -> ChunkColumn {
    ChunkColumn {
        data_version: 0,
        status: "minecraft:full".into(),
        x: pos.x,
        z: pos.z,
        y_pos: None,
        sections,
    }
}

/// Compare the block states and biomes of one region of a world with the stored ones. Returns
/// the number of chunks compared and of chunks that differ.
pub fn compare_region(
    world: &dyn ChunkSource,
    store: &dyn ChunkSource,
    dimension: &str,
    region: RegionPos,
) -> claudius_core::Result<(u32, u32)> {
    let (mut compared, mut different) = (0, 0);
    for i in 0..1024 {
        let pos = region.chunk_at(i);
        let a = world
            .read_chunk(dimension, pos)?
            .filter(ChunkColumn::is_full);
        let b = store.read_chunk(dimension, pos)?;
        let reduce = |c: &Option<ChunkColumn>| c.as_ref().map(codec::reduce);
        if a.is_none() && b.is_none() {
            continue;
        }
        compared += 1;
        if reduce(&a) != reduce(&b) {
            different += 1;
        }
    }
    Ok((compared, different))
}

impl ChunkSource for StoreSource {
    fn dimensions(&self) -> &[DimensionInfo] {
        &self.dimensions
    }

    fn regions(&self, dimension: &str) -> claudius_core::Result<Vec<RegionPos>> {
        let map = self.region_map(dimension).map_err(fail)?;
        let mut out: Vec<RegionPos> = map.keys().map(|&(x, z)| RegionPos { x, z }).collect();
        out.sort_unstable();
        Ok(out)
    }

    fn scan_region(&self, dimension: &str, region: RegionPos) -> claudius_core::Result<RegionScan> {
        let n = match self.region_id(dimension, region).map_err(fail)? {
            Some(id) => {
                let cols = self.region_data(id).map_err(fail)?;
                cols.iter().filter(|&&c| c != 0).count() as u32
            }
            None => 0,
        };
        Ok(RegionScan {
            present: n,
            full: n,
            ..RegionScan::default()
        })
    }

    fn read_chunk(
        &self,
        dimension: &str,
        chunk: ChunkPos,
    ) -> claudius_core::Result<Option<ChunkColumn>> {
        self.window(-2048, 2047).read_chunk(dimension, chunk)
    }

    fn for_each_chunk(
        &self,
        dimension: &str,
        region: RegionPos,
        f: &mut dyn FnMut(ChunkColumn),
    ) -> claudius_core::Result<u32> {
        self.window(-2048, 2047)
            .for_each_chunk(dimension, region, f)
    }

    fn for_each_chunk_from_top(
        &self,
        dimension: &str,
        region: RegionPos,
        f: &mut dyn FnMut(&ChunkColumn, bool) -> bool,
    ) -> claudius_core::Result<u32> {
        self.window(-2048, 2047)
            .for_each_chunk_from_top(dimension, region, f)
    }
}
