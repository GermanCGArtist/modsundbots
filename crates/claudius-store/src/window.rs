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
        if let Some(k) = src.keys.lock().map_err(fail)?.get(&memo) {
            return Ok(Some(*k));
        }
        let cols = src.region_data(id)?;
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
        let key = *h.finalize().as_bytes();
        src.keys.lock().map_err(fail)?.insert(memo, key);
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
        let mut errors = 0;
        for (i, &col) in cols.iter().enumerate() {
            if col == 0 {
                continue;
            }
            match self
                .blobs(col)
                .and_then(|b| self.src.chunk(region.chunk_at(i), b))
            {
                Ok(c) => f(c),
                Err(_) => errors += 1,
            }
        }
        Ok(errors)
    }
}
