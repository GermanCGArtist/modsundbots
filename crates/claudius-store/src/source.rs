//! One day of a store as a `ChunkSource`, so extraction and shading work on it unchanged.

use crate::{codec, open_db};
use anyhow::Result;
use claudius_core::{ChunkPos, Error, RegionPos};
use claudius_world::anvil::DimensionLayout;
use claudius_world::{
    BlockState, ChunkColumn, ChunkSource, DimensionInfo, Paletted, RegionScan, Section,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type RegionMap = HashMap<(i32, i32), u32>;
/// `(section Y, section id)` pairs.
pub(crate) type Column = Arc<Vec<(i8, u32)>>;

pub struct StoreSource {
    /// Idle read connections: each query takes one, so threads do not wait for each other.
    pool: Mutex<Vec<Connection>>,
    file: PathBuf,
    day: u32,
    states: HashMap<u32, BlockState>,
    biomes: HashMap<u32, String>,
    dimensions: Vec<DimensionInfo>,
    /// Dimension -> (x, z) -> region id, loaded on first use.
    maps: Mutex<HashMap<String, Arc<RegionMap>>>,
    /// Columns seen so far (they are shared by many regions and days).
    columns: Mutex<HashMap<u32, Column>>,
    /// (region id, lowest and highest section Y) -> content key.
    pub(crate) keys: Mutex<HashMap<(u32, i32, i32), [u8; 32]>>,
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
        let db = open_db(store, false)?;
        let mut q = db.prepare("SELECT day FROM days ORDER BY day")?;
        let days = q
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(days)
    }

    /// Days with their original snapshot names and error counts, ascending by day.
    pub fn snapshot_days(store: &Path) -> Result<Vec<StoreDay>> {
        let db = open_db(store, false)?;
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
        let db = open_db(store, false)?;
        db.query_row("SELECT day FROM days WHERE day = ?1", [day], |_| Ok(()))
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("day {day} is not in the store"))?;
        let mut states = HashMap::new();
        let mut biomes = HashMap::new();
        let mut dimensions = Vec::new();
        {
            let mut q = db.prepare("SELECT id, key FROM states")?;
            for row in q.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))? {
                let (id, key) = row?;
                let (name, properties) = codec::parse_state_key(&key);
                states.insert(id, BlockState { name, properties });
            }
            let mut q = db.prepare("SELECT id, name FROM biomes")?;
            for row in q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (id, name) = row?;
                biomes.insert(id, name);
            }
            let mut q = db.prepare("SELECT DISTINCT dim FROM day_regions WHERE day = ?1")?;
            for row in q.query_map([day], |r| r.get::<_, String>(0))? {
                dimensions.push(DimensionInfo {
                    id: row?,
                    region_dir: PathBuf::new(),
                    layout: DimensionLayout::Namespaced,
                });
            }
        }
        Ok(Self {
            pool: Mutex::new(vec![db]),
            file: store.join("claudius.db"),
            day,
            states,
            biomes,
            dimensions,
            maps: Mutex::default(),
            columns: Mutex::default(),
            keys: Mutex::default(),
        })
    }

    fn query<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let idle = self.pool.lock().map_err(|e| anyhow::anyhow!("{e}"))?.pop();
        let db = match idle {
            Some(db) => db,
            None => {
                let db = Connection::open_with_flags(&self.file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                // Map the file into memory: many small reads all over it.
                db.execute_batch("PRAGMA mmap_size=68719476736; PRAGMA cache_size=-20000;")?;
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

    fn region_map(&self, dim: &str) -> Result<Arc<RegionMap>> {
        if let Some(m) = self
            .maps
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .get(dim)
        {
            return Ok(m.clone());
        }
        let map: RegionMap = self.query(|db| {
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

    /// The 1024 column ids of a region.
    pub(crate) fn region_data(&self, id: u32) -> Result<Vec<u32>> {
        let data: Vec<u8> = self.query(|db| {
            let mut q = db.prepare_cached("SELECT data FROM regions WHERE id = ?1")?;
            Ok(q.query_row([id], |r| r.get(0))?)
        })?;
        let raw = zstd::bulk::decompress(&data, 4096)?;
        Ok(codec::decode_region(&raw).collect())
    }

    /// The `(section Y, section id)` list of a column.
    pub(crate) fn column(&self, col: u32) -> Result<Arc<Vec<(i8, u32)>>> {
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
        let raw = zstd::bulk::decompress(&data, 1 << 16)?;
        let list: Arc<Vec<(i8, u32)>> = Arc::new(codec::decode_column(&raw).collect());
        self.columns
            .lock()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .insert(col, list.clone());
        Ok(list)
    }

    pub(crate) fn section_blob(&self, id: u32) -> Result<Vec<u8>> {
        self.query(|db| {
            let mut q = db.prepare_cached("SELECT data FROM sections WHERE id = ?1")?;
            Ok(q.query_row([id], |r| r.get(0))?)
        })
    }

    pub(crate) fn chunk(&self, pos: ChunkPos, blobs: Blobs) -> Result<ChunkColumn> {
        let mut sections = Vec::with_capacity(blobs.len());
        for (y, blob) in blobs {
            let d = codec::decode_section(&zstd::bulk::decompress(&blob, 1 << 16)?)?;
            let states = d
                .states
                .iter()
                .map(|id| self.states.get(id).cloned())
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| anyhow::anyhow!("unknown block state id"))?;
            let biomes = d
                .biomes
                .iter()
                .map(|id| self.biomes.get(id).cloned())
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| anyhow::anyhow!("unknown biome id"))?;
            sections.push(Section {
                y,
                blocks: Paletted::new(states, d.cells),
                biomes: Paletted::new(biomes, d.biome_cells),
                block_light: None,
                sky_light: None,
            });
        }
        Ok(ChunkColumn {
            data_version: 0,
            status: "minecraft:full".into(),
            x: pos.x,
            z: pos.z,
            y_pos: None,
            sections,
        })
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
}
