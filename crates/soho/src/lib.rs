mod api;
mod backup;
mod index;
mod mapped;
mod restore;

#[cfg(test)]
mod tests;

pub use api::{ChunkRef, FileInfo, Hash, Repo, Snapshot};
pub(crate) use backup::{Input, backup_with_hooks};
pub(crate) use index::{build_index, lookup_entries, open_restore};
pub(crate) use mapped::{MAP_NAME, MappedIndex, generations};
pub(crate) use restore::restore_with_hooks;

use anyhow::{Context, Result, bail, ensure};
use rayon::{iter::Either, prelude::*};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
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
    /// Generations that lost both manifests or have missing or truncated packs.
    pub(crate) damaged: usize,
}

pub(crate) const BLOCK: usize = 1048576;

/// Ends the id of a snapshot that holds the renders and loose files next to a world,
/// rather than a world.
pub const EXTRAS_SUFFIX: &str = "__mub-extras";

/// Whether snapshot `id` holds files that belong to a world, but no world.
pub fn is_extras(id: &str) -> bool {
    id.ends_with(EXTRAS_SUFFIX)
}

/// A generation is named after the hash of its manifest. The name alone identifies it, so
/// that one without manifests counts as damaged instead of being overlooked.
pub(crate) fn is_generation_dir(dir: &Path) -> bool {
    dir.is_dir()
        && dir.file_name().is_some_and(|n| {
            n != "pending"
                && (n.len() == 64 && n.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
                    || dir.join("manifest").is_file()
                    || dir.join("mirror").is_file())
        })
}

pub(crate) fn dir_name(dir: &Path) -> String {
    dir.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Sizes of the eight data packs, `None` for a missing one.
pub(crate) fn pack_sizes(dir: &Path) -> [Option<u64>; 8] {
    std::array::from_fn(|i| shard(dir, i).metadata().ok().map(|m| m.len()))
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

/// Load every readable snapshot. Objects in a missing or truncated pack are left out of the
/// index, so that a backup stores them again instead of referring to them.
pub(crate) fn open(root: &Path) -> Result<Store> {
    let mut st = Store::default();
    for dir in generations(root)? {
        let Ok((mut s, _)) = meta(&dir) else {
            st.damaged += 1;
            continue;
        };
        let sizes = pack_sizes(&dir);
        let intact: [bool; 8] =
            std::array::from_fn(|i| s.checks.get(i).is_some_and(|c| sizes[i] == Some(c.0)));
        st.damaged += usize::from(intact.contains(&false));
        for (h, l) in std::mem::take(&mut s.new) {
            if intact.get(usize::from(l.shard)) == Some(&true) {
                st.index.insert(h, (st.paths.len(), l));
            }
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

/// What checking one generation found.
#[derive(Default)]
struct GenCheck {
    repaired: bool,
    problems: Vec<String>,
    /// Packs whose content is gone. A single damaged pack counts only once repairing it failed.
    lost: Vec<usize>,
}

fn rebuild_pack(dir: &Path, s: &Snap, i: usize) -> Result<()> {
    let tmp = dir.join("recovery");
    // Left behind by an interrupted repair. It was never part of the snapshot.
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("removing {}", tmp.display()));
        }
        _ => {}
    }
    let lens: Vec<u64> = s.checks.iter().map(|x| x.0).collect();
    let result = xor(dir, &lens, i, &tmp).and_then(|()| {
        ensure!(check(&tmp)? == s.checks[i], "repair mismatch");
        fs::rename(&tmp, shard(dir, i))?;
        Ok(())
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn check_gen(dir: &Path, s: &Snap, manifest: &[u8], repair: bool) -> GenCheck {
    let mut out = GenCheck::default();
    if s.checks.len() != 9 {
        out.problems.push(format!("{}: invalid manifest", s.id));
        out.lost = (0..8).collect();
        return out;
    }
    for name in ["manifest", "mirror"] {
        let p = dir.join(name);
        if fs::read(&p).is_ok_and(|b| b == manifest) {
            continue;
        }
        if !repair {
            out.problems
                .push(format!("{}: bad {name} (repairable)", s.id));
        } else if let Err(e) = fs::write(p, manifest) {
            out.problems
                .push(format!("{}: {name} not repaired: {e}", s.id));
        } else {
            out.repaired = true;
        }
    }
    let bad: Vec<_> = (0..9usize)
        .into_par_iter()
        .filter(|&i| check(&shard(dir, i)).ok() != Some(s.checks[i]))
        .collect();
    match bad[..] {
        [] => {}
        [i] if repair => match rebuild_pack(dir, s, i) {
            Ok(()) => out.repaired = true,
            Err(e) => {
                out.problems
                    .push(format!("{}: pack {i} not repaired: {e:#}", s.id));
                out.lost = bad;
            }
        },
        [i] => out
            .problems
            .push(format!("{}: damaged pack {i} (repairable)", s.id)),
        _ => {
            out.problems.push(format!(
                "{}: damaged packs {bad:?} (more than one, not repairable)",
                s.id
            ));
            out.lost = bad;
        }
    }
    out
}

/// Check every generation, and that each snapshot's objects exist somewhere. Goes on after a
/// problem, so that all of them are repaired or reported.
fn check_repo(root: &Path, repair: bool) -> Result<VerifyReport> {
    let dirs = generations(root)?;
    let mut problems = vec![];
    let mut repaired = 0usize;
    let mut have: HashSet<H> = HashSet::new();
    for dir in &dirs {
        match meta(dir) {
            Ok((s, manifest)) => {
                let found = check_gen(dir, &s, &manifest, repair);
                repaired += usize::from(found.repaired);
                problems.extend(found.problems);
                have.extend(
                    s.new
                        .iter()
                        .filter(|(_, l)| !found.lost.contains(&usize::from(l.shard)))
                        .map(|(h, _)| *h),
                );
            }
            Err(e) => {
                let name = dir_name(dir);
                match lookup_entries(dir) {
                    Some((id, objects)) => {
                        problems.push(format!("{id} ({name}): cannot be restored: {e:#}"));
                        have.extend(objects.into_iter().map(|(h, _)| h));
                    }
                    None => problems.push(format!("{name}: cannot be restored: {e:#}")),
                }
            }
        }
    }
    for dir in &dirs {
        let Ok((s, _)) = meta(dir) else { continue };
        let missing: HashSet<&H> = s
            .files
            .iter()
            .flat_map(|e| &e.parts)
            .filter(|h| !have.contains(*h))
            .collect();
        if !missing.is_empty() {
            problems.push(format!(
                "{}: {} object(s) it needs are missing or damaged",
                s.id,
                missing.len()
            ));
        }
    }
    if !problems.is_empty() {
        const SHOWN: usize = 50;
        let mut msg = format!("{} problem(s) found", problems.len());
        if repair {
            msg = format!("repaired {repaired} generation(s), {msg}");
        }
        for p in problems.iter().take(SHOWN) {
            msg.push_str("\n- ");
            msg.push_str(p);
        }
        if problems.len() > SHOWN {
            msg.push_str(&format!("\n- and {} more", problems.len() - SHOWN));
        }
        bail!(msg);
    }
    Ok(VerifyReport {
        generations_checked: dirs.len(),
        repaired_generations: repaired,
    })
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
    /// Folders of snapshots that are unreadable because both manifests are lost.
    #[serde(default)]
    pub damaged: Vec<String>,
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
    /// Damaged generations noticed while opening the repository. `verify_repo` has the details.
    #[serde(default)]
    pub damaged_generations: usize,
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

#[derive(Clone, Copy)]
pub(crate) enum LockMode {
    Shared,
    Exclusive,
}

fn lock_repo(
    root: &Path,
    allow_repair_marker: bool,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<File> {
    lock_repo_with_mode(root, LockMode::Exclusive, allow_repair_marker, wait, cancel)
}

pub(crate) fn lock_repo_with_mode(
    root: &Path,
    mode: LockMode,
    allow_repair_marker: bool,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<File> {
    let marker = root.join("SOHO");
    let mut lock = match match mode {
        LockMode::Shared => File::options().read(true).open(&marker),
        LockMode::Exclusive => File::options().read(true).write(true).open(&marker),
    } {
        Ok(f) => f,
        Err(err)
            if matches!(mode, LockMode::Exclusive)
                && allow_repair_marker
                && err.kind() == std::io::ErrorKind::NotFound =>
        {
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
        let locked = match mode {
            LockMode::Shared => fs2::FileExt::try_lock_shared(&lock),
            LockMode::Exclusive => fs2::FileExt::try_lock_exclusive(&lock),
        };
        match locked {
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
    // On Windows a second handle cannot read an exclusively locked range, even in this process.
    use std::io::Seek;
    lock.seek(std::io::SeekFrom::Start(0))?;
    let mut version = Vec::new();
    lock.read_to_end(&mut version)?;
    if matches!(mode, LockMode::Exclusive) && allow_repair_marker && version.is_empty() {
        lock.write_all(b"1")?;
        lock.sync_all()?;
    } else {
        ensure!(version == b"1", "unknown Soho repository version");
    }
    Ok(lock)
}

/// List snapshots and total disk usage in a Soho repository.
pub fn list(root: &Path) -> Result<RepoStats> {
    list_with_cancel(root, Duration::from_secs(60), None)
}

/// List snapshots and total disk usage in a Soho repository using a shared read lock,
/// waiting up to `wait` for any active writer to finish.
pub fn list_with_cancel(
    root: &Path,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<RepoStats> {
    let _lock = lock_repo_with_mode(root, LockMode::Shared, false, wait, cancel)?;
    let dirs = generations(root)?;
    let generation_count = dirs.len();
    let (mut snapshots, damaged): (Vec<SnapSummary>, Vec<String>) =
        dirs.par_iter().partition_map(|dir| match meta(dir) {
            Ok((s, _)) => Either::Left(SnapSummary {
                total_bytes: s.files.iter().map(|e| e.size).sum(),
                file_count: s.files.len(),
                id: s.id,
            }),
            Err(_) => Either::Right(dir_name(dir)),
        });
    snapshots.sort_by(|a, b| a.id.cmp(&b.id));
    let total_bytes = usage(root)?;
    Ok(RepoStats {
        snapshots,
        total_bytes,
        generation_count,
        damaged,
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
    let input = Input::Path(src);
    backup_with_hooks(root, input, id, mode.as_str(), &mut st, cancel, on_progress)
}

/// Back up several files and folders into one snapshot, each under its own name in it.
pub fn backup_files(
    root: &Path,
    sources: &[(String, PathBuf)],
    id: String,
    mode: BackupMode,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<BackupReport> {
    let _lock = lock_repo(root, false, Duration::from_secs(60), cancel)?;
    let mut st = open(root)?;
    let input = Input::Named(sources);
    backup_with_hooks(root, input, id, mode.as_str(), &mut st, cancel, on_progress)
}

/// Restore a snapshot from a Soho repository into a new directory or `.zip` file.
/// `dst` appears only once the restore is complete.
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
        .with_context(|| match st.damaged {
            0 => format!("unknown Soho snapshot '{id}'"),
            n => format!("unknown Soho snapshot '{id}' ({n} damaged snapshot(s), see verify)"),
        })?;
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

/// Verify all manifests and packs in a Soho repository, and that every snapshot can be
/// restored from them. The error lists all problems.
pub fn verify_repo(root: &Path) -> Result<VerifyReport> {
    let _lock = lock_repo(root, false, Duration::from_secs(60), None)?;
    check_repo(root, false)
}

/// Verify and repair single-pack or single-manifest corruption (or missing SOHO marker).
/// Repairs what it can; the error lists what is left.
pub fn repair_repo(root: &Path) -> Result<VerifyReport> {
    let _lock = lock_repo(root, true, Duration::from_secs(60), None)?;
    check_repo(root, true)
}
