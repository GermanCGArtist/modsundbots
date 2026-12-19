use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;

use crate::backup::STREAM_THRESHOLD;
use crate::{Entry, H, Snap, Store, hash, safe, shard};

type PackCell = std::sync::OnceLock<std::io::Result<memmap2::Mmap>>;
pub(crate) struct Reader<'a> {
    pub(crate) st: &'a Store,
    maps: Vec<PackCell>,
}
#[derive(Clone, Copy)]
pub(crate) struct Part<'a> {
    data: &'a [u8],
    pub(crate) size: usize,
}
thread_local! {
    static DECODER:std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>>=const{std::cell::RefCell::new(None)};
}
impl Part<'_> {
    pub(crate) fn write(self, out: &mut [u8]) -> Result<()> {
        if self.size == self.data.len() {
            out.copy_from_slice(self.data);
            return Ok(());
        }
        DECODER.with(|slot| -> Result<()> {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(zstd::bulk::Decompressor::new()?)
            }
            let decoder = slot.as_mut().context("missing zstd decompressor")?;
            let n = decoder.decompress_to_buffer(self.data, out)?;
            ensure!(n == out.len(), "short decoded object");
            Ok(())
        })
    }
}
impl<'a> Reader<'a> {
    pub(crate) fn new(st: &'a Store) -> Self {
        Self {
            st,
            maps: (0..st.paths.len() * 8)
                .map(|_| std::sync::OnceLock::new())
                .collect(),
        }
    }
    pub(crate) fn part(&self, h: &H) -> Result<Part<'_>> {
        let (p, l) = self.st.locate(h)?;
        ensure!(l.shard < 8, "invalid shard");
        if l.len == 0 {
            ensure!(l.orig == 0, "empty object");
            return Ok(Part { data: &[], size: 0 });
        }
        let map = self.maps[p * 8 + l.shard as usize]
            .get_or_init(|| {
                let f = File::open(shard(&self.st.paths[p], l.shard as usize))?;
                // Published packs are immutable for the lifetime of this reader.
                unsafe { memmap2::Mmap::map(&f) }
            })
            .as_ref()
            .map_err(|e| anyhow::anyhow!("mapping pack: {e}"))?;
        let data = map
            .get(l.off as usize..)
            .and_then(|b| b.get(..l.len as usize))
            .context("short pack")?;
        Ok(Part {
            data,
            size: l.orig as usize,
        })
    }
}
pub(crate) fn assemble(e: &Entry, parts: &[Part<'_>]) -> Result<Vec<u8>> {
    let mut b = vec![0; e.size as usize];
    let mut tail = &mut b[..];
    for part in parts {
        let (out, next) = tail
            .split_at_mut_checked(part.size)
            .context("oversized part")?;
        part.write(out)?;
        tail = next;
    }
    ensure!(
        tail.is_empty() && hash(&b) == e.digest,
        "failed hash {}",
        e.name
    );
    Ok(b)
}
fn write_parts(
    entry: &Entry,
    parts: &[Part<'_>],
    mut output: impl Write,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<()> {
    let mut buffer = Vec::new();
    let mut remaining = entry.size;
    let mut digest = blake3::Hasher::new();
    for part in parts {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            bail!("restore cancelled");
        }
        remaining = remaining
            .checked_sub(part.size as u64)
            .context("oversized part")?;
        buffer.resize(part.size, 0);
        part.write(&mut buffer)?;
        output.write_all(&buffer)?;
        digest.update(&buffer);
    }
    ensure!(
        remaining == 0 && digest.finalize().as_bytes() == &entry.digest,
        "failed hash {}",
        entry.name
    );
    Ok(())
}

#[cfg(test)]
pub(crate) fn restore(st: &Store, s: &Snap, dst: &Path, zipout: bool) -> Result<()> {
    restore_with_hooks(st, s, dst, zipout, None, &mut |_, _| {})
}

pub(crate) fn restore_with_hooks(
    st: &Store,
    s: &Snap,
    dst: &Path,
    zipout: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_progress: &mut dyn FnMut(usize, usize),
) -> Result<()> {
    let reader = Reader::new(st);
    let depth = std::env::var("SOHO_READ_AHEAD")
        .unwrap_or_else(|_| "2".into())
        .parse::<usize>()?;
    ensure!(depth <= 16, "read ahead must be 0..16");
    let mut zip = if zipout {
        Some(zip::ZipWriter::new(BufWriter::new(File::create_new(dst)?)))
    } else {
        fs::create_dir(dst)?;
        None
    };
    let prepare = |batch: &[Entry]| {
        batch
            .par_iter()
            .map(|e| {
                e.parts
                    .iter()
                    .map(|h| {
                        let part = reader.part(h)?;
                        if depth != 0 && e.size < STREAM_THRESHOLD {
                            for page in part.data.chunks(4096) {
                                std::hint::black_box(page[0]);
                            }
                        }
                        Ok(part)
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()
    };
    let mut consume = |batch: &[Entry], plans: Vec<Vec<Part<'_>>>| -> Result<()> {
        let outputs = batch
            .par_iter()
            .zip(&plans)
            .map(|(e, parts)| -> Result<Vec<u8>> {
                safe(&e.name)?;
                if e.size >= STREAM_THRESHOLD {
                    if !zipout {
                        let out = dst.join(&e.name);
                        if let Some(parent) = out.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        write_parts(
                            e,
                            parts,
                            File::create_new(&out)
                                .with_context(|| format!("creating {}", out.display()))?,
                            cancel,
                        )?;
                    }
                    return Ok(vec![]);
                }
                let b = assemble(e, parts)?;
                if zipout {
                    return Ok(b);
                }
                let out = dst.join(&e.name);
                if e.name.ends_with('/') {
                    fs::create_dir_all(out)?
                } else {
                    if let Some(parent) = out.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    File::create_new(&out)
                        .with_context(|| format!("creating {}", out.display()))?
                        .write_all(&b)?;
                }
                Ok(vec![])
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(z) = zip.as_mut() {
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for ((e, b), parts) in batch.iter().zip(outputs).zip(plans) {
                if e.name.ends_with('/') {
                    z.add_directory(&e.name, opts)?
                } else {
                    z.start_file(&e.name, opts.large_file(e.size >= u32::MAX as u64))?;
                    if e.size >= STREAM_THRESHOLD {
                        write_parts(e, &parts, &mut *z, cancel)?;
                    } else {
                        z.write_all(&b)?;
                    }
                }
            }
        }
        Ok(())
    };
    let total_files = s.files.len();
    let mut done_files = 0usize;
    if depth == 0 {
        for batch in s.files.chunks(32) {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                bail!("restore cancelled");
            }
            consume(batch, prepare(batch)?)?;
            done_files += batch.len();
            on_progress(done_files, total_files);
        }
    } else {
        std::thread::scope(|scope| -> Result<()> {
            let (tx, rx) = std::sync::mpsc::sync_channel(depth);
            scope.spawn(move || {
                for batch in s.files.chunks(32) {
                    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                        break;
                    }
                    if tx.send((batch, prepare(batch))).is_err() {
                        break;
                    }
                }
            });
            for (batch, plans) in rx {
                if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                    bail!("restore cancelled");
                }
                consume(batch, plans?)?;
                done_files += batch.len();
                on_progress(done_files, total_files);
            }
            Ok(())
        })?;
    }
    if let Some(z) = zip {
        z.finish()?.flush()?
    }
    Ok(())
}
