//! World access for Claudius (DESIGN.md 5.1).
//!
//! Nothing outside this crate should know about NBT or on-disk chunk layout.
//! The one deliberate exception is the per-chunk `data_version` number, which
//! `claudius info` reports and which the design requires to be tracked per chunk.

pub mod anvil;
pub mod chunk;
pub mod compression;
pub mod nbt;
pub mod region;

pub use anvil::{AnvilSource, DimensionInfo, LevelInfo, RegionScan};
pub use chunk::{BlockState, ChunkColumn, Paletted, Section};
pub use region::RegionFile;

use claudius_core::{ChunkPos, RegionPos, Result};

/// Source of decoded chunk columns. `AnvilSource` is the Java implementation;
/// a Bedrock (LevelDB) source can follow later without touching other crates.
pub trait ChunkSource: Send + Sync {
    fn dimensions(&self) -> &[DimensionInfo];

    /// Non-empty region files of a dimension, sorted.
    fn regions(&self, dimension: &str) -> Result<Vec<RegionPos>>;

    /// Cheap census of one region: which chunks exist, which are fully generated,
    /// and their `DataVersion`s. Does not decode block data.
    fn scan_region(&self, dimension: &str, region: RegionPos) -> Result<RegionScan>;

    /// Fully decode one chunk. `None` if it does not exist.
    fn read_chunk(&self, dimension: &str, chunk: ChunkPos) -> Result<Option<ChunkColumn>>;

    /// Decode every chunk of a region one at a time and hand it to `f`.
    /// Returns the number of chunks that failed to decode (they are skipped).
    /// Streaming keeps memory flat: a whole decoded region would be hundreds of MB.
    fn for_each_chunk(
        &self,
        dimension: &str,
        region: RegionPos,
        f: &mut dyn FnMut(ChunkColumn),
    ) -> Result<u32> {
        let mut errors = 0;
        for idx in 0..1024 {
            match self.read_chunk(dimension, region.chunk_at(idx)) {
                Ok(Some(c)) => f(c),
                Ok(None) => {}
                Err(_) => errors += 1,
            }
        }
        Ok(errors)
    }

    /// Like [`ChunkSource::for_each_chunk`], for looking at chunks from above. A source may hand
    /// over only the upper sections of a chunk first, with `last` = false: `f` returns whether it
    /// has seen enough, and otherwise gets the same chunk again with more sections. With `last` =
    /// true the chunk is complete.
    fn for_each_chunk_from_top(
        &self,
        dimension: &str,
        region: RegionPos,
        f: &mut dyn FnMut(&ChunkColumn, bool) -> bool,
    ) -> Result<u32> {
        self.for_each_chunk(dimension, region, &mut |c| {
            f(&c, true);
        })
    }
}
