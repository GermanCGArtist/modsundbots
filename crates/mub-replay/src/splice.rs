use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};

use sha1::{Digest, Sha1};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use mub_base::error::{MubError, Result};
use mub_base::paths::AppPaths;

use super::codec::{
    build_boundary_marker, insert_marker_unique, rewrite_flashback_stream, sort_chunk_entries,
    union_json_value,
};
use super::targets::sanitize_name;
use super::{
    CACHE_BUCKET_SIZE, ChunkMetaEntry, ClipSidecar, FlashbackMeta, MAX_PACKET_BYTES,
    OrderedChunkMap, ReplayMarkerEntry, ReplaySession, ReplaySessionStatus, SpliceOptions,
    SpliceProgress, SpliceResult, SplicedReplayRecord, record_spliced_replay,
};
pub fn splice_session<F>(
    paths: &AppPaths,
    session: &ReplaySession,
    output_zip: Option<&Path>,
    options: &SpliceOptions,
    progress_cb: F,
    cancel_flag: Option<&AtomicBool>,
) -> Result<(SpliceResult, SplicedReplayRecord)>
where
    F: FnMut(SpliceProgress),
{
    if session.status == ReplaySessionStatus::Live {
        return Err(MubError::Replay(format!(
            "Session '{}' is currently live; stop recording before splicing",
            session.session_id
        )));
    }

    let drop_set: HashSet<&str> = options.drop_clip_ids.iter().map(|s| s.as_str()).collect();
    let inputs: Vec<(PathBuf, Option<ClipSidecar>)> = session
        .clips
        .iter()
        .filter(|c| !drop_set.contains(c.clip_id.as_str()))
        .map(|c| (c.zip_path.clone(), Some(c.sidecar.clone())))
        .collect();

    if inputs.is_empty() {
        return Err(MubError::Replay(format!(
            "No clips remaining to splice in session '{}'",
            session.session_id
        )));
    }

    let out_path = match output_zip {
        Some(p) => p.to_path_buf(),
        None => {
            let safe_name = sanitize_name(&options.output_name);
            let safe_sid = sanitize_name(&session.session_id);
            let fname = if safe_name.is_empty() {
                format!("{safe_sid}.zip")
            } else {
                format!("{safe_name}_{safe_sid}.zip")
            };
            paths.replays_spliced_dir().join(fname)
        }
    };

    let res = splice_replays(&inputs, &out_path, options, progress_cb, cancel_flag)?;
    let record = record_spliced_replay(paths, &session.session_id, session.bots.clone(), &res)?;
    Ok((res, record))
}

pub fn splice_replays<F>(
    clip_paths_and_meta: &[(PathBuf, Option<ClipSidecar>)],
    output_zip: &Path,
    options: &SpliceOptions,
    mut progress_cb: F,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SpliceResult>
where
    F: FnMut(SpliceProgress),
{
    if clip_paths_and_meta.is_empty() {
        return Err(MubError::Replay(
            "Cannot splice zero replay clips".to_string(),
        ));
    }

    let total_clips = clip_paths_and_meta.len();
    if let Some(parent) = output_zip.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let tmp_path = output_zip.with_extension(format!("zip.{}.tmp", std::process::id()));
    let result = splice_replays_inner(
        clip_paths_and_meta,
        output_zip,
        &tmp_path,
        options,
        total_clips,
        &mut progress_cb,
        cancel_flag,
    );

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

fn check_cancelled(cancel_flag: Option<&AtomicBool>) -> Result<()> {
    if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return Err(MubError::Replay("Splice cancelled".to_string()));
    }
    Ok(())
}

/// Number of worker threads a splice uses when `SpliceOptions::threads` is 0:
/// every logical core the OS reports, capped at 32.
pub fn default_splice_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 32)
}

fn resolve_splice_threads(requested: usize) -> usize {
    if requested == 0 {
        default_splice_threads()
    } else {
        requested.clamp(1, 64)
    }
}

// ---------------------------------------------------------------------------
// Parallel splice engine
//
// The splice runs as a pipeline inside one `std::thread::scope`:
//   * a pool of N workers pulls jobs from a shared work queue: reading and
//     inflating input entries, SHA-1 hashing chunk-cache packets, rewriting
//     .flashback streams and deflating output entries;
//   * the calling thread coordinates: it hands out jobs through a bounded
//     window (so a project with thousands of clips never holds more than a few
//     units in memory), assigns deduplicated cache indices in deterministic
//     clip order and reports progress;
//   * one writer thread owns the output ZipWriter and raw-copies every
//     pre-compressed entry into it, so compression never serialises on I/O.
// ---------------------------------------------------------------------------

type SpliceJob<'a> = Box<dyn FnOnce() + Send + 'a>;

fn spawn_splice_pool<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    threads: usize,
) -> mpsc::Sender<SpliceJob<'scope>> {
    let (tx, rx) = mpsc::channel::<SpliceJob<'scope>>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..threads {
        let rx = Arc::clone(&rx);
        scope.spawn(move || {
            loop {
                let job = match rx.lock() {
                    Ok(guard) => guard.recv(),
                    Err(_) => break,
                };
                match job {
                    Ok(job) => job(),
                    Err(_) => break,
                }
            }
            // Release cached clip archives (and their file handles) right away.
            SPLICE_ARCHIVES.with(|c| c.borrow_mut().clear());
        });
    }
    tx
}

fn run_guarded<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        Err(MubError::Replay(
            "A splice worker thread panicked".to_string(),
        ))
    })
}

/// State shared by the coordinator, the pool workers and the writer thread.
struct SpliceShared {
    /// Set on the first failure so queued jobs skip their work.
    stop: AtomicBool,
    /// First error raised off the coordinator thread (writer or bucket compression).
    first_err: Mutex<Option<MubError>>,
    /// Bounds how many raw 10,000-packet buckets may wait for compression.
    compress_slots: SpliceSemaphore,
    /// Bucket compression jobs not finished yet.
    pending_compress: std::sync::atomic::AtomicUsize,
}

impl SpliceShared {
    fn fail(&self, e: MubError) {
        if let Ok(mut slot) = self.first_err.lock()
            && slot.is_none()
        {
            *slot = Some(e);
        }
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Counting semaphore that bounds how many raw output buckets wait for compression.
struct SpliceSemaphore {
    permits: Mutex<usize>,
    cv: Condvar,
}

impl SpliceSemaphore {
    fn new(permits: usize) -> Self {
        Self {
            permits: Mutex::new(permits.max(1)),
            cv: Condvar::new(),
        }
    }

    fn acquire(&self) {
        let mut p = self.permits.lock().unwrap_or_else(|e| e.into_inner());
        while *p == 0 {
            p = self.cv.wait(p).unwrap_or_else(|e| e.into_inner());
        }
        *p -= 1;
    }

    fn release(&self) {
        let mut p = self.permits.lock().unwrap_or_else(|e| e.into_inner());
        *p += 1;
        self.cv.notify_one();
    }
}

struct WindowedRun<'a, 'scope> {
    pool: &'a mpsc::Sender<SpliceJob<'scope>>,
    n: usize,
    window: usize,
    ordered: bool,
    stop: &'scope AtomicBool,
    cancel_flag: Option<&'a AtomicBool>,
}

/// Runs `n` jobs on the pool with at most `window` in flight. With `ordered`, results
/// are handed to `consume` strictly in index order; otherwise as soon as they finish.
fn run_windowed<'a, 'scope, T, M, C>(
    cfg: WindowedRun<'a, 'scope>,
    mut make_job: M,
    mut consume: C,
) -> Result<()>
where
    T: Send + 'scope,
    M: FnMut(usize) -> Box<dyn FnOnce() -> Result<T> + Send + 'scope>,
    C: FnMut(usize, T) -> Result<()>,
{
    let WindowedRun {
        pool,
        n,
        window,
        ordered,
        stop,
        cancel_flag,
    } = cfg;
    if n == 0 {
        return Ok(());
    }
    let window = window.max(1);
    let (rtx, rrx) = mpsc::channel::<(usize, Result<T>)>();
    let mut submit = |idx: usize| -> Result<()> {
        let job = make_job(idx);
        let rtx = rtx.clone();
        pool.send(Box::new(move || {
            let res = if stop.load(Ordering::Relaxed) {
                Err(MubError::Replay("Splice aborted".to_string()))
            } else {
                run_guarded(job)
            };
            let _ = rtx.send((idx, res));
        }))
        .map_err(|_| MubError::Replay("Splice worker pool stopped unexpectedly".to_string()))
    };

    let mut next_submit = 0usize;
    while next_submit < n && next_submit < window {
        submit(next_submit)?;
        next_submit += 1;
    }

    let mut finished = 0usize;
    let mut next_ordered = 0usize;
    let mut pending: BTreeMap<usize, Result<T>> = BTreeMap::new();
    while finished < n {
        check_cancelled(cancel_flag)?;
        let (idx, res) = match rrx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(MubError::Replay("Splice workers disconnected".to_string()));
            }
        };
        if ordered {
            pending.insert(idx, res);
            while let Some(res) = pending.remove(&next_ordered) {
                consume(next_ordered, res?)?;
                next_ordered += 1;
                finished += 1;
                if next_submit < n {
                    submit(next_submit)?;
                    next_submit += 1;
                }
            }
        } else {
            consume(idx, res?)?;
            finished += 1;
            if next_submit < n {
                submit(next_submit)?;
                next_submit += 1;
            }
        }
    }
    Ok(())
}

thread_local! {
    static SPLICE_ARCHIVES: std::cell::RefCell<HashMap<PathBuf, ZipArchive<BufReader<File>>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Gives a worker thread its own reader for a clip zip, reused across that clip's jobs.
fn with_clip_archive<T>(
    path: &Path,
    f: impl FnOnce(&mut ZipArchive<BufReader<File>>) -> Result<T>,
) -> Result<T> {
    SPLICE_ARCHIVES.with(|cell| {
        let mut map = cell.borrow_mut();
        if !map.contains_key(path) {
            if map.len() >= 4 {
                map.clear();
            }
            let file = File::open(path).map_err(|e| {
                MubError::Replay(format!("Failed to open clip '{}': {e}", path.display()))
            })?;
            map.insert(path.to_path_buf(), ZipArchive::new(BufReader::new(file))?);
        }
        let archive = map
            .get_mut(path)
            .ok_or_else(|| MubError::Replay("Clip archive cache miss".to_string()))?;
        f(archive)
    })
}

/// Deflates one entry into a single-entry in-memory zip that the writer raw-copies.
fn compress_zip_entry(name: &str, data: &[u8], opts: SimpleFileOptions) -> Result<Vec<u8>> {
    let opts = if data.len() as u64 >= u32::MAX as u64 {
        opts.large_file(true)
    } else {
        opts
    };
    let mut w = ZipWriter::new(Cursor::new(Vec::with_capacity(data.len() / 3 + 256)));
    w.start_file(name, opts)?;
    w.write_all(data)?;
    Ok(w.finish()?.into_inner())
}

struct ClipScan {
    meta: FlashbackMeta,
    /// (is_legacy, cache_file_idx, entry_name), sorted in read order.
    cache_entries: Vec<(bool, u32, String)>,
    icon: Option<Vec<u8>>,
}

fn scan_clip_for_splice(zip_path: &Path, want_icon: bool) -> Result<ClipScan> {
    let file = File::open(zip_path).map_err(|e| {
        MubError::Replay(format!("Failed to open clip '{}': {e}", zip_path.display()))
    })?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;
    let mut meta: FlashbackMeta = {
        let meta_entry = archive.by_name("metadata.json").map_err(|e| {
            MubError::Replay(format!(
                "Clip '{}' missing metadata.json: {e}",
                zip_path.display()
            ))
        })?;
        serde_json::from_reader(BufReader::new(meta_entry))?
    };
    sort_chunk_entries(&mut meta.chunks.0);

    let mut cache_entries: Vec<(bool, u32, String)> = Vec::new();
    for i in 0..archive.len() {
        let Some(Ok(name)) = archive.name_for_index(i) else {
            continue;
        };
        let name = name.into_owned();
        if name == "level_chunk_cache" {
            cache_entries.push((true, 0, name));
        } else if let Some(rest) = name.strip_prefix("level_chunk_caches/")
            && !rest.is_empty()
            && let Ok(idx) = rest.parse::<u32>()
        {
            cache_entries.push((false, idx, name));
        }
    }
    cache_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut icon = None;
    if want_icon && let Ok(mut icon_entry) = archive.by_name("icon.png") {
        let mut buf = Vec::new();
        if icon_entry.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
            icon = Some(buf);
        }
    }

    Ok(ClipScan {
        meta,
        cache_entries,
        icon,
    })
}

/// One decoded `level_chunk_caches/N` entry: its raw bytes plus the packet table.
struct DecodedCacheUnit {
    data: Vec<u8>,
    /// (old cache index, start of the length prefix, prefix + payload length, SHA-1)
    packets: Vec<(u32, usize, usize, [u8; 20])>,
}

fn decode_cache_unit(
    zip_path: &Path,
    is_legacy: bool,
    cache_file_idx: u32,
    entry_name: &str,
    hash: bool,
) -> Result<DecodedCacheUnit> {
    let data = with_clip_archive(zip_path, |archive| {
        let mut entry = archive.by_name(entry_name)?;
        let mut data = Vec::with_capacity(entry.size().min(MAX_PACKET_BYTES as u64 * 4) as usize);
        entry.read_to_end(&mut data)?;
        Ok(data)
    })?;

    let mut packets = Vec::new();
    let mut pos = 0usize;
    let mut local_idx: u32 = 0;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return Err(MubError::Replay(format!(
                "Corrupt chunk cache entry '{entry_name}' in '{}': unexpected EOF inside length prefix",
                zip_path.display()
            )));
        }
        let pkt_len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        if pkt_len > MAX_PACKET_BYTES {
            return Err(MubError::Replay(format!(
                "Corrupt chunk cache entry '{entry_name}' in '{}': packet length {pkt_len} exceeds limit",
                zip_path.display()
            )));
        }
        let end = pos + 4 + pkt_len;
        if end > data.len() {
            return Err(MubError::Replay(format!(
                "Corrupt chunk cache entry '{entry_name}' in '{}': truncated packet",
                zip_path.display()
            )));
        }
        let old_idx = if is_legacy {
            local_idx
        } else {
            cache_file_idx
                .checked_mul(CACHE_BUCKET_SIZE as u32)
                .and_then(|base| base.checked_add(local_idx))
                .ok_or_else(|| MubError::Replay("Chunk cache index overflow".into()))?
        };
        local_idx = local_idx
            .checked_add(1)
            .ok_or_else(|| MubError::Replay("Local chunk cache index overflow".into()))?;
        let digest: [u8; 20] = if hash {
            Sha1::digest(&data[pos + 4..end]).into()
        } else {
            [0u8; 20]
        };
        packets.push((old_idx, pos, end - pos, digest));
        pos = end;
    }
    Ok(DecodedCacheUnit { data, packets })
}

fn splice_replays_inner<F>(
    clip_paths_and_meta: &[(PathBuf, Option<ClipSidecar>)],
    output_zip: &Path,
    tmp_path: &Path,
    options: &SpliceOptions,
    total_clips: usize,
    progress_cb: &mut F,
    cancel_flag: Option<&AtomicBool>,
) -> Result<SpliceResult>
where
    F: FnMut(SpliceProgress),
{
    let threads = resolve_splice_threads(options.threads);
    let shared = SpliceShared {
        stop: AtomicBool::new(false),
        first_err: Mutex::new(None),
        compress_slots: SpliceSemaphore::new(threads),
        pending_compress: std::sync::atomic::AtomicUsize::new(0),
    };
    let res = std::thread::scope(|scope| {
        let r = splice_parallel(
            ParallelSpliceInput {
                scope,
                shared: &shared,
                threads,
                clip_paths_and_meta,
                output_zip,
                tmp_path,
                options,
                total_clips,
                cancel_flag,
            },
            progress_cb,
        );
        if r.is_err() {
            shared.stop.store(true, Ordering::Relaxed);
        }
        r
    });
    match res {
        Ok(v) => Ok(v),
        Err(e) => {
            if cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                return Err(MubError::Replay("Splice cancelled".to_string()));
            }
            let root = shared.first_err.lock().ok().and_then(|mut s| s.take());
            Err(root.unwrap_or(e))
        }
    }
}

struct ParallelSpliceInput<'a, 'scope> {
    scope: &'scope std::thread::Scope<'scope, 'a>,
    shared: &'scope SpliceShared,
    threads: usize,
    clip_paths_and_meta: &'scope [(PathBuf, Option<ClipSidecar>)],
    output_zip: &'a Path,
    tmp_path: &'a Path,
    options: &'a SpliceOptions,
    total_clips: usize,
    cancel_flag: Option<&'a AtomicBool>,
}

fn splice_parallel<'a, 'scope, F>(
    input: ParallelSpliceInput<'a, 'scope>,
    progress_cb: &mut F,
) -> Result<SpliceResult>
where
    F: FnMut(SpliceProgress),
{
    let ParallelSpliceInput {
        scope,
        shared,
        threads,
        clip_paths_and_meta,
        output_zip,
        tmp_path,
        options,
        total_clips,
        cancel_flag,
    } = input;
    let started = std::time::Instant::now();
    let stop = &shared.stop;
    let pool = spawn_splice_pool(scope, threads);
    let window = threads * 2;
    let thread_note = if threads == 1 {
        "1 thread".to_string()
    } else {
        format!("{threads} threads")
    };

    // Step 1: read metadata.json + the cache entry list of every clip in parallel,
    // and verify that all clips share one data_version.
    progress_cb(SpliceProgress {
        phase: "scan".to_string(),
        current_clip: 0,
        total_clips,
        message: format!("Reading clip metadata ({thread_note})"),
        fraction: 0.0,
    });
    let mut scans: Vec<ClipScan> = Vec::with_capacity(total_clips);
    let mut expected_data_version: Option<i64> = None;
    run_windowed(
        WindowedRun {
            pool: &pool,
            n: total_clips,
            window,
            ordered: true,
            stop,
            cancel_flag,
        },
        |idx| {
            let path = &clip_paths_and_meta[idx].0;
            Box::new(move || scan_clip_for_splice(path, true))
        },
        |idx, mut scan: ClipScan| {
            let meta = &scan.meta;
            match expected_data_version {
                None => expected_data_version = Some(meta.data_version),
                Some(v) if v != meta.data_version => {
                    return Err(MubError::Replay(format!(
                        "Incompatible data_version in clip #{} ('{}'): expected {}, got {}",
                        idx + 1,
                        clip_paths_and_meta[idx].0.display(),
                        v,
                        meta.data_version
                    )));
                }
                _ => {}
            }
            if scans.iter().any(|s| s.icon.is_some()) {
                scan.icon = None;
            }
            scans.push(scan);
            Ok(())
        },
    )?;

    let data_version = expected_data_version.unwrap_or(0);
    let deflate_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(1));

    // Writer thread: owns the output zip and raw-copies pre-compressed entries into it.
    let out_file = BufWriter::with_capacity(4 * 1024 * 1024, File::create(tmp_path)?);
    let (wtx, wrx) = mpsc::sync_channel::<Vec<u8>>(threads.max(2));
    let writer = scope.spawn(move || -> Result<ZipWriter<BufWriter<File>>> {
        let mut out_zip = ZipWriter::new(out_file);
        let mut err: Option<MubError> = None;
        for packed in wrx {
            if err.is_some() {
                continue; // keep draining so producers never block
            }
            let r = (|| -> Result<()> {
                let mut ar = ZipArchive::new(Cursor::new(packed))?;
                let f = ar.by_index_raw(0)?;
                out_zip.raw_copy_file(f)?;
                Ok(())
            })();
            if let Err(e) = r {
                shared.stop.store(true, Ordering::Relaxed);
                err = Some(e);
            }
        }
        match err {
            Some(e) => {
                let msg = e.to_string();
                shared.fail(e);
                Err(MubError::Replay(msg))
            }
            None => Ok(out_zip),
        }
    });

    // Step 2 (Pass 1): decode + hash every chunk cache entry on the pool; assign
    // deduplicated indices in clip order on this thread; compress buckets of
    // 10,000 unique packets on the pool.
    let cache_units: Vec<(usize, bool, u32, String)> = scans
        .iter_mut()
        .enumerate()
        .flat_map(|(clip_idx, s)| {
            std::mem::take(&mut s.cache_entries)
                .into_iter()
                .map(move |(legacy, idx, name)| (clip_idx, legacy, idx, name))
        })
        .collect();
    let total_cache_units = cache_units.len();
    let total_chunks: usize = scans.iter().map(|s| s.meta.chunks.0.len()).sum();
    // Progress weights: pass 1 = 0..0.5, pass 2 = 0.5..0.97, finalize = rest.
    let pass1_share = if total_chunks == 0 { 0.95 } else { 0.5 };

    let mut seen_hashes: HashMap<[u8; 20], u32> = HashMap::new();
    let mut clip_remaps: Vec<HashMap<u32, u32>> =
        (0..total_clips).map(|_| HashMap::new()).collect();
    let mut next_new_idx: u32 = 0;
    let mut total_chunk_packets: u64 = 0;
    let mut unique_chunk_packets: u64 = 0;
    let mut raw_chunk_bytes: u64 = 0;
    let mut deduped_chunk_bytes: u64 = 0;
    let mut current_cache_buf: Vec<u8> = Vec::with_capacity(1024 * 1024);
    let mut current_cache_packets: usize = 0;
    let mut out_cache_file_idx: usize = 0;
    let dedup = options.deduplicate_chunks;

    let submit_bucket = |bucket_idx: usize, buf: Vec<u8>| -> Result<()> {
        shared.compress_slots.acquire();
        let wtx = wtx.clone();
        shared.pending_compress.fetch_add(1, Ordering::SeqCst);
        let job: SpliceJob<'scope> = Box::new(move || {
            let r = if stop.load(Ordering::Relaxed) {
                Ok(())
            } else {
                run_guarded(|| {
                    let packed = compress_zip_entry(
                        &format!("level_chunk_caches/{bucket_idx}"),
                        &buf,
                        deflate_opts,
                    )?;
                    drop(buf);
                    wtx.send(packed)
                        .map_err(|_| MubError::Replay("Splice writer stopped".to_string()))
                })
            };
            if let Err(e) = r {
                shared.fail(e);
            }
            shared.pending_compress.fetch_sub(1, Ordering::SeqCst);
            shared.compress_slots.release();
        });
        pool.send(job)
            .map_err(|_| MubError::Replay("Splice worker pool stopped unexpectedly".to_string()))
    };

    let mut last_progress_clip = usize::MAX;
    run_windowed(
        WindowedRun {
            pool: &pool,
            n: total_cache_units,
            window,
            ordered: true,
            stop,
            cancel_flag,
        },
        |unit_idx| {
            let (clip_idx, legacy, cache_idx, ref name) = cache_units[unit_idx];
            let path = clip_paths_and_meta[clip_idx].0.as_path();
            let name = name.clone();
            Box::new(move || decode_cache_unit(path, legacy, cache_idx, &name, dedup))
        },
        |unit_idx, unit: DecodedCacheUnit| {
            let clip_idx = cache_units[unit_idx].0;
            if clip_idx != last_progress_clip || unit_idx + 1 == total_cache_units {
                last_progress_clip = clip_idx;
                progress_cb(SpliceProgress {
                    phase: "dedup_chunks".to_string(),
                    current_clip: clip_idx + 1,
                    total_clips,
                    message: format!(
                        "Pass 1/2: Deduplicating chunk caches for clip {}/{} ({thread_note})",
                        clip_idx + 1,
                        total_clips
                    ),
                    fraction: pass1_share * (unit_idx as f32 / total_cache_units.max(1) as f32),
                });
            }
            let remap = &mut clip_remaps[clip_idx];
            for &(old_idx, start, len, digest) in &unit.packets {
                total_chunk_packets += 1;
                raw_chunk_bytes += len as u64;
                let existing = if dedup {
                    seen_hashes.get(&digest).copied()
                } else {
                    None
                };
                let assigned = match existing {
                    Some(idx) => idx,
                    None => {
                        let new_idx = next_new_idx;
                        next_new_idx = next_new_idx.checked_add(1).ok_or_else(|| {
                            MubError::Replay("Output chunk cache index overflow".into())
                        })?;
                        if dedup {
                            seen_hashes.insert(digest, new_idx);
                        }
                        unique_chunk_packets += 1;
                        deduped_chunk_bytes += len as u64;
                        current_cache_buf.extend_from_slice(&unit.data[start..start + len]);
                        current_cache_packets += 1;
                        if current_cache_packets >= CACHE_BUCKET_SIZE {
                            let full = std::mem::replace(
                                &mut current_cache_buf,
                                Vec::with_capacity(1024 * 1024),
                            );
                            submit_bucket(out_cache_file_idx, full)?;
                            out_cache_file_idx += 1;
                            current_cache_packets = 0;
                        }
                        new_idx
                    }
                };
                remap.insert(old_idx, assigned);
            }
            Ok(())
        },
    )?;
    if !current_cache_buf.is_empty() {
        let rest = std::mem::take(&mut current_cache_buf);
        submit_bucket(out_cache_file_idx, rest)?;
    }
    drop(seen_hashes);

    // Step 3 (Pass 2): rewrite + compress every .flashback chunk on the pool. Output
    // names are fixed up front (c0, c1, ... in clip order), so jobs finish in any order.
    let mut chunk_units: Vec<(usize, String, String)> = Vec::with_capacity(total_chunks);
    let mut out_chunks: Vec<(String, ChunkMetaEntry)> = Vec::with_capacity(total_chunks);
    for (clip_idx, scan) in scans.iter().enumerate() {
        for (in_chunk_idx, (in_chunk_name, chunk_meta)) in scan.meta.chunks.0.iter().enumerate() {
            let out_chunk_name = format!("c{}.flashback", out_chunks.len());
            let mut out_meta = chunk_meta.clone();
            if clip_idx > 0 && in_chunk_idx == 0 {
                out_meta.force_play_snapshot = true;
            }
            chunk_units.push((clip_idx, in_chunk_name.clone(), out_chunk_name.clone()));
            out_chunks.push((out_chunk_name, out_meta));
        }
    }
    let clip_remaps: Arc<Vec<HashMap<u32, u32>>> = Arc::new(clip_remaps);
    let mut chunks_done = 0usize;
    let mut max_clip_done = 0usize;
    run_windowed(
        WindowedRun {
            pool: &pool,
            n: total_chunks,
            window,
            ordered: false,
            stop,
            cancel_flag,
        },
        |i| {
            let (clip_idx, ref in_name, ref out_name) = chunk_units[i];
            let zip_path = clip_paths_and_meta[clip_idx].0.as_path();
            let remaps = Arc::clone(&clip_remaps);
            let wtx = wtx.clone();
            let in_name = in_name.clone();
            let out_name = out_name.clone();
            Box::new(move || -> Result<()> {
                let in_name = in_name.as_str();
                let remap = &remaps[clip_idx];
                let raw_stream = with_clip_archive(zip_path, |archive| {
                    let mut entry = archive.by_name(in_name).map_err(|e| {
                        MubError::Replay(format!(
                            "Clip '{}' missing chunk '{in_name}': {e}",
                            zip_path.display()
                        ))
                    })?;
                    let mut raw = Vec::with_capacity(entry.size() as usize);
                    entry.read_to_end(&mut raw)?;
                    Ok(raw)
                })?;
                let rewritten = rewrite_flashback_stream(&raw_stream, remap).map_err(|e| {
                    MubError::Replay(format!(
                        "Failed rewriting '{in_name}' in '{}': {e}",
                        zip_path.display()
                    ))
                })?;
                drop(raw_stream);
                let packed = compress_zip_entry(&out_name, &rewritten, deflate_opts)?;
                drop(rewritten);
                wtx.send(packed)
                    .map_err(|_| MubError::Replay("Splice writer stopped".to_string()))
            })
        },
        |i, ()| {
            chunks_done += 1;
            max_clip_done = max_clip_done.max(chunk_units[i].0 + 1);
            progress_cb(SpliceProgress {
                phase: "rewrite_streams".to_string(),
                current_clip: max_clip_done,
                total_clips,
                message: format!(
                    "Pass 2/2: Rewriting stream chunk {chunks_done}/{total_chunks} ({thread_note})"
                ),
                fraction: pass1_share
                    + (0.97 - pass1_share) * (chunks_done as f32 / total_chunks.max(1) as f32),
            });
            Ok(())
        },
    )?;

    // Wait for the last chunk-cache buckets to finish compressing.
    while shared.pending_compress.load(Ordering::SeqCst) > 0 {
        check_cancelled(cancel_flag)?;
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if shared.stop.load(Ordering::Relaxed) {
        return Err(MubError::Replay("Splice aborted".to_string()));
    }
    check_cancelled(cancel_flag)?;

    // Merge markers and metadata (cheap, sequential).
    let mut cumulative_ticks: u64 = 0;
    let mut merged_markers: BTreeMap<String, ReplayMarkerEntry> = BTreeMap::new();
    let mut markers_written: usize = 0;
    let mut merged_mod_versions: BTreeMap<String, String> = BTreeMap::new();
    let mut merged_custom_ns = serde_json::Value::Null;
    let mut merged_dh_paths = serde_json::Value::Null;
    for (clip_idx, ((_, sidecar_opt), scan)) in
        clip_paths_and_meta.iter().zip(scans.iter()).enumerate()
    {
        let meta = &scan.meta;
        if clip_idx > 0 && options.insert_handoff_markers {
            let prev_sidecar = clip_paths_and_meta[clip_idx - 1].1.as_ref();
            let marker = build_boundary_marker(prev_sidecar, sidecar_opt.as_ref(), clip_idx);
            insert_marker_unique(&mut merged_markers, cumulative_ticks, marker);
            markers_written += 1;
        }
        for (tick_str, marker) in &meta.replay_markers {
            if let Ok(local_tick) = tick_str.trim().parse::<u64>() {
                let shifted_tick = cumulative_ticks.saturating_add(local_tick);
                insert_marker_unique(&mut merged_markers, shifted_tick, marker.clone());
                markers_written += 1;
            }
        }
        cumulative_ticks = cumulative_ticks.saturating_add(meta.total_ticks);
        for (k, v) in &meta.mod_versions {
            merged_mod_versions
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        union_json_value(
            &mut merged_custom_ns,
            &meta.custom_namespaces_for_registries,
        );
        union_json_value(&mut merged_dh_paths, &meta.distant_horizon_paths);
    }

    progress_cb(SpliceProgress {
        phase: "finalize".to_string(),
        current_clip: total_clips,
        total_clips,
        message: "Writing merged metadata.json and finalizing archive...".to_string(),
        fraction: 0.98,
    });

    let mut base_extra = scans
        .first()
        .map(|s| s.meta.extra.clone())
        .unwrap_or_default();
    base_extra.remove("flashback_pid");
    base_extra.retain(|_, v| !v.is_null());
    let icon_bytes = scans.iter_mut().find_map(|s| s.icon.take());
    let chunk_count = out_chunks.len();

    let out_meta = FlashbackMeta {
        uuid: Uuid::new_v4().to_string(),
        name: options.output_name.clone(),
        total_ticks: cumulative_ticks,
        data_version,
        flashback_pid: None,
        chunks: OrderedChunkMap(out_chunks),
        replay_markers: merged_markers,
        mod_versions: merged_mod_versions,
        custom_namespaces_for_registries: merged_custom_ns,
        distant_horizon_paths: merged_dh_paths,
        extra: base_extra,
    };
    let meta_json = serde_json::to_string_pretty(&out_meta)?;

    // Hand the writer its last entries, then take the archive back to finish it.
    drop(pool);
    drop(wtx);
    let mut out_zip = writer
        .join()
        .map_err(|_| MubError::Replay("Splice writer thread panicked".to_string()))??;

    out_zip.start_file("metadata.json", deflate_opts)?;
    out_zip.write_all(meta_json.as_bytes())?;
    if let Some(icon) = icon_bytes {
        out_zip.start_file("icon.png", deflate_opts)?;
        out_zip.write_all(&icon)?;
    }

    let finished = out_zip.finish()?;
    finished
        .into_inner()
        .map_err(|e| MubError::Io(e.into_error()))?
        .sync_all()?;

    std::fs::rename(tmp_path, output_zip)?;
    let output_bytes = std::fs::metadata(output_zip)?.len();
    tracing::info!(
        "Spliced {total_clips} clip(s) into '{}' with {threads} thread(s) in {:.2}s",
        output_zip.display(),
        started.elapsed().as_secs_f64()
    );

    Ok(SpliceResult {
        output_path: output_zip.to_path_buf(),
        output_name: options.output_name.clone(),
        clip_count: total_clips,
        chunk_count,
        total_ticks: cumulative_ticks,
        output_bytes,
        total_chunk_packets,
        unique_chunk_packets,
        raw_chunk_bytes,
        deduped_chunk_bytes,
        markers_written,
        data_version,
        threads_used: threads,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}
