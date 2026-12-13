use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::Path,
    time::Instant,
};

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use zip::ZipArchive;

use crate::{
    BLOCK, BackupReport, Entry, H, Loc, Snap, Store, check, hash, hex, safe, shard, space, usage,
    xor,
};

// Cover all input bytes, including free sectors. Invalid layouts stay opaque.
pub(crate) fn ranges(b: &[u8]) -> Option<Vec<(usize, usize)>> {
    if b.len() < 8192 || !b.len().is_multiple_of(4096) {
        return None;
    }
    let mut v = vec![];
    for p in b[..4096].as_chunks::<4>().0 {
        let w = u32::from_be_bytes(*p) as usize;
        if w == 0 {
            continue;
        }
        let a = (w >> 8) * 4096;
        let end = a + (w & 255) * 4096;
        if a < 8192 || end > b.len() || a >= end {
            return None;
        }
        let n = u32::from_be_bytes(b[a..a + 4].try_into().ok()?) as usize;
        if n == 0 || a + 4 + n > end {
            return None;
        }
        v.push((a, a + 4 + n, end))
    }
    v.sort_unstable();
    let mut r = vec![(0, 8192)];
    let mut prev = 8192;
    for (a, e, end) in v {
        if a < prev {
            return None;
        }
        if a > prev {
            r.push((prev, a))
        }
        r.push((a, e));
        if e < end {
            r.push((e, end))
        }
        prev = end
    }
    if prev < b.len() {
        r.push((prev, b.len()))
    }
    Some(r)
}
struct Work {
    entry: Entry,
    objects: Vec<(H, u32, Vec<u8>)>,
    chunks: usize,
}
fn prepare(
    name: String,
    mut b: Vec<u8>,
    zip: Option<(zip::CompressionMethod, u64, u32)>,
    old: Option<&Entry>,
    idx: &HashMap<H, (usize, Loc)>,
    mode: &str,
) -> Result<Work> {
    let mut raw = None;
    let mut crc = 0;
    let reused = |o: &Entry| Work {
        entry: o.clone(),
        objects: vec![],
        chunks: 0,
    };
    if let Some((codec, size, c)) = zip {
        crc = c;
        match codec {
            zip::CompressionMethod::Stored => {}
            zip::CompressionMethod::Deflated => {
                raw = Some(hash(&b));
                if let Some(o) = old.filter(|o| o.raw == raw && o.size == size && o.crc == crc) {
                    return Ok(reused(o));
                }
                let mut d = Vec::with_capacity(size as usize);
                flate2::read::DeflateDecoder::new(&b[..])
                    .take(size + 1)
                    .read_to_end(&mut d)?;
                b = d
            }
            _ => bail!("unsupported ZIP codec"),
        };
        ensure!(
            b.len() as u64 == size && crc32fast::hash(&b) == crc,
            "invalid ZIP entry {name}"
        );
    }
    let digest = hash(&b);
    if let Some(o) = old.filter(|o| o.digest == digest) {
        let mut w = reused(o);
        w.entry.raw = raw;
        w.entry.crc = crc;
        return Ok(w);
    }
    let mut e = Entry {
        name,
        digest,
        size: b.len() as u64,
        raw,
        crc,
        parts: vec![],
    };
    let mut objects = vec![];
    let spans = if mode != "whole" && e.name.ends_with(".mca") {
        ranges(&b)
    } else {
        None
    };
    let chunks = if spans.is_some() {
        b[..4096]
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| *p != &[0; 4])
            .count()
    } else {
        0
    };
    // Keep the manifest in physical order for exact restoration. Store new
    // records in Morton order so nearby camera positions share pack pages.
    let mut order = HashMap::new();
    if spans.is_some() {
        for (i, p) in b[..4096].as_chunks::<4>().0.iter().enumerate() {
            let off = ((u32::from_be_bytes(*p) >> 8) as usize) * 4096;
            if off != 0 {
                let mut rank = 0;
                for bit in 0..5 {
                    rank |= ((i >> bit) & 1) << (2 * bit);
                    rank |= ((i >> (bit + 5)) & 1) << (2 * bit + 1);
                }
                order.insert(off, rank + 1);
            }
        }
    }
    let mut ranks = Vec::new();
    for (a, z) in spans.unwrap_or_else(|| vec![(0, b.len())]) {
        let bytes = &b[a..z];
        let h = hash(bytes);
        e.parts.push(h);
        if idx.contains_key(&h) {
            continue;
        }
        let mut data = vec![];
        if mode != "chunk" && bytes.len() > 32 {
            data = zstd::bulk::compress(bytes, 1)?
        }
        if data.is_empty() || data.len() >= bytes.len() {
            data = bytes.to_vec()
        }
        ranks.push(if a == 0 {
            0
        } else {
            order.get(&a).copied().unwrap_or(1025)
        });
        objects.push((h, bytes.len().try_into()?, data))
    }
    if !order.is_empty() {
        let mut pairs: Vec<_> = ranks.into_iter().zip(objects).collect();
        pairs.sort_by_key(|(rank, _)| *rank);
        objects = pairs.into_iter().map(|(_, obj)| obj).collect();
    }
    Ok(Work {
        entry: e,
        objects,
        chunks,
    })
}
#[cfg(test)]
pub(crate) fn backup(
    root: &Path,
    src: &Path,
    id: String,
    mode: &str,
    st: &mut Store,
) -> Result<()> {
    backup_with_hooks(root, src, id, mode, st, None, &mut |_, _| {})?;
    Ok(())
}

// Declared before the writers so Windows closes all pack handles before cleanup.
struct PendingBackup<'a>(&'a Path);

impl Drop for PendingBackup<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

// The caller holds the exclusive repository lock. Preserve interrupted writes
// outside the repository so readers cannot mistake them for committed snapshots.
fn start_pending(dir: &Path) -> Result<PendingBackup<'_>> {
    if dir.try_exists()? {
        ensure!(
            dir.symlink_metadata()?.file_type().is_dir(),
            "expected a staging directory at {}",
            dir.display()
        );
        let root = dir.parent().context("missing Soho root")?.canonicalize()?;
        let mut name = root
            .file_name()
            .context("missing Soho repository name")?
            .to_owned();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        name.push(format!(".interrupted-{stamp}"));
        let saved = root.with_file_name(name);
        ensure!(!saved.try_exists()?, "already exists: {}", saved.display());
        fs::rename(dir, &saved)
            .with_context(|| format!("moving {} to {}", dir.display(), saved.display()))?;
    }
    fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(PendingBackup(dir))
}

pub(crate) fn backup_with_hooks(
    root: &Path,
    src: &Path,
    id: String,
    mode: &str,
    st: &mut Store,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<BackupReport> {
    let start = Instant::now();
    ensure!(!st.snaps.iter().any(|s| s.id == id), "duplicate snapshot");
    ensure!(matches!(mode, "whole" | "chunk" | "zstd"), "unknown mode");
    safe(&id)?;
    ensure!(!id.contains('/'), "bad snapshot id");
    let mut files = vec![];
    let mut archive = None;
    if src.is_dir() {
        ensure!(
            !root.canonicalize()?.starts_with(src.canonicalize()?),
            "repo inside input"
        );
        for p in walkdir::WalkDir::new(src).min_depth(1) {
            let p = p?;
            ensure!(!p.file_type().is_symlink(), "symlink");
            let mut n = p
                .path()
                .strip_prefix(src)?
                .to_str()
                .context("non UTF-8")?
                .replace('\\', "/");
            if p.file_type().is_dir() {
                n.push('/')
            }
            files.push(n)
        }
    } else {
        archive = Some(ZipArchive::new(File::open(src)?)?)
    }
    let count = archive.as_ref().map_or(files.len(), |a| a.len());
    let dir = root.join("pending");
    let pending = start_pending(&dir)?;
    let mut s = Snap {
        id,
        ..Default::default()
    };
    let mut old = HashMap::new();
    if let Some(prev) = st.snaps.iter().max_by_key(|s| &s.id) {
        for e in &prev.files {
            old.insert(e.name.clone(), e);
        }
    }
    let mut writers = (0..8)
        .map(|i| File::create_new(shard(&dir, i)).map(|f| BufWriter::with_capacity(BLOCK, f)))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut lens = [0u64; 9];
    let mut sums = vec![blake3::Hasher::new(); 8];
    let mut names = HashSet::new();
    let mut chunks = 0;
    let mut reused = 0;
    for first in (0..count).step_by(32) {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            bail!("backup cancelled");
        }
        let mut batch = vec![];
        for i in first..count.min(first + 32) {
            let (name, b, codec) = if let Some(ar) = archive.as_mut() {
                let mut f = ar.by_index_raw(i)?;
                ensure!(
                    f.size() < 1 << 30 && f.compressed_size() < 1 << 30,
                    "entry too large"
                );
                ensure!(
                    f.name_raw() == f.name().as_bytes()
                        && !f.encrypted()
                        && !f.is_symlink()
                        && (!f.is_dir() || f.size() == 0 || f.compressed_size() == 0),
                    "encrypted, linked, malformed directory or non UTF-8 entry: {}",
                    f.name()
                );
                // Some world exporters record filesystem directory sizes and a
                // dummy CRC despite writing no bytes for the directory.
                if f.is_dir() && f.compressed_size() == 0 {
                    (f.name().to_owned(), Vec::new(), None)
                } else {
                    let mut v = Vec::with_capacity(f.compressed_size() as usize);
                    f.read_to_end(&mut v)?;
                    (
                        f.name().to_owned(),
                        v,
                        Some((f.compression(), f.size(), f.crc32())),
                    )
                }
            } else {
                let n = files.get(i).context("missing input")?.clone();
                let b = if n.ends_with('/') {
                    vec![]
                } else {
                    ensure!(src.join(&n).metadata()?.len() < 1 << 30, "file too large");
                    fs::read(src.join(&n))?
                };
                (n, b, None)
            };
            safe(&name)?;
            ensure!(names.insert(name.clone()), "duplicate name");
            batch.push((name, b, codec))
        }
        let results = batch
            .into_par_iter()
            .map(|(name, b, codec)| {
                let prev = old.get(&name).copied();
                prepare(name, b, codec, prev, &st.index, mode)
            })
            .collect::<Result<Vec<_>>>()?;
        for w in results {
            chunks += w.chunks;
            if w.objects.is_empty() {
                reused += 1
            }
            let i = (0..8)
                .min_by_key(|&j| lens[j])
                .context("missing shard writer")?;
            for (h, orig, data) in w.objects {
                if st.index.contains_key(&h) {
                    continue;
                }
                let l = Loc {
                    shard: i as u8,
                    off: lens[i],
                    len: data.len().try_into()?,
                    orig,
                };
                lens[i] += data.len() as u64;
                writers[i].write_all(&data)?;
                sums[i].update(&data);
                st.index.insert(h, (st.paths.len(), l));
                s.new.push((h, l));
            }
            s.files.push(w.entry);
        }
        let max_len = lens.iter().copied().max().unwrap_or(0);
        space(root, max_len)?;
        on_progress((first + 32).min(count), count);
    }
    for (mut w, h) in writers.into_iter().zip(sums) {
        w.flush()?;
        w.get_ref().sync_all()?;
        s.checks
            .push((w.get_ref().metadata()?.len(), *h.finalize().as_bytes()))
    }
    lens[8] = lens.iter().copied().max().unwrap_or(0);
    xor(&dir, &lens, 8, &shard(&dir, 8))?;
    s.checks.push(check(&shard(&dir, 8))?);
    let b = zstd::encode_all(&bincode::serialize(&s)?[..], 1)?;
    space(root, (2 * b.len()) as u64)?;
    for n in ["manifest", "mirror"] {
        let mut f = File::create_new(dir.join(n))?;
        f.write_all(&b)?;
        f.sync_all()?
    }
    {
        for (i, expected) in s.checks.iter().enumerate() {
            ensure!(check(&shard(&dir, i))? == *expected, "pack mismatch")
        }
        for name in ["manifest", "mirror"] {
            ensure!(fs::read(dir.join(name))? == b, "manifest mismatch")
        }
    }
    let path = root.join(hex(hash(&b)));
    fs::rename(&dir, &path).with_context(|| format!("committing {}", path.display()))?;
    std::mem::forget(pending);
    let world_bytes = s.files.iter().map(|e| e.size).sum::<u64>();
    let new_bytes = lens[..8].iter().sum::<u64>();
    let total_repo_bytes = usage(root)?;
    let report = BackupReport {
        id: s.id.clone(),
        input_bytes: src.metadata()?.len(),
        world_bytes,
        new_bytes,
        parity_bytes: lens[8],
        metadata_bytes: (2 * b.len()) as u64,
        total_repo_bytes,
        seconds: start.elapsed().as_secs_f64(),
        objects: s.new.len(),
        reused_files: reused,
        scanned_chunks: chunks,
    };
    s.new = vec![];
    st.paths.push(path);
    st.snaps.push(s);
    Ok(report)
}
