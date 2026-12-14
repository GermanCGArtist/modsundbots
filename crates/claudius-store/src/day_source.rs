//! Where one day's region files come from: a Soho snapshot or a world folder.
//!
//! Both identify a region file by the BLAKE3 of its bytes, so the store's memo of decoded
//! files is shared between them.

use anyhow::{anyhow, bail, ensure, Context, Result};
use claudius_world::compression::{decompress, Compression};
use claudius_world::RegionFile;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) struct SourceFile<'a> {
    pub name: &'a str,
    pub size: u64,
    pub digest: [u8; 32],
}

pub(crate) trait DaySource: Sync {
    type Chunk: Send + Sync;

    /// Every file that may matter, `/`-separated.
    fn files(&self) -> Vec<SourceFile<'_>>;
    /// The chunks of one region file, without decompressing them.
    fn region_chunks(&self, region: &str) -> Result<Vec<Self::Chunk>>;
    /// Header slot: `local_x + 32 * local_z`.
    fn slot(chunk: &Self::Chunk) -> u16;
    /// Identifies the chunk's stored bytes.
    fn key(chunk: &Self::Chunk) -> &[u8; 32];
    /// Uncompressed NBT of a chunk.
    fn chunk_nbt(&self, region: &str, chunk: &Self::Chunk) -> Result<Vec<u8>>;
}

impl DaySource for soho::Snapshot<'_> {
    type Chunk = soho::ChunkRef;

    fn files(&self) -> Vec<SourceFile<'_>> {
        soho::Snapshot::files(self)
            .map(|f| SourceFile {
                name: f.name,
                size: f.size,
                digest: f.digest,
            })
            .collect()
    }

    fn region_chunks(&self, region: &str) -> Result<Vec<soho::ChunkRef>> {
        soho::Snapshot::region_chunks(self, region)
    }

    fn slot(chunk: &soho::ChunkRef) -> u16 {
        chunk.slot
    }

    fn key(chunk: &soho::ChunkRef) -> &[u8; 32] {
        &chunk.key
    }

    fn chunk_nbt(&self, region: &str, chunk: &soho::ChunkRef) -> Result<Vec<u8>> {
        soho::Snapshot::chunk_nbt(self, region, chunk)
    }
}

/// An unpacked world (or a folder holding one).
pub(crate) struct WorldDir {
    root: PathBuf,
    files: Vec<(String, u64, [u8; 32])>,
}

pub(crate) struct DirChunk {
    slot: u16,
    key: [u8; 32],
    payload: Result<(Compression, Vec<u8>), String>,
}

/// Largest uncompressed chunk accepted.
const NBT_LIMIT: usize = 64 << 20;

impl WorldDir {
    /// List and hash the region files under `root`. Links are not followed.
    pub fn scan(root: &Path) -> Result<Self> {
        ensure!(root.is_dir(), "{} is not a folder", root.display());
        let mut files = Vec::new();
        let mut todo = vec![(root.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = todo.pop() {
            let entries =
                fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))?;
            for entry in entries {
                let entry = entry?;
                let kind = entry.file_type()?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let relative = format!("{prefix}{name}");
                if kind.is_dir() {
                    todo.push((entry.path(), format!("{relative}/")));
                } else if kind.is_file() && name.ends_with(".mca") && prefix.ends_with("region/") {
                    let bytes = fs::read(entry.path())
                        .with_context(|| format!("read {}", entry.path().display()))?;
                    let digest = *blake3::hash(&bytes).as_bytes();
                    files.push((relative, bytes.len() as u64, digest));
                }
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Self {
            root: root.to_path_buf(),
            files,
        })
    }
}

impl DaySource for WorldDir {
    type Chunk = DirChunk;

    fn files(&self) -> Vec<SourceFile<'_>> {
        self.files
            .iter()
            .map(|(name, size, digest)| SourceFile {
                name,
                size: *size,
                digest: *digest,
            })
            .collect()
    }

    fn region_chunks(&self, region: &str) -> Result<Vec<DirChunk>> {
        let Some(file) = RegionFile::open(&self.root.join(region))? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for idx in 0..1024 {
            let mut hasher = blake3::Hasher::new();
            let payload = match file.compressed_chunk(idx) {
                Ok(Some((kind, data))) => {
                    hasher.update(&[kind.id()]);
                    hasher.update(&data);
                    Ok((kind, data))
                }
                Ok(None) => continue,
                // One damaged chunk must not lose the rest of the region.
                Err(e) => {
                    hasher.update(format!("damaged {region} {idx}").as_bytes());
                    Err(e.to_string())
                }
            };
            out.push(DirChunk {
                slot: idx as u16,
                key: *hasher.finalize().as_bytes(),
                payload,
            });
        }
        Ok(out)
    }

    fn slot(chunk: &DirChunk) -> u16 {
        chunk.slot
    }

    fn key(chunk: &DirChunk) -> &[u8; 32] {
        &chunk.key
    }

    fn chunk_nbt(&self, _region: &str, chunk: &DirChunk) -> Result<Vec<u8>> {
        let (kind, data) = chunk.payload.as_ref().map_err(|e| anyhow!(e.clone()))?;
        let nbt = decompress(*kind, data, Some(NBT_LIMIT + 1))?;
        if nbt.is_empty() || nbt.len() > NBT_LIMIT {
            bail!("invalid NBT size");
        }
        Ok(nbt)
    }
}
