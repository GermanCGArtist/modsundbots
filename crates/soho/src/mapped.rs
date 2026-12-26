use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};

use crate::{
    H, Loc, Store, hash,
    index::{lookup_entries, lookup_file},
    is_generation_dir, meta, space,
};

// The index is disposable. Each row is hash + generation + Loc, all little endian.
// Slots are one-based row numbers, zero denotes an empty slot.
const ROW: usize = 53;
pub(crate) const MAP_NAME: &str = "restore.soho-map1";

pub(crate) struct MappedIndex {
    bytes: memmap2::Mmap,
    offset: usize,
    slots: usize,
}

fn le32(b: &[u8]) -> Result<usize> {
    Ok(u32::from_le_bytes(b.get(..4).context("short index int")?.try_into()?) as usize)
}

fn bucket(key: &H, n: usize) -> Result<usize> {
    Ok(le32(key)? % n)
}

pub(crate) fn generations(root: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for d in root.read_dir()? {
        let p = d?.path();
        if is_generation_dir(&p) {
            dirs.push(p)
        }
    }
    dirs.sort();
    Ok(dirs)
}

pub(crate) fn compile_map(root: &Path) -> Result<()> {
    let dirs = generations(root)?;
    let mut count = 0usize;
    for dir in &dirs {
        count += lookup_file(dir).metadata().map_or(0, |m| m.len()) as usize / 49;
    }
    ensure!(
        count < u32::MAX as usize && dirs.len() < u32::MAX as usize,
        "index too large"
    );
    let slots = (count * 3 / 2 + 1).max(8);
    space(root, (count * ROW + slots * 4) as u64)?;
    let mut table = vec![0u32; slots];
    let mut rows = Vec::with_capacity(count * ROW);
    let mut names = vec![];
    for (p, dir) in dirs.iter().enumerate() {
        // A damaged generation may have no lookup file. Its id stays empty then.
        let (id, entries) = lookup_entries(dir).unwrap_or_default();
        let dir_name = dir
            .file_name()
            .with_context(|| format!("missing generation directory name: {}", dir.display()))?
            .to_string_lossy()
            .to_string();
        names.push((dir_name, id));
        for (h, l) in entries {
            let mut j = bucket(&h, slots)?;
            while table[j] != 0 {
                j = (j + 1) % slots;
            }
            table[j] = (rows.len() / ROW + 1) as u32;
            rows.extend(h);
            rows.extend((p as u32).to_le_bytes());
            rows.push(l.shard);
            rows.extend(l.off.to_le_bytes());
            rows.extend(l.len.to_le_bytes());
            rows.extend(l.orig.to_le_bytes());
        }
    }
    let mut header = bincode::serialize(&(names, slots))?;
    header.reserve(4 * slots);
    for v in table {
        header.extend(v.to_le_bytes())
    }
    let mut digest = blake3::Hasher::new();
    digest.update(&header).update(&rows);
    let tmp = root.join(format!("{MAP_NAME}.{}.tmp", std::process::id()));
    let mut f = File::create_new(&tmp)?;
    f.write_all(&header)?;
    f.write_all(&rows)?;
    f.write_all(digest.finalize().as_bytes())?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, root.join(MAP_NAME))?;
    Ok(())
}

pub(crate) fn map_load(root: &Path) -> Result<(Store, Vec<(String, String)>)> {
    let f = File::open(root.join(MAP_NAME))?;
    // A shared or exclusive repo lock prevents replacement by other Soho commands.
    let bytes = unsafe { memmap2::Mmap::map(&f)? };
    let n = bytes.len().checked_sub(32).context("short index")?;
    ensure!(hash(&bytes[..n]) == bytes[n..], "bad index checksum");
    let mut cursor = std::io::Cursor::new(&bytes[..n]);
    let (names, slots): (Vec<(String, String)>, usize) = bincode::deserialize_from(&mut cursor)?;
    let paths = generations(root)?;
    ensure!(
        names.len() == paths.len()
            && names
                .iter()
                .zip(&paths)
                .all(|((name, id), p)| p.ends_with(name) && (!id.is_empty() || meta(p).is_err())),
        "stale index"
    );
    let offset = cursor.position() as usize;
    ensure!(
        slots > 0 && slots <= (n - offset) / 4 && (n - offset - slots * 4).is_multiple_of(ROW),
        "bad table"
    );
    let st = Store {
        paths,
        mapped: Some(MappedIndex {
            bytes,
            offset,
            slots,
        }),
        ..Store::default()
    };
    Ok((st, names))
}

pub(crate) fn mapped_open(root: &Path, id: &str) -> Result<Store> {
    let (mut st, names) = map_load(root)?;
    let p = names
        .iter()
        .position(|(_, s)| s == id)
        .context("missing snapshot")?;
    let (mut s, _) = meta(&st.paths[p])?;
    ensure!(s.id == id, "wrong snapshot");
    s.new = vec![];
    st.snaps = vec![s];
    Ok(st)
}

impl Store {
    pub(crate) fn locate(&self, h: &H) -> Result<(usize, Loc)> {
        self.locate_copy(h, 0)
    }

    /// Copy number `skip` of an object. There is more than one if a backup stored it again
    /// because the first was damaged.
    pub(crate) fn locate_copy(&self, h: &H, mut skip: usize) -> Result<(usize, Loc)> {
        let Some(m) = &self.mapped else {
            let found = self.index.get(h).filter(|_| skip == 0);
            return found.copied().context("missing object");
        };
        let b = &m.bytes[m.offset..m.bytes.len() - 32];
        let mut j = bucket(h, m.slots)?;
        for _ in 0..m.slots {
            let row = le32(&b[j * 4..])?;
            if row == 0 {
                break;
            }
            let i = m.slots * 4 + (row - 1) * ROW;
            let r = b.get(i..i + ROW).context("bad index row")?;
            if &r[..32] == h && skip != 0 {
                skip -= 1;
            } else if &r[..32] == h {
                let p = le32(&r[32..])?;
                ensure!(p < self.paths.len(), "invalid generation");
                return Ok((
                    p,
                    Loc {
                        shard: r[36],
                        off: u64::from_le_bytes(r[37..45].try_into()?),
                        len: le32(&r[45..])? as u32,
                        orig: le32(&r[49..])? as u32,
                    },
                ));
            }
            j = (j + 1) % m.slots;
        }
        bail!("missing object")
    }
}
