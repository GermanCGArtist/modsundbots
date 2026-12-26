// Read-only library API: snapshots, their files and the chunk records of region files.
// Chunk records are identified by their content, so callers can skip what they have seen.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::index::build_index;
use crate::mapped::map_load;
use crate::restore::{Reader, assemble};
use crate::{Entry, H, LockMode, Snap, Store, hash, lock_repo, lock_repo_with_mode, meta};

/// BLAKE3 of some content.
pub type Hash = [u8; 32];

/// An opened repository. Holds the repository lock until dropped.
pub struct Repo {
    st: Store,
    /// Snapshot id -> generation (position in `st.paths`).
    ids: Vec<(String, usize)>,
    _lock: File,
}

/// One chunk of a region file.
pub struct ChunkRef {
    /// Header slot: `local_x + 32 * local_z`.
    pub slot: u16,
    /// Identifies the chunk's stored bytes, including the external `.mcc` file if there is one.
    pub key: Hash,
    source: Source,
}

enum Source {
    Object(Hash),
    Inline(Vec<u8>),
}

/// One snapshot of the repository.
pub struct Snapshot<'a> {
    reader: Reader<'a>,
    snap: Snap,
    files: HashMap<String, usize>,
}

/// A file or directory of a snapshot (directory names end in `/`).
pub struct FileInfo<'a> {
    pub name: &'a str,
    pub size: u64,
    /// BLAKE3 of the whole file.
    pub digest: Hash,
}

fn record(b: &[u8], slot: usize) -> Option<&[u8]> {
    let w = u32::from_be_bytes(b.get(slot..slot + 4)?.try_into().ok()?) as usize;
    let a = (w >> 8) * 4096;
    if a < 8192 {
        return None;
    }
    let n = u32::from_be_bytes(b.get(a..a + 4)?.try_into().ok()?) as usize;
    b.get(a..a + 4 + n)
}

/// Read one object and check its hash.
fn read_object(reader: &Reader, h: &H) -> Result<Vec<u8>> {
    let part = reader.part(h)?;
    let mut b = vec![0; part.size];
    part.write(&mut b)?;
    ensure!(hash(&b) == *h, "bad object");
    Ok(b)
}

/// For each of the 1024 header slots of a chunked region file, the index of its record in
/// `parts` (0 = no chunk).
fn region_slots(reader: &Reader, parts: &[H]) -> Result<Box<[u16; 1024]>> {
    let head = read_object(reader, &parts[0])?;
    ensure!(head.len() == 8192, "invalid region header");
    let mut offsets = HashMap::new();
    let mut pos = 8192usize;
    for (i, h) in parts.iter().enumerate().skip(1) {
        if pos.is_multiple_of(4096) {
            offsets.insert(pos, i as u16);
        }
        pos += reader.st.locate(h)?.1.orig as usize;
    }
    let mut slots = Box::new([0; 1024]);
    for (i, p) in head[..4096].as_chunks::<4>().0.iter().enumerate() {
        let off = (u32::from_be_bytes(*p) >> 8) as usize * 4096;
        if off != 0 {
            slots[i] = *offsets.get(&off).context("missing chunk offset")?;
        }
    }
    Ok(slots)
}

/// Uncompressed NBT of one chunk record (`[length][codec][data]`). `mcc` is the content of the
/// external file, for records that point to one.
fn record_nbt(record: &[u8], mcc: Option<&[u8]>) -> Result<Vec<u8>> {
    ensure!(
        record.len() >= 5
            && u32::from_be_bytes(record[..4].try_into()?) as usize == record.len() - 4,
        "invalid chunk length"
    );
    let data = if record[4] & 128 != 0 {
        mcc.context("missing external chunk")?
    } else {
        &record[5..]
    };
    let mut nbt = vec![];
    const LIMIT: u64 = 64 << 20;
    match record[4] & 127 {
        1 => {
            flate2::read::GzDecoder::new(data)
                .take(LIMIT + 1)
                .read_to_end(&mut nbt)?;
        }
        2 => {
            flate2::read::ZlibDecoder::new(data)
                .take(LIMIT + 1)
                .read_to_end(&mut nbt)?;
        }
        3 => {
            ensure!(data.len() <= LIMIT as usize, "large raw chunk");
            nbt.extend_from_slice(data);
        }
        c => bail!("unsupported Minecraft compression {c}"),
    }
    ensure!(
        !nbt.is_empty() && nbt.len() <= LIMIT as usize,
        "invalid NBT size"
    );
    Ok(nbt)
}

impl Repo {
    /// Open a repository for reading. Builds or refreshes the optional lookup index
    /// (`soho index`) if it is missing or older than the newest snapshot.
    pub fn open(root: &Path) -> Result<Self> {
        let mut attempts = 0;
        let (lock, (st, names)) = loop {
            let lock =
                lock_repo_with_mode(root, LockMode::Shared, false, Duration::from_secs(60), None)?;
            match map_load(root) {
                Ok(loaded) => break (lock, loaded),
                Err(_) => {
                    drop(lock);
                    let ex_lock = lock_repo(root, false, Duration::from_secs(60), None)?;
                    match map_load(root) {
                        Ok(loaded) if attempts >= 2 => break (ex_lock, loaded),
                        Ok(_) => {}
                        Err(_) => {
                            build_index(root)?;
                            if attempts >= 2 {
                                break (ex_lock, map_load(root)?);
                            }
                        }
                    }
                    drop(ex_lock);
                    attempts += 1;
                }
            }
        };
        let ids = names
            .into_iter()
            .enumerate()
            .map(|(p, (_, id))| (id, p))
            // A damaged snapshot whose id is lost as well.
            .filter(|(id, _)| !id.is_empty())
            .collect();
        Ok(Self {
            st,
            ids,
            _lock: lock,
        })
    }

    /// Ids of all snapshots, in no particular order.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.ids.iter().map(|(id, _)| id.as_str())
    }

    /// Whether snapshot `id` still has an intact manifest.
    pub fn is_readable(&self, id: &str) -> bool {
        self.ids
            .iter()
            .any(|(i, p)| i == id && meta(&self.st.paths[*p]).is_ok())
    }

    pub fn snapshot(&self, id: &str) -> Result<Snapshot<'_>> {
        let (_, p) = self
            .ids
            .iter()
            .find(|(i, _)| i == id)
            .context("unknown snapshot")?;
        let (mut snap, _) = meta(&self.st.paths[*p])?;
        ensure!(snap.id == id, "wrong snapshot");
        snap.new = vec![];
        let files = snap
            .files
            .iter()
            .enumerate()
            .map(|(i, e)| (e.name.clone(), i))
            .collect();
        Ok(Snapshot {
            reader: Reader::new(&self.st),
            snap,
            files,
        })
    }
}

impl Snapshot<'_> {
    pub fn files(&self) -> impl Iterator<Item = FileInfo<'_>> {
        self.snap.files.iter().map(|e| FileInfo {
            name: &e.name,
            size: e.size,
            digest: e.digest,
        })
    }

    fn entry(&self, name: &str) -> Result<&Entry> {
        let i = self.files.get(name).context("no such file")?;
        Ok(&self.snap.files[*i])
    }

    /// Content of a whole file.
    pub fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        let e = self.entry(name)?;
        let parts = e
            .parts
            .iter()
            .map(|h| self.reader.part(h))
            .collect::<Result<Vec<_>>>()?;
        assemble(e, &parts)
    }

    /// The `.mcc` file next to region file `region` for the chunk in `slot`.
    fn external(&self, region: &str, slot: u16) -> Result<&Entry> {
        let (dir, file) = region.rsplit_once('/').unwrap_or(("", region));
        let mut it = file.split('.').skip(1);
        let rx: i32 = it.next().context("region file name")?.parse()?;
        let rz: i32 = it.next().context("region file name")?.parse()?;
        let x = rx * 32 + i32::from(slot % 32);
        let z = rz * 32 + i32::from(slot / 32);
        let sep = if dir.is_empty() { "" } else { "/" };
        self.entry(&format!("{dir}{sep}c.{x}.{z}.mcc"))
    }

    /// The chunks of region file `region`, without decompressing them.
    pub fn region_chunks(&self, region: &str) -> Result<Vec<ChunkRef>> {
        let e = self.entry(region)?;
        let mut out = vec![];
        if e.size == 0 {
            return Ok(out);
        }
        let first = self.reader.part(&e.parts[0])?;
        if e.parts.len() == 1 || first.size == crate::backup::STREAM_PART {
            // Opaque regions may span multiple objects. Parse their original bytes.
            let parts = e
                .parts
                .iter()
                .map(|h| self.reader.part(h))
                .collect::<Result<Vec<_>>>()?;
            let b = assemble(e, &parts)?;
            for slot in 0..1024u16 {
                let Some(r) = record(&b, usize::from(slot) * 4) else {
                    continue;
                };
                let mut key = hash(r);
                if r.len() >= 5 && r[4] & 128 != 0 {
                    key = hash(&[key, self.external(region, slot)?.digest].concat());
                }
                out.push(ChunkRef {
                    slot,
                    key,
                    source: Source::Inline(r.to_vec()),
                });
            }
            return Ok(out);
        }
        let slots = region_slots(&self.reader, &e.parts)?;
        for (slot, &i) in slots.iter().enumerate() {
            if i == 0 {
                continue;
            }
            let h = e.parts[usize::from(i)];
            let slot = slot as u16;
            let mut key = h;
            // A record that only points to an external file is five bytes, and equal for
            // every such chunk.
            if self.reader.st.locate(&h)?.1.orig == 5 {
                key = hash(&[h, self.external(region, slot)?.digest].concat());
            }
            out.push(ChunkRef {
                slot,
                key,
                source: Source::Object(h),
            });
        }
        Ok(out)
    }

    /// Uncompressed NBT of a chunk returned by [`Snapshot::region_chunks`].
    pub fn chunk_nbt(&self, region: &str, chunk: &ChunkRef) -> Result<Vec<u8>> {
        let owned;
        let r = match &chunk.source {
            Source::Inline(r) => r,
            Source::Object(h) => {
                owned = read_object(&self.reader, h)?;
                &owned
            }
        };
        let mcc = if r.len() >= 5 && r[4] & 128 != 0 {
            let e = self.external(region, chunk.slot)?;
            let parts = e
                .parts
                .iter()
                .map(|h| self.reader.part(h))
                .collect::<Result<Vec<_>>>()?;
            Some(assemble(e, &parts)?)
        } else {
            None
        };
        record_nbt(r, mcc.as_deref())
    }
}
