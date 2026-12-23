use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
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
pub(crate) const STREAM_THRESHOLD: u64 = 1 << 30;
pub(crate) const STREAM_PART: usize = 8 << 20;

struct Packs {
    writers: Vec<BufWriter<File>>,
    lens: [u64; 9],
    sums: Vec<blake3::Hasher>,
}

impl Packs {
    fn put(
        &mut self,
        st: &Store,
        pending: &mut HashMap<H, Loc>,
        shard: usize,
        h: H,
        orig: u32,
        data: &[u8],
    ) -> Result<()> {
        if st.index.contains_key(&h) || pending.contains_key(&h) {
            return Ok(());
        }
        let loc = Loc {
            shard: shard as u8,
            off: self.lens[shard],
            len: data.len().try_into()?,
            orig,
        };
        self.writers[shard].write_all(data)?;
        self.sums[shard].update(data);
        self.lens[shard] += data.len() as u64;
        pending.insert(h, loc);
        Ok(())
    }

    fn put_stream_part(
        &mut self,
        st: &Store,
        pending: &mut HashMap<H, Loc>,
        mode: &str,
        h: H,
        bytes: &[u8],
    ) -> Result<()> {
        if st.index.contains_key(&h) || pending.contains_key(&h) {
            return Ok(());
        }
        let compressed = compress_part(bytes, mode)?;
        self.put(
            st,
            pending,
            self.shortest_shard(),
            h,
            bytes.len().try_into()?,
            compressed.as_deref().unwrap_or(bytes),
        )
    }

    fn shortest_shard(&self) -> usize {
        (0..8).min_by_key(|&i| self.lens[i]).unwrap()
    }
}

fn compress_part(bytes: &[u8], mode: &str) -> Result<Option<Vec<u8>>> {
    if mode == "chunk" || bytes.len() <= 32 {
        return Ok(None);
    }
    let compressed = zstd::bulk::compress(bytes, 1)?;
    Ok((!compressed.is_empty() && compressed.len() < bytes.len()).then_some(compressed))
}

fn stream_entry(
    name: String,
    size: u64,
    crc: Option<u32>,
    mut input: impl Read,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut store: impl FnMut(H, &[u8]) -> Result<()>,
) -> Result<Entry> {
    let mut entry = Entry {
        name,
        size,
        crc: crc.unwrap_or(0),
        digest: [0; 32],
        raw: None,
        parts: Vec::new(),
    };
    let mut digest = blake3::Hasher::new();
    let mut checksum = crc32fast::Hasher::new();
    let mut buffer = vec![0; STREAM_PART];
    let mut remaining = size;
    while remaining != 0 {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            bail!("backup cancelled");
        }
        let len = remaining.min(STREAM_PART as u64) as usize;
        let bytes = &mut buffer[..len];
        input.read_exact(bytes)?;
        digest.update(bytes);
        if crc.is_some() {
            checksum.update(bytes);
        }
        let h = hash(bytes);
        entry.parts.push(h);
        store(h, bytes)?;
        remaining -= len as u64;
    }
    ensure!(
        input.read(&mut [0])? == 0 && crc.is_none_or(|crc| checksum.finalize() == crc),
        "invalid size or CRC for {}",
        entry.name
    );
    if size == 0 {
        let h = hash(&[]);
        store(h, &[])?;
        entry.parts.push(h);
    }
    entry.digest = *digest.finalize().as_bytes();
    Ok(entry)
}

fn prepare(
    name: String,
    mut b: Vec<u8>,
    zip: Option<(zip::CompressionMethod, u64, u32)>,
    old: Option<&Entry>,
    contains: impl Fn(&H) -> bool,
    mode: &str,
) -> Result<Work> {
    let mut raw = None;
    let mut crc = 0;
    // The earlier snapshot may refer to objects that have since been lost.
    let old = old.filter(|o| o.parts.iter().all(&contains));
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
        if contains(&h) {
            continue;
        }
        let data = compress_part(bytes, mode)?.unwrap_or_else(|| bytes.to_vec());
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
    backup_with_hooks(root, Input::Path(src), id, mode, st, None, &mut |_, _| {})?;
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

pub(crate) enum Input<'a> {
    /// A world folder or `.zip`.
    Path(&'a Path),
    /// Files and folders, with their names in the snapshot.
    Named(&'a [(String, PathBuf)]),
}

/// Add `src` and, for a folder, everything in it. `name` is empty for the snapshot's root.
fn collect(root: &Path, name: &str, src: &Path, files: &mut Vec<(String, PathBuf)>) -> Result<()> {
    if !src.is_dir() {
        files.push((name.to_owned(), src.to_owned()));
        return Ok(());
    }
    ensure!(
        !root.canonicalize()?.starts_with(src.canonicalize()?),
        "repo inside input"
    );
    let mut prefix = name.to_owned();
    if !name.is_empty() {
        prefix.push('/');
        files.push((prefix.clone(), src.to_owned()));
    }
    for p in walkdir::WalkDir::new(src).min_depth(1) {
        let p = p?;
        ensure!(!p.file_type().is_symlink(), "symlink");
        let rel = p.path().strip_prefix(src)?.to_str();
        let mut n = prefix.clone() + &rel.context("non UTF-8")?.replace('\\', "/");
        if p.file_type().is_dir() {
            n.push('/')
        }
        files.push((n, p.into_path()))
    }
    Ok(())
}

pub(crate) fn backup_with_hooks(
    root: &Path,
    input: Input<'_>,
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
    match input {
        Input::Path(src) if src.is_dir() => collect(root, "", src, &mut files)?,
        Input::Path(src) => archive = Some(ZipArchive::new(File::open(src)?)?),
        Input::Named(sources) => {
            for (name, src) in sources {
                collect(root, name, src, &mut files)?;
            }
        }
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
    let mut packs = Packs {
        writers: (0..8)
            .map(|i| File::create_new(shard(&dir, i)).map(|f| BufWriter::with_capacity(BLOCK, f)))
            .collect::<std::io::Result<Vec<_>>>()?,
        lens: [0; 9],
        sums: vec![blake3::Hasher::new(); 8],
    };
    let mut pending_objects = HashMap::new();
    let mut names = HashSet::new();
    let mut chunks = 0;
    let mut reused = 0;
    let mut next = 0;
    while next < count {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            bail!("backup cancelled");
        }
        let mut batch = vec![];
        let mut batch_bytes = 0;
        while next < count && batch.len() < 32 {
            let i = next;
            let (name, b, codec) = if let Some(ar) = archive.as_mut() {
                let mut f = ar.by_index_raw(i)?;
                let entry_name = String::from_utf8_lossy(f.name_raw()).into_owned();
                ensure!(
                    f.name().is_ok_and(|n| n == entry_name)
                        && f.name_raw() == entry_name.as_bytes()
                        && !f.encrypted()
                        && !f.is_symlink()
                        && (!f.is_dir() || f.size() == 0 || f.compressed_size() == 0),
                    "encrypted, linked, malformed directory or non UTF-8 entry: {entry_name}"
                );
                // Some world exporters record filesystem directory sizes and a
                // dummy CRC despite writing no bytes for the directory.
                if f.is_dir() && f.compressed_size() == 0 {
                    (entry_name, Vec::new(), None)
                } else if f.size() >= STREAM_THRESHOLD || f.compressed_size() >= STREAM_THRESHOLD {
                    if !batch.is_empty() {
                        break;
                    }
                    let name = entry_name;
                    let size = f.size();
                    let crc = f.crc32();
                    ensure!(
                        matches!(
                            f.compression(),
                            zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
                        ),
                        "unsupported ZIP codec for {name}"
                    );
                    safe(&name)?;
                    ensure!(names.insert(name.clone()), "duplicate name");
                    drop(f);
                    let before = pending_objects.len();
                    let entry = stream_entry(
                        name.clone(),
                        size,
                        Some(crc),
                        ar.by_index(i)?,
                        cancel,
                        |h, bytes| packs.put_stream_part(st, &mut pending_objects, mode, h, bytes),
                    )
                    .with_context(|| format!("backing up ZIP entry {name}"))?;
                    reused += usize::from(before == pending_objects.len());
                    s.files.push(entry);
                    next += 1;
                    break;
                } else {
                    let bytes = f.size() + f.compressed_size();
                    if !batch.is_empty() && batch_bytes + bytes > 128 << 20 {
                        break;
                    }
                    batch_bytes += bytes;
                    let mut v = Vec::with_capacity(f.compressed_size() as usize);
                    f.read_to_end(&mut v)?;
                    (entry_name, v, Some((f.compression(), f.size(), f.crc32())))
                }
            } else {
                let (n, path) = files.get(i).context("missing input")?.clone();
                let b = if n.ends_with('/') {
                    vec![]
                } else {
                    let size = path.metadata()?.len();
                    if size >= STREAM_THRESHOLD {
                        if !batch.is_empty() {
                            break;
                        }
                        safe(&n)?;
                        ensure!(names.insert(n.clone()), "duplicate name");
                        let before = pending_objects.len();
                        let entry = stream_entry(
                            n.clone(),
                            size,
                            None,
                            File::open(path)?,
                            cancel,
                            |h, bytes| {
                                packs.put_stream_part(st, &mut pending_objects, mode, h, bytes)
                            },
                        )
                        .with_context(|| format!("backing up file {n}"))?;
                        reused += usize::from(before == pending_objects.len());
                        s.files.push(entry);
                        next += 1;
                        break;
                    }
                    if !batch.is_empty() && batch_bytes + size > 128 << 20 {
                        break;
                    }
                    batch_bytes += size;
                    fs::read(path)?
                };
                (n, b, None)
            };
            safe(&name)?;
            ensure!(names.insert(name.clone()), "duplicate name");
            batch.push((name, b, codec));
            next += 1;
        }
        let results = batch
            .into_par_iter()
            .map(|(name, b, codec)| {
                let prev = old.get(&name).copied();
                prepare(
                    name,
                    b,
                    codec,
                    prev,
                    |h| st.index.contains_key(h) || pending_objects.contains_key(h),
                    mode,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        for w in results {
            chunks += w.chunks;
            if w.objects.is_empty() {
                reused += 1
            }
            let i = packs.shortest_shard();
            for (h, orig, data) in w.objects {
                packs.put(st, &mut pending_objects, i, h, orig, &data)?;
            }
            s.files.push(w.entry);
        }
        let max_len = packs.lens.iter().copied().max().unwrap_or(0);
        space(root, max_len)?;
        on_progress(next, count);
    }
    let Packs {
        writers,
        mut lens,
        sums,
    } = packs;
    s.new = pending_objects.into_iter().collect();
    s.new.sort_unstable_by_key(|(_, loc)| (loc.shard, loc.off));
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
        input_bytes: match input {
            Input::Path(src) => src.metadata()?.len(),
            Input::Named(_) => world_bytes,
        },
        world_bytes,
        new_bytes,
        parity_bytes: lens[8],
        metadata_bytes: (2 * b.len()) as u64,
        total_repo_bytes,
        seconds: start.elapsed().as_secs_f64(),
        objects: s.new.len(),
        reused_files: reused,
        scanned_chunks: chunks,
        damaged_generations: st.damaged,
    };
    for (hash, loc) in s.new.drain(..) {
        st.index.insert(hash, (st.paths.len(), loc));
    }
    st.paths.push(path);
    st.snaps.push(s);
    Ok(report)
}
