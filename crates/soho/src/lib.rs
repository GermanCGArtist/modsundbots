mod api;
mod backup;
mod index;
mod mapped;
mod restore;

#[cfg(test)]
mod tests;

pub use api::{ChunkRef, FileInfo, Hash, Repo, Snapshot};
pub(crate) use backup::backup_with_hooks;
pub(crate) use index::{build_index, open_restore};
pub(crate) use mapped::{MAP_NAME, MappedIndex, generations};
pub(crate) use restore::restore_with_hooks;

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub(crate) type H = [u8; 32];

pub(crate) fn hash(b: &[u8]) -> H {
    *blake3::hash(b).as_bytes()
}

pub(crate) fn hex(h: H) -> String {
    blake3::Hash::from(h).to_hex().to_string()
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) digest: H,
    pub(crate) size: u64,
    pub(crate) raw: Option<H>,
    pub(crate) crc: u32,
    pub(crate) parts: Vec<H>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
pub(crate) struct Loc {
    pub(crate) shard: u8,
    pub(crate) off: u64,
    pub(crate) len: u32,
    pub(crate) orig: u32,
}

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct Snap {
    pub(crate) id: String,
    pub(crate) files: Vec<Entry>,
    pub(crate) new: Vec<(H, Loc)>,
    pub(crate) checks: Vec<(u64, H)>,
}

#[derive(Default)]
pub(crate) struct Store {
    pub(crate) mapped: Option<MappedIndex>,
    pub(crate) index: HashMap<H, (usize, Loc)>,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) snaps: Vec<Snap>,
}

pub(crate) const BLOCK: usize = 1048576;

pub(crate) fn is_generation_dir(dir: &Path) -> bool {
    dir.is_dir()
        && dir.file_name().is_some_and(|n| n != "pending")
        && (dir.join("manifest").is_file() || dir.join("mirror").is_file())
}

pub(crate) fn meta(dir: &Path) -> Result<(Snap, Vec<u8>)> {
    for n in ["manifest", "mirror"] {
        if let Ok(b) = fs::read(dir.join(n))
            && dir.ends_with(hex(hash(&b)))
        {
            return Ok((bincode::deserialize(&zstd::decode_all(&b[..])?)?, b));
        }
    }
    bail!("lost both manifests: {}", dir.display())
}

pub(crate) fn open(root: &Path) -> Result<Store> {
    let mut st = Store::default();
    for dir in generations(root)? {
        let (mut s, _) = meta(&dir)?;
        for (h, l) in std::mem::take(&mut s.new) {
            st.index.insert(h, (st.paths.len(), l));
        }
        st.paths.push(dir);
        st.snaps.push(s);
    }
    Ok(st)
}

pub(crate) fn space(root: &Path, n: u64) -> Result<()> {
    ensure!(
        fs2::available_space(root)? > n + 2_000_000_000,
        "insufficient disk space"
    );
    Ok(())
}

pub(crate) fn usage(root: &Path) -> Result<u64> {
    let mut n = 0;
    for f in walkdir::WalkDir::new(root) {
        let f = f?;
        if f.file_type().is_file() {
            n += f.metadata()?.len()
        }
    }
    Ok(n)
}

pub(crate) fn check(p: &Path) -> Result<(u64, H)> {
    let mut f = File::open(p)?;
    let mut h = blake3::Hasher::new();
    h.update_reader(&mut f)?;
    Ok((f.metadata()?.len(), *h.finalize().as_bytes()))
}

pub(crate) fn shard(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("{i}.pack"))
}

pub(crate) fn xor(dir: &Path, lens: &[u64], target: usize, out: &Path) -> Result<()> {
    let mut inputs = vec![];
    for (i, &n) in lens.iter().enumerate() {
        if i != target {
            inputs.push((File::open(shard(dir, i))?, n))
        }
    }
    let mut f = File::create_new(out)?;
    let mut buf = vec![0; BLOCK];
    let mut tmp = buf.clone();
    for off in (0..lens[target]).step_by(BLOCK) {
        buf.fill(0);
        let n = (lens[target] - off).min(BLOCK as u64) as usize;
        for (r, len) in &mut inputs {
            let k = n.min(len.saturating_sub(off) as usize);
            r.read_exact(&mut tmp[..k])?;
            for (a, b) in buf[..k].iter_mut().zip(&tmp[..k]) {
                *a ^= *b
            }
        }
        f.write_all(&buf[..n])?;
    }
    f.sync_all()?;
    Ok(())
}

pub(crate) fn verify_gen(dir: &Path, repair: bool) -> Result<bool> {
    let (s, b) = meta(dir)?;
    let mut repaired = false;
    for name in ["manifest", "mirror"] {
        let p = dir.join(name);
        if fs::read(&p).ok().as_ref() != Some(&b) {
            ensure!(repair, "bad {name}");
            fs::write(p, &b)?;
            repaired = true;
        }
    }
    let bad: Vec<_> = (0..9usize)
        .into_par_iter()
        .filter(|&i| check(&shard(dir, i)).ok() != Some(s.checks[i]))
        .collect();
    if !bad.is_empty() {
        ensure!(repair && bad.len() == 1, "{} damaged packs {:?}", s.id, bad);
        let i = bad[0];
        let tmp = dir.join("recovery");
        xor(
            dir,
            &s.checks.iter().map(|x| x.0).collect::<Vec<_>>(),
            i,
            &tmp,
        )?;
        ensure!(check(&tmp)? == s.checks[i], "repair mismatch");
        fs::rename(tmp, shard(dir, i))?;
        repaired = true;
    }
    Ok(repaired)
}

pub(crate) fn safe(n: &str) -> Result<()> {
    ensure!(
        !n.is_empty()
            && !n.contains(['\\', ':', '\0'])
            && n.trim_end_matches('/')
                .split('/')
                .all(|c| !c.is_empty() && c != "." && c != ".." && !c.ends_with(['.', ' '])),
        "unsafe path: {n}"
    );
    Ok(())
}

/// Storage mode for Soho snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupMode {
    /// Chunk-level deduplication with selective Zstandard compression (default).
    #[default]
    Zstd,
    /// Raw chunk-level deduplication without Zstandard compression.
    Chunk,
    /// Whole-file compression without `.mca` chunk splitting.
    Whole,
}

impl BackupMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Chunk => "chunk",
            Self::Whole => "whole",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Zstd => "Chunk + Zstd (Recommended)",
            Self::Chunk => "Raw Chunks",
            Self::Whole => "Whole File",
        }
    }
}

impl std::fmt::Display for BackupMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackupMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "zstd" => Ok(Self::Zstd),
            "chunk" => Ok(Self::Chunk),
            "whole" => Ok(Self::Whole),
            other => bail!("unknown Soho backup mode '{other}' (expected zstd, chunk, or whole)"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapSummary {
    pub id: String,
    pub file_count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoStats {
    pub snapshots: Vec<SnapSummary>,
    pub total_bytes: u64,
    pub generation_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupReport {
    pub id: String,
    pub input_bytes: u64,
    pub world_bytes: u64,
    pub new_bytes: u64,
    pub parity_bytes: u64,
    pub metadata_bytes: u64,
    pub total_repo_bytes: u64,
    pub seconds: f64,
    pub objects: usize,
    pub reused_files: usize,
    pub scanned_chunks: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexReport {
    pub generations: usize,
    pub has_mapped_index: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub generations_checked: usize,
    pub repaired_generations: usize,
}

fn is_lock_contention(err: &std::io::Error) -> bool {
    let would_block = err.kind() == std::io::ErrorKind::WouldBlock;
    #[cfg(windows)]
    {
        would_block || matches!(err.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        would_block
    }
}

/// Returns `true` if `root` looks like an initialized Soho v1 repository.
pub fn is_repo(root: &Path) -> bool {
    match fs::read(root.join("SOHO")) {
        Ok(bytes) => bytes == b"1",
        Err(err) if is_lock_contention(&err) => true,
        Err(_) => false,
    }
}

/// Initialize a new empty Soho v1 repository at `root`.
pub fn init(root: &Path) -> Result<()> {
    fs::create_dir_all(root)?;
    ensure!(
        root.read_dir()?.next().is_none(),
        "directory is not empty: {}",
        root.display()
    );
    fs::write(root.join("SOHO"), b"1")?;
    Ok(())
}

fn lock_repo(
    root: &Path,
    allow_repair_marker: bool,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<File> {
    let marker = root.join("SOHO");
    let mut lock = match File::options().read(true).write(true).open(&marker) {
        Ok(f) => f,
        Err(err) if allow_repair_marker && err.kind() == std::io::ErrorKind::NotFound => {
            let valid = root
                .read_dir()?
                .filter_map(Result::ok)
                .any(|p| is_generation_dir(&p.path()) && meta(&p.path()).is_ok());
            ensure!(
                valid,
                "no valid Soho generation found in {}",
                root.display()
            );
            match File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&marker)
            {
                Ok(mut f) => {
                    f.write_all(b"1")?;
                    f.sync_all()?;
                    f
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    File::options().read(true).write(true).open(&marker)?
                }
                Err(e) => return Err(e).with_context(|| format!("creating {}", marker.display())),
            }
        }
        Err(err) => {
            return Err(err).with_context(|| format!("opening Soho marker {}", marker.display()));
        }
    };
    let deadline = Instant::now() + wait;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            bail!("cancelled");
        }
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => break,
            Err(err) if is_lock_contention(&err) => {
                if Instant::now() >= deadline {
                    bail!(
                        "Soho repository is busy (locked by another operation): {}",
                        root.display()
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => {
                return Err(err).with_context(|| format!("locking Soho repo {}", root.display()));
            }
        }
    }
    // On Windows a second handle cannot read a locked range, even in this process.
    use std::io::Seek;
    lock.seek(std::io::SeekFrom::Start(0))?;
    let mut version = Vec::new();
    lock.read_to_end(&mut version)?;
    if allow_repair_marker && version.is_empty() {
        lock.write_all(b"1")?;
        lock.sync_all()?;
    } else {
        ensure!(version == b"1", "unknown Soho repository version");
    }
    Ok(lock)
}

/// List snapshots and total disk usage in a Soho repository.
pub fn list(root: &Path) -> Result<RepoStats> {
    let _lock = lock_repo(root, false, Duration::from_secs(5), None)?;
    let dirs = generations(root)?;
    let generation_count = dirs.len();
    let mut snapshots: Vec<SnapSummary> = dirs
        .par_iter()
        .map(|dir| {
            let (s, _) = meta(dir)?;
            let total_bytes = s.files.iter().map(|e| e.size).sum();
            Ok(SnapSummary {
                id: s.id,
                file_count: s.files.len(),
                total_bytes,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    snapshots.sort_by(|a, b| a.id.cmp(&b.id));
    let total_bytes = usage(root)?;
    Ok(RepoStats {
        snapshots,
        total_bytes,
        generation_count,
    })
}

/// Back up a world folder or `.zip` into a Soho repository.
pub fn backup_snapshot(
    root: &Path,
    src: &Path,
    id: String,
    mode: BackupMode,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<BackupReport> {
    let _lock = lock_repo(root, false, Duration::from_secs(60), cancel)?;
    let mut st = open(root)?;
    backup_with_hooks(root, src, id, mode.as_str(), &mut st, cancel, on_progress)
}

/// Restore a snapshot from a Soho repository into a new directory or `.zip` file.
pub fn restore_snapshot(
    root: &Path,
    id: &str,
    dst: &Path,
    zip_out: bool,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<()> {
    let _lock = lock_repo(root, false, Duration::from_secs(60), cancel)?;
    let st = open_restore(root, id)?;
    let snap = st
        .snaps
        .iter()
        .find(|s| s.id == id)
        .with_context(|| format!("unknown Soho snapshot '{id}'"))?;
    restore_with_hooks(&st, snap, dst, zip_out, cancel, on_progress)
}

/// Build per-generation lookup tables and the memory-mapped restore index.
pub fn index_repo(root: &Path) -> Result<IndexReport> {
    let _lock = lock_repo(root, false, Duration::from_secs(60), None)?;
    build_index(root)?;
    let gens = generations(root)?.len();
    let has_mapped_index = root.join(MAP_NAME).is_file();
    Ok(IndexReport {
        generations: gens,
        has_mapped_index,
    })
}

/// Verify all manifests and packs in a Soho repository.
pub fn verify_repo(root: &Path) -> Result<VerifyReport> {
    let _lock = lock_repo(root, false, Duration::from_secs(60), None)?;
    let dirs = generations(root)?;
    for p in &dirs {
        verify_gen(p, false)?;
    }
    Ok(VerifyReport {
        generations_checked: dirs.len(),
        repaired_generations: 0,
    })
}

/// Verify and repair single-pack or single-manifest corruption (or missing SOHO marker).
pub fn repair_repo(root: &Path) -> Result<VerifyReport> {
    let _lock = lock_repo(root, true, Duration::from_secs(60), None)?;
    let dirs = generations(root)?;
    let mut repaired = 0usize;
    for p in &dirs {
        if verify_gen(p, true)? {
            repaired += 1;
        }
    }
    Ok(VerifyReport {
        generations_checked: dirs.len(),
        repaired_generations: repaired,
    })
}
