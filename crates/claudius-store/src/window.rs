//! A Y window of a stored day: what a layer or range view needs, and a content key for it.

use crate::source::{column_of, Blobs, StoreSource};
use claudius_core::{ChunkPos, Error, RegionPos};
use claudius_world::{ChunkColumn, ChunkSource, DimensionInfo, RegionScan, Section};
use std::collections::HashMap;
use std::sync::Arc;

/// `(section Y, section id)` pairs of one chunk.
type SectionIds = Vec<(i8, u32)>;

/// Sections `lo..=hi` (section Y) of a day. Other sections are neither read nor decoded.
pub struct Window<'a> {
    src: &'a StoreSource,
    lo: i32,
    hi: i32,
}

/// Sections of a chunk read at first when looking from above; the next steps take twice as many
/// each. Most chunks show their ground within these.
const FIRST_SECTIONS: usize = 3;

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

    /// The chunks of a region (index in the region) with their `(section Y, section id)` inside
    /// the window.
    fn region_sections(
        &self,
        dimension: &str,
        region: RegionPos,
    ) -> anyhow::Result<Vec<(usize, SectionIds)>> {
        let Some(id) = self.src.region_id(dimension, region)? else {
            return Ok(Vec::new());
        };
        let cols = self.src.region_data(id)?;
        self.src.shared.prefetch_columns(&cols)?;
        cols.iter()
            .enumerate()
            .filter(|(_, &col)| col != 0)
            .map(|(i, &col)| {
                let list = self.src.column(col)?;
                let wanted = list.iter().filter(|(y, _)| self.holds(*y)).copied();
                Ok((i, wanted.collect()))
            })
            .collect()
    }

    fn decode(
        &self,
        list: &[(i8, u32)],
        blobs: &HashMap<u32, Vec<u8>>,
    ) -> anyhow::Result<Vec<Section>> {
        let found = list
            .iter()
            .map(|(y, id)| Some((*y, blobs.get(id)?.as_slice())))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| anyhow::anyhow!("a section is missing"))?;
        self.src.sections(found.into_iter())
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
        let chunks = self.region_sections(dimension, region).map_err(fail)?;
        let ids: Vec<u32> = chunks.iter().flat_map(|c| &c.1).map(|s| s.1).collect();
        let blobs = self.src.shared.load_sections_batch(&ids).map_err(fail)?;
        let mut errors = 0;
        for (i, list) in chunks {
            match self.decode(&list, &blobs) {
                Ok(sections) => f(column_of(region.chunk_at(i), sections)),
                Err(_) => errors += 1,
            }
        }
        Ok(errors)
    }

    fn for_each_chunk_from_top(
        &self,
        dimension: &str,
        region: RegionPos,
        f: &mut dyn FnMut(&ChunkColumn, bool) -> bool,
    ) -> claudius_core::Result<u32> {
        // Chunks still looked at: what was decoded of them, and the sections below that.
        let mut open: Vec<(ChunkColumn, SectionIds)> = self
            .region_sections(dimension, region)
            .map_err(fail)?
            .into_iter()
            .map(|(i, mut list)| {
                list.sort_unstable_by_key(|s| s.0);
                (column_of(region.chunk_at(i), Vec::new()), list)
            })
            .collect();
        let mut errors = 0;
        let mut take = FIRST_SECTIONS;
        while !open.is_empty() {
            // The lists ascend, so the next sections down are at their ends.
            let cut = |list: &[(i8, u32)]| list.len().saturating_sub(take);
            let ids: Vec<u32> = open
                .iter()
                .flat_map(|(_, list)| &list[cut(list)..])
                .map(|s| s.1)
                .collect();
            let blobs = self.src.shared.load_sections_batch(&ids).map_err(fail)?;
            open.retain_mut(|(chunk, list)| {
                let next = list.split_off(cut(list));
                match self.decode(&next, &blobs) {
                    Ok(sections) => chunk.sections.extend(sections),
                    Err(_) => {
                        errors += 1;
                        return false;
                    }
                }
                let last = list.is_empty();
                !f(chunk, last) && !last
            });
            take *= 2;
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

    fn minimal_nbt_chunk(block_name: &str, sections: u8) -> Vec<u8> {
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
        b.extend(i32::from(sections).to_be_bytes());
        for y in 0..sections {
            b.push(1);
            push_str(&mut b, "Y");
            b.push(y);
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
        }
        b.push(0);
        b
    }

    fn minimal_region_bytes(block_name: &str, sections: u8) -> Vec<u8> {
        let nbt = minimal_nbt_chunk(block_name, sections);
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
            minimal_region_bytes("minecraft:stone", 11),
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
            minimal_region_bytes("minecraft:granite", 11),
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

        // From the top: the same chunk with more and more sections, until it is complete ...
        let mut steps = Vec::new();
        let errors = s1
            .window(-64, 319)
            .for_each_chunk_from_top(OVERWORLD, reg, &mut |c, last| {
                let mut ys: Vec<i8> = c.sections.iter().map(|s| s.y).collect();
                ys.sort_unstable();
                steps.push((ys, last));
                false
            })
            .unwrap();
        assert_eq!(errors, 0);
        assert_eq!(
            steps,
            [
                ((8..11).collect(), false),
                ((2..11).collect(), false),
                ((0..11).collect::<Vec<i8>>(), true)
            ]
        );
        // ... or has shown enough. The window still limits what is read.
        let mut steps = Vec::new();
        s1.window(0, 79)
            .for_each_chunk_from_top(OVERWORLD, reg, &mut |c, last| {
                steps.push((c.sections.iter().map(|s| s.y).collect::<Vec<_>>(), last));
                true
            })
            .unwrap();
        assert_eq!(steps, [(vec![2, 3, 4], false)]);

        let _ = fs::remove_dir_all(&dir);
    }
}
