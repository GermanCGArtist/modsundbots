//! Java Edition (Anvil) `ChunkSource`.

use crate::chunk::{self, ChunkColumn};
use crate::compression::{decompress, Compression};
use crate::nbt::Value;
use crate::region::RegionFile;
use crate::ChunkSource;
use claudius_core::{ChunkPos, Error, RegionPos, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Open region files by (dimension, region x, region z); `None` marks a missing file.
type RegionMap = HashMap<(String, i32, i32), Option<Arc<RegionFile>>>;

#[derive(Debug, Clone, Serialize)]
pub struct DimensionInfo {
    /// Namespaced id, e.g. `minecraft:overworld`.
    pub id: String,
    /// Directory holding the `r.*.*.mca` files.
    pub region_dir: PathBuf,
    /// Which on-disk layout was found.
    pub layout: DimensionLayout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DimensionLayout {
    /// `region/`, `DIM-1/region/`, `DIM1/region/` in the world root.
    Legacy,
    /// `dimensions/<namespace>/<name>/region/` (datapack dimensions, and all
    /// dimensions in newer game versions).
    Namespaced,
}

/// Facts from `level.dat`. Everything optional: the file's layout has changed before.
#[derive(Debug, Clone, Default, Serialize)]
pub struct LevelInfo {
    pub level_name: Option<String>,
    /// Name of the game version that last saved the world, e.g. "1.21.4".
    pub version_name: Option<String>,
    pub version_series: Option<String>,
    pub snapshot: Option<bool>,
    pub data_version: Option<i64>,
}

/// Census of one region file.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RegionScan {
    /// Chunks with a header entry.
    pub present: u32,
    /// Chunks whose `Status` is `full`.
    pub full: u32,
    /// Chunks that could not be read or parsed.
    pub errors: u32,
    /// `DataVersion` -> chunk count (counts every readable chunk, full or not).
    pub data_versions: BTreeMap<i32, u32>,
    /// `Status` -> chunk count.
    pub statuses: BTreeMap<String, u32>,
    /// First error messages, for diagnostics (capped).
    pub error_samples: Vec<String>,
}

impl RegionScan {
    pub fn merge(&mut self, other: &RegionScan) {
        self.present += other.present;
        self.full += other.full;
        self.errors += other.errors;
        for (k, v) in &other.data_versions {
            *self.data_versions.entry(*k).or_default() += v;
        }
        for (k, v) in &other.statuses {
            *self.statuses.entry(k.clone()).or_default() += v;
        }
        for e in &other.error_samples {
            if self.error_samples.len() < 8 {
                self.error_samples.push(e.clone());
            }
        }
    }
}

fn record_error(scan: &mut RegionScan, file: &RegionFile, idx: usize, e: Error) {
    scan.errors += 1;
    if scan.error_samples.len() < 8 {
        let c = file.chunk_pos(idx);
        scan.error_samples
            .push(format!("chunk {},{}: {e}", c.x, c.z));
    }
}

pub struct AnvilSource {
    root: PathBuf,
    dimensions: Vec<DimensionInfo>,
    level: Option<Value>,
    /// Region files kept open for `read_chunk`: opening and mapping a file per chunk made
    /// many threads wait on each other (most of all on Windows).
    regions: RwLock<RegionMap>,
}

impl AnvilSource {
    /// Open a world folder (the one containing `level.dat`).
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        if !root.is_dir() {
            return Err(Error::World(format!(
                "{} is not a directory",
                root.display()
            )));
        }
        let level = Self::load_level_dat(&root)?;
        let dimensions = Self::discover_dimensions(&root)?;
        if level.is_none() && dimensions.is_empty() {
            return Err(Error::World(format!(
                "{} has neither level.dat nor any dimension with a region folder",
                root.display()
            )));
        }
        Ok(Self {
            root,
            dimensions,
            level,
            regions: RwLock::new(HashMap::new()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Raw `level.dat` tree, for diagnostics.
    pub fn level_dat(&self) -> Option<&Value> {
        self.level.as_ref()
    }

    fn load_level_dat(root: &Path) -> Result<Option<Value>> {
        let path = root.join("level.dat");
        if !path.is_file() {
            return Ok(None);
        }
        let raw = std::fs::read(&path)?;
        let nbt = decompress(Compression::Gzip, &raw, None)?;
        Ok(Some(Value::parse_document(&nbt)?))
    }

    pub fn level_info(&self) -> LevelInfo {
        let Some(root) = &self.level else {
            return LevelInfo::default();
        };
        // Classic layout is `Data.*`. Be lenient in case a future version flattens it.
        let data = root.get("Data").unwrap_or(root);
        let ver = data.get("Version");
        LevelInfo {
            level_name: data
                .get("LevelName")
                .and_then(Value::as_str)
                .map(str::to_owned),
            version_name: ver
                .and_then(|v| v.get("Name"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            version_series: ver
                .and_then(|v| v.get("Series"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            snapshot: ver
                .and_then(|v| v.get("Snapshot"))
                .and_then(Value::as_i64)
                .map(|v| v != 0),
            data_version: data.get("DataVersion").and_then(Value::as_i64),
        }
    }

    fn discover_dimensions(root: &Path) -> Result<Vec<DimensionInfo>> {
        let mut dims: Vec<DimensionInfo> = Vec::new();
        let mut push = |id: String, dir: PathBuf, layout| {
            if dir.is_dir() && !dims.iter().any(|d| d.id == id) {
                dims.push(DimensionInfo {
                    id,
                    region_dir: dir,
                    layout,
                });
            }
        };
        // Namespaced layout first: if both exist it is the one the game actually uses.
        let dimroot = root.join("dimensions");
        if dimroot.is_dir() {
            let mut namespaces: Vec<_> = std::fs::read_dir(&dimroot)?
                .filter_map(|e| e.ok())
                .collect();
            namespaces.sort_by_key(|e| e.file_name());
            for ns in namespaces.iter().filter(|e| e.path().is_dir()) {
                let mut names: Vec<_> = std::fs::read_dir(ns.path())?
                    .filter_map(|e| e.ok())
                    .collect();
                names.sort_by_key(|e| e.file_name());
                for name in names.iter().filter(|e| e.path().is_dir()) {
                    let id = format!(
                        "{}:{}",
                        ns.file_name().to_string_lossy(),
                        name.file_name().to_string_lossy()
                    );
                    push(id, name.path().join("region"), DimensionLayout::Namespaced);
                }
            }
        }
        push(
            "minecraft:overworld".into(),
            root.join("region"),
            DimensionLayout::Legacy,
        );
        push(
            "minecraft:the_nether".into(),
            root.join("DIM-1").join("region"),
            DimensionLayout::Legacy,
        );
        push(
            "minecraft:the_end".into(),
            root.join("DIM1").join("region"),
            DimensionLayout::Legacy,
        );
        Ok(dims)
    }

    fn dim(&self, id: &str) -> Result<&DimensionInfo> {
        self.dimensions
            .iter()
            .find(|d| d.id == id)
            .ok_or_else(|| Error::World(format!("unknown dimension {id}")))
    }

    /// Cheap fingerprint of a region file (modification time and size), used to decide
    /// whether a cache made from it is still valid.
    pub fn region_stamp(&self, dimension: &str, region: RegionPos) -> Result<u64> {
        let path = self.dim(dimension)?.region_dir.join(region.file_name());
        let meta = std::fs::metadata(path)?;
        let nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64);
        Ok(nanos ^ meta.len().rotate_left(32))
    }

    /// Fingerprint of a region file's *content* (FNV over all bytes), independent of its
    /// modification time: identical files from different backups or snapshots get the same value.
    pub fn region_content_stamp(&self, dimension: &str, region: RegionPos) -> Result<u64> {
        let path = self.dim(dimension)?.region_dir.join(region.file_name());
        let bytes = std::fs::read(path)?;
        let mut h: u64 = 0xCBF2_9CE4_8422_2325;
        for c in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            h = (h ^ u64::from_le_bytes(w)).wrapping_mul(0x0000_0100_0000_01B3);
        }
        Ok(h ^ (bytes.len() as u64).rotate_left(32))
    }

    /// Open one region file of a dimension (`None` if the file is empty).
    pub fn region_file(&self, dimension: &str, region: RegionPos) -> Result<Option<RegionFile>> {
        self.open_region(dimension, region)
    }

    /// Shared handle of a region file (opened once, then reused by every thread).
    fn cached_region(&self, dimension: &str, region: RegionPos) -> Result<Option<Arc<RegionFile>>> {
        let key = (dimension.to_string(), region.x, region.z);
        if let Some(r) = self.regions.read().unwrap().get(&key) {
            return Ok(r.clone());
        }
        let opened = self.open_region(dimension, region)?.map(Arc::new);
        let mut map = self.regions.write().unwrap();
        if map.len() >= 512 {
            map.clear();
        }
        Ok(map.entry(key).or_insert(opened).clone())
    }

    fn open_region(&self, dimension: &str, region: RegionPos) -> Result<Option<RegionFile>> {
        RegionFile::open(&self.dim(dimension)?.region_dir.join(region.file_name()))
    }
}

impl ChunkSource for AnvilSource {
    fn dimensions(&self) -> &[DimensionInfo] {
        &self.dimensions
    }

    fn regions(&self, dimension: &str) -> Result<Vec<RegionPos>> {
        let dir = &self.dim(dimension)?.region_dir;
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name();
            let Some(pos) = name.to_str().and_then(RegionPos::parse_file_name) else {
                continue;
            };
            // Zero-byte (or header-less) files exist in real worlds and hold no chunks.
            if e.metadata()?.len() >= 2 * 4096 {
                out.push(pos);
            }
        }
        out.sort();
        Ok(out)
    }

    fn scan_region(&self, dimension: &str, region: RegionPos) -> Result<RegionScan> {
        let mut scan = RegionScan::default();
        let Some(file) = self.open_region(dimension, region)? else {
            return Ok(scan);
        };
        for idx in file.present_indices() {
            scan.present += 1;
            // Note: real chunks write `DataVersion` and `Status` *after* the (large)
            // `sections` list, so peeking at a decompressed prefix does not work.
            // We decompress the chunk and let the streaming reader skip over sections.
            let result = file.read_chunk(idx).and_then(|buf| {
                let buf = buf.ok_or_else(|| Error::Region("empty chunk entry".into()))?;
                chunk::probe(&buf)
            });
            let probe = match result {
                Ok(p) => p,
                Err(e) => {
                    record_error(&mut scan, &file, idx, e);
                    continue;
                }
            };
            match probe.data_version {
                Some(v) => *scan.data_versions.entry(v).or_default() += 1,
                None => {
                    record_error(&mut scan, &file, idx, Error::Nbt("no DataVersion".into()));
                    continue;
                }
            }
            let status = probe.status.as_deref().unwrap_or("<none>");
            let status = status
                .strip_prefix("minecraft:")
                .unwrap_or(status)
                .to_owned();
            if probe.is_full() {
                scan.full += 1;
            }
            *scan.statuses.entry(status).or_default() += 1;
        }
        Ok(scan)
    }

    fn read_chunk(&self, dimension: &str, chunk: ChunkPos) -> Result<Option<ChunkColumn>> {
        let Some(file) = self.cached_region(dimension, chunk.region())? else {
            return Ok(None);
        };
        match file.read_chunk(chunk.local_index())? {
            None => Ok(None),
            Some(buf) => chunk::parse_chunk(&buf).map(Some),
        }
    }

    fn for_each_chunk(
        &self,
        dimension: &str,
        region: RegionPos,
        f: &mut dyn FnMut(ChunkColumn),
    ) -> Result<u32> {
        let Some(file) = self.open_region(dimension, region)? else {
            return Ok(0);
        };
        let mut errors = 0;
        for idx in file.present_indices() {
            match file.read_chunk(idx) {
                Ok(Some(buf)) => match chunk::parse_chunk(&buf) {
                    Ok(mut c) => {
                        // The file position is authoritative; don't depend on xPos/zPos.
                        let p = region.chunk_at(idx);
                        c.x = p.x;
                        c.z = p.z;
                        f(c)
                    }
                    Err(_) => errors += 1,
                },
                Ok(None) => {}
                Err(_) => errors += 1,
            }
        }
        Ok(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::test_util::build_chunk;
    use crate::compression::test_util::*;
    use crate::nbt::writer;
    use crate::region::test_util::build_region;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("claudius-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn level_dat() -> Vec<u8> {
        let mut b = Vec::new();
        writer::compound_start(&mut b, "");
        writer::compound_start(&mut b, "Data");
        writer::string(&mut b, "LevelName", "Test World");
        writer::int(&mut b, "DataVersion", 3465);
        writer::compound_start(&mut b, "Version");
        writer::string(&mut b, "Name", "1.20.1");
        writer::byte(&mut b, "Snapshot", 0);
        writer::end(&mut b);
        writer::end(&mut b);
        writer::end(&mut b);
        gzip(&b)
    }

    #[test]
    fn end_to_end_world_scan() {
        let root = tmp("world");
        std::fs::write(root.join("level.dat"), level_dat()).unwrap();

        // Overworld in the legacy layout, nether in the namespaced layout.
        let ow = root.join("region");
        let nether = root.join("dimensions/minecraft/the_nether/region");
        std::fs::create_dir_all(&ow).unwrap();
        std::fs::create_dir_all(&nether).unwrap();

        let a = build_chunk(
            3465,
            "minecraft:full",
            0,
            0,
            0,
            &["minecraft:stone", "minecraft:dirt"],
        );
        let b = build_chunk(3700, "minecraft:full", 1, 0, 0, &["minecraft:stone"]);
        let c = build_chunk(3700, "minecraft:features", 2, 0, 0, &["minecraft:stone"]);
        let d = build_chunk(
            3955,
            "minecraft:full",
            3,
            0,
            0,
            &["minecraft:stone", "minecraft:dirt"],
        );
        let region = build_region(&[
            (0, 2, zlib(&a)),
            (1, 1, gzip(&b)),
            (2, 3, c.clone()),
            (3, 4, lz4_framed(&d)),
        ]);
        std::fs::write(ow.join("r.0.0.mca"), &region).unwrap();
        std::fs::write(ow.join("r.5.5.mca"), b"").unwrap(); // zero-byte file
        std::fs::write(
            nether.join("r.-1.0.mca"),
            build_region(&[(31, 2, zlib(&a))]),
        )
        .unwrap();

        let src = AnvilSource::open(&root).unwrap();
        let li = src.level_info();
        assert_eq!(li.level_name.as_deref(), Some("Test World"));
        assert_eq!(li.version_name.as_deref(), Some("1.20.1"));
        assert_eq!(li.data_version, Some(3465));

        let ids: Vec<_> = src.dimensions().iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["minecraft:the_nether", "minecraft:overworld"]);

        assert_eq!(
            src.regions("minecraft:overworld").unwrap(),
            vec![RegionPos { x: 0, z: 0 }]
        );
        assert_eq!(
            src.regions("minecraft:the_nether").unwrap(),
            vec![RegionPos { x: -1, z: 0 }]
        );

        let scan = src
            .scan_region("minecraft:overworld", RegionPos { x: 0, z: 0 })
            .unwrap();
        assert_eq!((scan.present, scan.full, scan.errors), (4, 3, 0));
        assert_eq!(scan.data_versions[&3465], 1);
        assert_eq!(scan.data_versions[&3700], 2);
        assert_eq!(scan.data_versions[&3955], 1);
        assert_eq!(scan.statuses["full"], 3);
        assert_eq!(scan.statuses["features"], 1);

        // Full decode through every codec.
        for (cx, dv) in [(0, 3465), (1, 3700), (2, 3700), (3, 3955)] {
            let col = src
                .read_chunk("minecraft:overworld", ChunkPos { x: cx, z: 0 })
                .unwrap()
                .unwrap();
            assert_eq!(col.data_version, dv);
            assert_eq!(col.sections[0].blocks.get(0).name, "minecraft:stone");
        }
        assert!(src
            .read_chunk("minecraft:overworld", ChunkPos { x: 9, z: 9 })
            .unwrap()
            .is_none());

        // The nether chunk sits at local index 31 of region (-1, 0) -> chunk (-1, 0).
        assert!(
            src.scan_region("minecraft:the_nether", RegionPos { x: -1, z: 0 })
                .unwrap()
                .present
                == 1
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_chunks_are_counted_not_fatal() {
        let root = tmp("corrupt");
        let ow = root.join("region");
        std::fs::create_dir_all(&ow).unwrap();
        let good = build_chunk(3465, "minecraft:full", 0, 0, 0, &["minecraft:stone"]);
        let region = build_region(&[(0, 2, zlib(&good)), (1, 2, b"not zlib data".to_vec())]);
        std::fs::write(ow.join("r.0.0.mca"), region).unwrap();
        let src = AnvilSource::open(&root).unwrap();
        let scan = src
            .scan_region("minecraft:overworld", RegionPos { x: 0, z: 0 })
            .unwrap();
        assert_eq!((scan.present, scan.full, scan.errors), (2, 1, 1));
        assert_eq!(scan.error_samples.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_non_world() {
        let root = tmp("empty");
        assert!(AnvilSource::open(&root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
