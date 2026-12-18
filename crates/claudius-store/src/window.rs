//! A Y window of a stored day: what a layer or range view needs, and a content key for it.

use crate::source::{Blobs, StoreSource};
use claudius_core::{ChunkPos, Error, RegionPos};
use claudius_world::{ChunkColumn, ChunkSource, DimensionInfo, RegionScan};
use std::sync::Arc;

/// Sections `lo..=hi` (section Y) of a day. Other sections are neither read nor decoded.
pub struct Window<'a> {
    src: &'a StoreSource,
    lo: i32,
    hi: i32,
}

fn fail(e: impl std::fmt::Display) -> Error {
    Error::World(format!("block store: {e}"))
}

impl StoreSource {
    /// The sections that hold blocks `y_min..=y_max`.
    pub fn window(&self, y_min: i32, y_max: i32) -> Window<'_> {
        Window {
            src: self,
            lo: y_min.div_euclid(16),
            hi: y_max.div_euclid(16),
        }
    }
}

impl Window<'_> {
    fn holds(&self, sy: i8) -> bool {
        (self.lo..=self.hi).contains(&i32::from(sy))
    }

    /// Identifies the content of a region inside the window, whatever the day. `None` if the
    /// day has no such region.
    pub fn key(&self, dimension: &str, region: RegionPos) -> anyhow::Result<Option<[u8; 32]>> {
        let src = self.src;
        let Some(id) = src.region_id(dimension, region)? else {
            return Ok(None);
        };
        let memo = (id, self.lo, self.hi);
        if let Some(k) = src.shared.get_key(&memo)? {
            return Ok(Some(k));
        }

        let key = if self.hi - self.lo >= 15 {
            // Wide / full-height view: O(1) hash from the content-addressed region digest.
            let region_hash = src.shared.region_hash(id)?;
            let mut h = blake3::Hasher::new();
            h.update(b"win_full1");
            h.update(&self.lo.to_le_bytes());
            h.update(&self.hi.to_le_bytes());
            h.update(&region_hash);
            *h.finalize().as_bytes()
        } else {
            let cols = src.region_data(id)?;
            src.shared.prefetch_columns(&cols)?;
            let mut h = blake3::Hasher::new();
            for (i, &col) in cols.iter().enumerate() {
                if col == 0 {
                    continue;
                }
                for &(y, section) in src.column(col)?.iter() {
                    if self.holds(y) {
                        h.update(&(i as u16).to_le_bytes());
                        h.update(&[y as u8]);
                        h.update(&section.to_le_bytes());
                    }
                }
            }
            *h.finalize().as_bytes()
        };

        src.shared.put_key(memo, key)?;
        Ok(Some(key))
    }

    fn blobs(&self, col: u32) -> anyhow::Result<Blobs> {
        let list: Arc<Vec<(i8, u32)>> = self.src.column(col)?;
        list.iter()
            .filter(|(y, _)| self.holds(*y))
            .map(|&(y, id)| Ok((y, self.src.section_blob(id)?)))
            .collect()
    }
}

impl ChunkSource for Window<'_> {
    fn dimensions(&self) -> &[DimensionInfo] {
        self.src.dimensions()
    }

    fn regions(&self, dimension: &str) -> claudius_core::Result<Vec<RegionPos>> {
        self.src.regions(dimension)
    }

    fn scan_region(&self, dimension: &str, region: RegionPos) -> claudius_core::Result<RegionScan> {
        self.src.scan_region(dimension, region)
    }

    fn read_chunk(
        &self,
        dimension: &str,
        chunk: ChunkPos,
    ) -> claudius_core::Result<Option<ChunkColumn>> {
        let local = (chunk.z.rem_euclid(32) * 32 + chunk.x.rem_euclid(32)) as usize;
        let Some(id) = self
            .src
            .region_id(dimension, chunk.region())
            .map_err(fail)?
        else {
            return Ok(None);
        };
        let col = self.src.region_data(id).map_err(fail)?[local];
        if col == 0 {
            return Ok(None);
        }
        let blobs = self.blobs(col).map_err(fail)?;
        self.src.chunk(chunk, blobs).map(Some).map_err(fail)
    }

    fn for_each_chunk(
        &self,
        dimension: &str,
        region: RegionPos,
        f: &mut dyn FnMut(ChunkColumn),
    ) -> claudius_core::Result<u32> {
        let Some(id) = self.src.region_id(dimension, region).map_err(fail)? else {
            return Ok(0);
        };
        let cols = self.src.region_data(id).map_err(fail)?;
        self.src.shared.prefetch_columns(&cols).map_err(fail)?;

        let mut chunk_sections: Vec<(usize, Vec<(i8, u32)>)> = Vec::with_capacity(1024);
        let mut needed_sections: Vec<u32> = Vec::new();
        for (i, &col) in cols.iter().enumerate() {
            if col == 0 {
                continue;
            }
            let list = self.src.column(col).map_err(fail)?;
            let mut wanted = Vec::new();
            for &(y, sec_id) in list.iter() {
                if self.holds(y) {
                    wanted.push((y, sec_id));
                    needed_sections.push(sec_id);
                }
            }
            chunk_sections.push((i, wanted));
        }

        let section_map = self
            .src
            .shared
            .load_sections_batch(&needed_sections)
            .map_err(fail)?;

        let mut errors = 0;
        for (i, wanted) in chunk_sections {
            let mut blobs = Vec::with_capacity(wanted.len());
            let mut missing_blob = false;
            for (y, sec_id) in wanted {
                if let Some(blob) = section_map.get(&sec_id) {
                    blobs.push((y, blob.clone()));
                } else {
                    missing_blob = true;
                    break;
                }
            }
            if missing_blob {
                errors += 1;
                continue;
            }
            match self.src.chunk(region.chunk_at(i), blobs) {
                Ok(c) => f(c),
                Err(_) => errors += 1,
            }
        }
        Ok(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ingest, IngestOptions, SharedStore, OVERWORLD};
    use std::collections::{HashMap, HashSet};
    use std::fs;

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
        b.push(10);
        push_str(&mut b, "");
        push_named_int(&mut b, "DataVersion", 3465);
        push_named_str(&mut b, "Status", "minecraft:full");
        push_named_int(&mut b, "xPos", 0);
        push_named_int(&mut b, "zPos", 0);
        push_named_int(&mut b, "yPos", -4);
        b.push(9);
        push_str(&mut b, "sections");
        b.push(10);
        b.extend(1i32.to_be_bytes());
        b.push(1);
        push_str(&mut b, "Y");
        b.push(0);
        b.push(10);
        push_str(&mut b, "block_states");
        b.push(9);
        push_str(&mut b, "palette");
        b.push(10);
        b.extend(1i32.to_be_bytes());
        push_named_str(&mut b, "Name", block_name);
        b.push(0);
        b.push(0);
        b.push(10);
        push_str(&mut b, "biomes");
        b.push(9);
        push_str(&mut b, "palette");
        b.push(8);
        b.extend(1i32.to_be_bytes());
        push_str(&mut b, "minecraft:plains");
        b.push(0);
        b.push(0);
        b.push(0);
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
        mca[8196] = 3;
        mca[8197..8197 + nbt.len()].copy_from_slice(&nbt);
        mca
    }

    #[test]
    fn shared_store_shares_keys_and_batches_chunks() {
        let dir = std::env::temp_dir().join(format!(
            "claudius-shared-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = dir.join("soho");
        let store = dir.join("store");
        let world = dir.join("world");
        fs::create_dir_all(world.join("region")).unwrap();
        fs::write(world.join("level.dat"), b"test").unwrap();
        fs::write(
            world.join("region/r.0.0.mca"),
            minimal_region_bytes("minecraft:stone"),
        )
        .unwrap();

        soho::init(&repo).unwrap();
        soho::backup_snapshot(
            &repo,
            &world,
            "Day_01".to_string(),
            soho::BackupMode::Zstd,
            None,
            &mut |_, _| {},
        )
        .unwrap();
        soho::backup_snapshot(
            &repo,
            &world,
            "Day_02".to_string(),
            soho::BackupMode::Zstd,
            None,
            &mut |_, _| {},
        )
        .unwrap();
        fs::write(
            world.join("region/r.0.0.mca"),
            minimal_region_bytes("minecraft:granite"),
        )
        .unwrap();
        soho::backup_snapshot(
            &repo,
            &world,
            "Day_03".to_string(),
            soho::BackupMode::Zstd,
            None,
            &mut |_, _| {},
        )
        .unwrap();

        let opts = IngestOptions {
            soho: repo,
            store: store.clone(),
            days: None,
            snapshots: Some(HashSet::from([
                "Day_01".to_string(),
                "Day_02".to_string(),
                "Day_03".to_string(),
            ])),
        };
        ingest(&opts, |_| {}).unwrap();

        let shared = SharedStore::open(&store).unwrap();
        let s1 = StoreSource::open_shared(Arc::clone(&shared), 1).unwrap();
        let s2 = StoreSource::open_shared(Arc::clone(&shared), 2).unwrap();
        let s3 = StoreSource::open_shared(Arc::clone(&shared), 3).unwrap();
        let reg = RegionPos { x: 0, z: 0 };

        // Wide window fast path shares keys across unchanged days and distinguishes changed days & heights
        let k1 = s1.window(-64, 319).key(OVERWORLD, reg).unwrap().unwrap();
        let k2 = s2.window(-64, 319).key(OVERWORLD, reg).unwrap().unwrap();
        let k3 = s3.window(-64, 319).key(OVERWORLD, reg).unwrap().unwrap();
        let k1_other_y = s1.window(0, 255).key(OVERWORLD, reg).unwrap().unwrap();
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k1_other_y);

        // Narrow window matches across identical days
        let n1 = s1.window(0, 15).key(OVERWORLD, reg).unwrap().unwrap();
        let n2 = s2.window(0, 15).key(OVERWORLD, reg).unwrap().unwrap();
        let n3 = s3.window(0, 15).key(OVERWORLD, reg).unwrap().unwrap();
        assert_eq!(n1, n2);
        assert_ne!(n1, n3);

        // Batched for_each_chunk matches read_chunk
        let mut batched: HashMap<(i32, i32), String> = HashMap::new();
        let errors = s1
            .window(-64, 319)
            .for_each_chunk(OVERWORLD, reg, &mut |c| {
                let name = c.sections[0].blocks.get(0).name.clone();
                batched.insert((c.x, c.z), name);
            })
            .unwrap();
        assert_eq!(errors, 0);
        assert_eq!(batched.len(), 1);
        let direct = s1
            .window(-64, 319)
            .read_chunk(OVERWORLD, ChunkPos { x: 0, z: 0 })
            .unwrap()
            .unwrap();
        assert_eq!(
            batched.get(&(0, 0)).map(String::as_str),
            Some(direct.sections[0].blocks.get(0).name.as_str())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
