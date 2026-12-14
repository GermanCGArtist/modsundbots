//! Memory-mapped Anvil region files (`r.<x>.<z>.mca`).

use crate::compression::{decompress, Compression};
use claudius_core::{ChunkPos, Error, RegionPos, Result};
use memmap2::Mmap;
use std::fs::File;
use std::path::{Path, PathBuf};

const SECTOR: usize = 4096;
const HEADER: usize = 2 * SECTOR;
/// Bit set on the compression byte when the payload lives in a `c.<x>.<z>.mcc` file.
const EXTERNAL_FLAG: u8 = 0x80;

#[derive(Debug, Clone, Copy)]
pub struct ChunkSlot {
    /// Offset in 4 KiB sectors from the start of the file; 0 means "not present".
    pub offset: u32,
    pub sectors: u8,
    /// Last-modified time in seconds since the epoch.
    pub timestamp: u32,
}

impl ChunkSlot {
    pub fn is_present(&self) -> bool {
        self.offset != 0 && self.sectors != 0
    }
}

pub struct RegionFile {
    map: Mmap,
    dir: PathBuf,
    pub pos: RegionPos,
}

impl RegionFile {
    /// Open a region file. Returns `Ok(None)` for files too small to hold a header
    /// (zero-byte region files are common and simply mean "no chunks").
    pub fn open(path: &Path) -> Result<Option<Self>> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let pos = RegionPos::parse_file_name(name)
            .ok_or_else(|| Error::Region(format!("not a region file name: {name}")))?;
        let file = File::open(path)?;
        if file.metadata()?.len() < HEADER as u64 {
            return Ok(None);
        }
        // SAFETY: the map is read-only; the world is expected not to be modified
        // while Claudius reads it (offline worlds only, see DESIGN.md).
        let map = unsafe { Mmap::map(&file)? };
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        Ok(Some(Self { map, dir, pos }))
    }

    pub fn slot(&self, idx: usize) -> ChunkSlot {
        debug_assert!(idx < 1024);
        let e = u32::from_be_bytes(self.map[idx * 4..idx * 4 + 4].try_into().unwrap());
        let t = SECTOR + idx * 4;
        ChunkSlot {
            offset: e >> 8,
            sectors: (e & 0xFF) as u8,
            timestamp: u32::from_be_bytes(self.map[t..t + 4].try_into().unwrap()),
        }
    }

    /// Indices (0..1024) of chunks that have a header entry.
    pub fn present_indices(&self) -> impl Iterator<Item = usize> + '_ {
        (0..1024).filter(|&i| self.slot(i).is_present())
    }

    /// Raw (still compressed) payload of chunk `idx`, or `None` if absent.
    fn raw(&self, idx: usize) -> Result<Option<(Compression, std::borrow::Cow<'_, [u8]>)>> {
        let slot = self.slot(idx);
        if !slot.is_present() {
            return Ok(None);
        }
        let start = slot.offset as usize * SECTOR;
        if start < HEADER || start + 5 > self.map.len() {
            return Err(Error::Region(format!("chunk {idx} offset outside file")));
        }
        let len = u32::from_be_bytes(self.map[start..start + 4].try_into().unwrap()) as usize;
        if len == 0 {
            return Ok(None);
        }
        let comp_byte = self.map[start + 4];
        let external = comp_byte & EXTERNAL_FLAG != 0;
        let kind = Compression::from_id(comp_byte & !EXTERNAL_FLAG)?;
        if external {
            let c = self.pos.chunk_at(idx);
            let path = self.dir.join(format!("c.{}.{}.mcc", c.x, c.z));
            let data = std::fs::read(&path).map_err(|e| {
                Error::Region(format!("external chunk file {}: {e}", path.display()))
            })?;
            return Ok(Some((kind, std::borrow::Cow::Owned(data))));
        }
        // `len` counts the compression byte.
        let end = start + 4 + len;
        if end > self.map.len() || 4 + len > slot.sectors as usize * SECTOR {
            return Err(Error::Region(format!(
                "chunk {idx} length {len} exceeds its sectors or the file"
            )));
        }
        Ok(Some((
            kind,
            std::borrow::Cow::Borrowed(&self.map[start + 5..end]),
        )))
    }

    /// Compression and still compressed payload of chunk `idx`, reading the external `.mcc`
    /// file if there is one.
    pub fn compressed_chunk(&self, idx: usize) -> Result<Option<(Compression, Vec<u8>)>> {
        Ok(self
            .raw(idx)?
            .map(|(kind, data)| (kind, data.into_owned())))
    }

    /// Fully decompressed chunk NBT, or `None` if the chunk is absent.
    pub fn read_chunk(&self, idx: usize) -> Result<Option<Vec<u8>>> {
        match self.raw(idx)? {
            None => Ok(None),
            Some((kind, data)) => decompress(kind, &data, None).map(Some),
        }
    }

    /// Chunk `idx` exactly as stored (still compressed), for copying chunks between files.
    /// Chunks kept in external `.mcc` files are not supported here.
    pub fn stored_chunk(&self, idx: usize) -> Result<Option<StoredChunk>> {
        let slot = self.slot(idx);
        match self.raw(idx)? {
            None => Ok(None),
            Some((kind, data)) => {
                // `raw` has already checked that this offset lies inside the file.
                let start = slot.offset as usize * SECTOR;
                if self.map[start + 4] & EXTERNAL_FLAG != 0 {
                    return Err(Error::Unsupported(
                        "chunk stored in an external .mcc file".into(),
                    ));
                }
                Ok(Some(StoredChunk {
                    compression: kind.id(),
                    payload: data.into_owned(),
                    timestamp: slot.timestamp,
                }))
            }
        }
    }

    pub fn chunk_pos(&self, idx: usize) -> ChunkPos {
        self.pos.chunk_at(idx)
    }
}

/// A chunk as stored in a region file: compression id plus the compressed bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredChunk {
    pub compression: u8,
    pub payload: Vec<u8>,
    /// Last-modified time from the region header (seconds since the epoch).
    pub timestamp: u32,
}

/// Assemble a region file from `(local index 0..1024, chunk)` pairs. Used to cut small
/// fixtures out of big worlds; chunks keep their local index, so their coordinates stay valid.
pub fn write_region(chunks: &[(usize, StoredChunk)]) -> Result<Vec<u8>> {
    let mut out = vec![0u8; HEADER];
    let mut next_sector = 2usize;
    for (idx, c) in chunks {
        if *idx >= 1024 {
            return Err(Error::Region(format!("chunk index {idx} out of range")));
        }
        if out[idx * 4..idx * 4 + 4] != [0, 0, 0, 0] {
            return Err(Error::Region(format!("chunk index {idx} given twice")));
        }
        let total = 4 + 1 + c.payload.len();
        let sectors = total.div_ceil(SECTOR);
        if sectors > 255 {
            return Err(Error::Region(format!(
                "chunk {idx} needs {sectors} sectors (maximum 255)"
            )));
        }
        let entry = ((next_sector as u32) << 8) | sectors as u32;
        out[idx * 4..idx * 4 + 4].copy_from_slice(&entry.to_be_bytes());
        out[SECTOR + idx * 4..SECTOR + idx * 4 + 4].copy_from_slice(&c.timestamp.to_be_bytes());
        // Append (the header is already in `out`); the payload area starts at sector 2.
        out.extend(((c.payload.len() + 1) as u32).to_be_bytes());
        out.push(c.compression);
        out.extend_from_slice(&c.payload);
        out.resize(out.len() + (sectors * SECTOR - total), 0);
        next_sector += sectors;
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;

    /// Assemble a region file in memory. Each entry is (local index, compression byte, payload).
    pub fn build_region(chunks: &[(usize, u8, Vec<u8>)]) -> Vec<u8> {
        let mut header = vec![0u8; HEADER];
        let mut body: Vec<u8> = Vec::new();
        let mut next_sector = 2u32;
        for (idx, comp, payload) in chunks {
            let total = 4 + 1 + payload.len();
            let sectors = total.div_ceil(SECTOR) as u32;
            let entry = (next_sector << 8) | sectors;
            header[idx * 4..idx * 4 + 4].copy_from_slice(&entry.to_be_bytes());
            header[SECTOR + idx * 4..SECTOR + idx * 4 + 4]
                .copy_from_slice(&1_700_000_000u32.to_be_bytes());
            body.extend(((payload.len() + 1) as u32).to_be_bytes());
            body.push(*comp);
            body.extend(payload);
            body.resize(body.len() + (sectors as usize * SECTOR - total), 0);
            next_sector += sectors;
        }
        header.extend(body);
        header
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read_back() {
        let chunks = vec![
            (
                3usize,
                StoredChunk {
                    compression: 2,
                    payload: vec![7; 100],
                    timestamp: 11,
                },
            ),
            (
                1000,
                StoredChunk {
                    compression: 3,
                    payload: vec![9; 9000],
                    timestamp: 22,
                },
            ),
        ];
        let bytes = write_region(&chunks).unwrap();
        assert_eq!(bytes.len() % SECTOR, 0);
        let path = std::env::temp_dir().join(format!("claudius-rw-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let file_path = path.join("r.2.-1.mca");
        std::fs::write(&file_path, &bytes).unwrap();

        let f = RegionFile::open(&file_path).unwrap().unwrap();
        assert_eq!(f.present_indices().collect::<Vec<_>>(), vec![3, 1000]);
        for (idx, c) in &chunks {
            assert_eq!(f.stored_chunk(*idx).unwrap().as_ref(), Some(c));
        }
        assert!(f.stored_chunk(4).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn write_rejects_bad_input() {
        let c = StoredChunk {
            compression: 2,
            payload: vec![0; 10],
            timestamp: 0,
        };
        assert!(write_region(&[(1024, c.clone())]).is_err());
        assert!(write_region(&[(5, c.clone()), (5, c.clone())]).is_err());
        let huge = StoredChunk {
            compression: 2,
            payload: vec![0; 256 * SECTOR],
            timestamp: 0,
        };
        assert!(write_region(&[(0, huge)]).is_err());
    }
}
