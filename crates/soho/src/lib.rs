use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use zip::ZipArchive;

type H = [u8; 32];

fn hash(b: &[u8]) -> H {
    *blake3::hash(b).as_bytes()
}

fn hex(h: H) -> String {
    blake3::Hash::from(h).to_hex().to_string()
}

#[derive(Serialize, Deserialize, Clone)]
struct Entry {
    name: String,
    digest: H,
    size: u64,
    raw: Option<H>,
    crc: u32,
    parts: Vec<H>,
}

#[derive(Serialize, Deserialize, Clone, Copy)]
struct Loc {
    shard: u8,
    off: u64,
    len: u32,
    orig: u32,
}

#[derive(Serialize, Deserialize, Default)]
struct Snap {
    id: String,
    files: Vec<Entry>,
    new: Vec<(H, Loc)>,
    checks: Vec<(u64, H)>,
}

#[derive(Default)]
struct Store {
    mapped: Option<MappedIndex>,
    index: HashMap<H, (usize, Loc)>,
    paths: Vec<PathBuf>,
    snaps: Vec<Snap>,
}

const BLOCK: usize = 1048576;

fn meta(dir: &Path) -> Result<(Snap, Vec<u8>)> {
    for n in ["manifest", "mirror"] {
        if let Ok(b) = fs::read(dir.join(n))
            && dir.ends_with(hex(hash(&b)))
        {
            return Ok((bincode::deserialize(&zstd::decode_all(&b[..])?)?, b));
        }
    }
    bail!("lost both manifests: {}", dir.display())
}

fn open(root: &Path) -> Result<Store> {
    let mut st = Store::default();
    for item in fs::read_dir(root)? {
        let dir = item?.path();
        if !dir.is_dir() || dir.file_name().is_some_and(|n| n == "pending") {
            continue;
        }
        let (mut s, _) = meta(&dir)?;
        for (h, l) in std::mem::take(&mut s.new) {
            st.index.insert(h, (st.paths.len(), l));
        }
        st.paths.push(dir);
        st.snaps.push(s);
    }
    Ok(st)
}

fn space(root: &Path, n: u64) -> Result<()> {
    ensure!(
        fs2::available_space(root)? > n + 2_000_000_000,
        "insufficient disk space"
    );
    Ok(())
}

fn usage(root: &Path) -> Result<u64> {
    let mut n = 0;
    for f in walkdir::WalkDir::new(root) {
        let f = f?;
        if f.file_type().is_file() {
            n += f.metadata()?.len()
        }
    }
    Ok(n)
}

fn check(p: &Path) -> Result<(u64, H)> {
    let mut f = File::open(p)?;
    let mut h = blake3::Hasher::new();
    h.update_reader(&mut f)?;
    Ok((f.metadata()?.len(), *h.finalize().as_bytes()))
}

fn shard(dir: &Path, i: usize) -> PathBuf {
    dir.join(format!("{i}.pack"))
}

fn xor(dir: &Path, lens: &[u64], target: usize, out: &Path) -> Result<()> {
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

fn verify_gen(dir: &Path, repair: bool) -> Result<bool> {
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

fn safe(n: &str) -> Result<()> {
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

include!("restore.rs");
include!("index.rs");
include!("mapped.rs");
include!("backup.rs");

#[cfg(test)]
fn verify(dir: &Path, repair: bool) -> Result<bool> {
    verify_gen(dir, repair)
}

#[cfg(test)]
include!("trial.rs");

#[cfg(test)]
include!("replay.rs");

#[cfg(test)]
mod tests;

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
    if err.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    if matches!(err.raw_os_error(), Some(32 | 33)) {
        return true;
    }
    false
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
    if allow_repair_marker && !is_repo(root) {
        let valid = root
            .read_dir()?
            .filter_map(Result::ok)
            .any(|p| p.path().is_dir() && meta(&p.path()).is_ok());
        ensure!(valid, "no valid Soho generation found in {}", root.display());
        fs::write(&marker, b"1")?;
    }
    let mut lock = File::options()
        .read(true)
        .write(true)
        .open(&marker)
        .with_context(|| format!("opening Soho marker {}", marker.display()))?;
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
    let mut version = Vec::new();
    lock.read_to_end(&mut version)?;
    ensure!(version == b"1", "unknown Soho repository version");
    Ok(lock)
}

/// List snapshots and total disk usage in a Soho repository.
pub fn list(root: &Path) -> Result<RepoStats> {
    let _lock = lock_repo(root, false, Duration::from_secs(5), None)?;
    let mut st = open(root)?;
    st.snaps.sort_by(|a, b| a.id.cmp(&b.id));
    let total_bytes = usage(root)?;
    let generation_count = st.paths.len();
    let snapshots = st
        .snaps
        .into_iter()
        .map(|s| {
            let total_bytes = s.files.iter().map(|e| e.size).sum();
            SnapSummary {
                id: s.id,
                file_count: s.files.len(),
                total_bytes,
            }
        })
        .collect();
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
    let mut checked = 0usize;
    for p in root.read_dir()? {
        let p = p?.path();
        if p.is_dir() && !p.ends_with("pending") {
            verify_gen(&p, false)?;
            checked += 1;
        }
    }
    Ok(VerifyReport {
        generations_checked: checked,
        repaired_generations: 0,
    })
}

/// Verify and repair single-pack or single-manifest corruption (or missing SOHO marker).
pub fn repair_repo(root: &Path) -> Result<VerifyReport> {
    let _lock = lock_repo(root, true, Duration::from_secs(60), None)?;
    let mut checked = 0usize;
    let mut repaired = 0usize;
    for p in root.read_dir()? {
        let p = p?.path();
        if p.is_dir() && !p.ends_with("pending") {
            if verify_gen(&p, true)? {
                repaired += 1;
            }
            checked += 1;
        }
    }
    Ok(VerifyReport {
        generations_checked: checked,
        repaired_generations: repaired,
    })
}
