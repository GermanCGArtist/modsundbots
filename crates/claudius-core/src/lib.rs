//! Shared types for Claudius: positions and the common error type.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid NBT: {0}")]
    Nbt(String),
    /// Input ended early. Expected when probing only a prefix of a chunk.
    #[error("data ended unexpectedly")]
    Truncated,
    #[error("invalid region file: {0}")]
    Region(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("invalid world: {0}")]
    World(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Region coordinates (one `r.<x>.<z>.mca` file = 32x32 chunks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RegionPos {
    pub x: i32,
    pub z: i32,
}

impl RegionPos {
    /// Parse `r.<x>.<z>.mca` (also accepts `.mcr`-less names; only `.mca` is valid).
    pub fn parse_file_name(name: &str) -> Option<Self> {
        let stem = name.strip_suffix(".mca")?;
        let mut it = stem.split('.');
        if it.next()? != "r" {
            return None;
        }
        let x = it.next()?.parse().ok()?;
        let z = it.next()?.parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Some(Self { x, z })
    }

    pub fn file_name(self) -> String {
        format!("r.{}.{}.mca", self.x, self.z)
    }

    /// Absolute chunk position of the chunk at local index `idx` (0..1024).
    pub fn chunk_at(self, idx: usize) -> ChunkPos {
        ChunkPos {
            x: self.x * 32 + (idx & 31) as i32,
            z: self.z * 32 + (idx >> 5) as i32,
        }
    }
}

/// Absolute chunk coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkPos {
    pub x: i32,
    pub z: i32,
}

impl ChunkPos {
    pub fn region(self) -> RegionPos {
        RegionPos {
            x: self.x >> 5,
            z: self.z >> 5,
        }
    }

    /// Index into the 1024-entry region header.
    pub fn local_index(self) -> usize {
        ((self.x & 31) + (self.z & 31) * 32) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_names() {
        assert_eq!(
            RegionPos::parse_file_name("r.-1.12.mca"),
            Some(RegionPos { x: -1, z: 12 })
        );
        assert_eq!(RegionPos::parse_file_name("r.1.2.mcr"), None);
        assert_eq!(RegionPos::parse_file_name("r.1.mca"), None);
        assert_eq!(RegionPos::parse_file_name("c.1.2.mcc"), None);
    }

    #[test]
    fn chunk_index_roundtrip() {
        for &(cx, cz) in &[(0, 0), (-1, -1), (31, 31), (-33, 40), (100, -7)] {
            let c = ChunkPos { x: cx, z: cz };
            assert_eq!(c.region().chunk_at(c.local_index()), c);
        }
    }
}
