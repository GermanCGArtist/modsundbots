type PackCell = std::sync::OnceLock<std::io::Result<memmap2::Mmap>>;
struct Reader<'a> {
    st: &'a Store,
    maps: Vec<PackCell>,
}
#[derive(Clone, Copy)]
struct Part<'a> {
    data: &'a [u8],
    size: usize,
}
thread_local! {
    static DECODER:std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>>=const{std::cell::RefCell::new(None)};
}
impl Part<'_> {
    fn write(self, out: &mut [u8]) -> Result<()> {
        if self.size == self.data.len() {
            out.copy_from_slice(self.data);
            return Ok(());
        }
        DECODER.with(|slot| -> Result<()> {
            let mut slot = slot.borrow_mut();
            if slot.is_none() {
                *slot = Some(zstd::bulk::Decompressor::new()?)
            }
            let n = slot
                .as_mut()
                .unwrap()
                .decompress_to_buffer(self.data, out)?;
            ensure!(n == out.len(), "short decoded object");
            Ok(())
        })
    }
}
impl<'a> Reader<'a> {
    fn new(st: &'a Store) -> Self {
        Self {
            st,
            maps: (0..st.paths.len() * 8)
                .map(|_| std::sync::OnceLock::new())
                .collect(),
        }
    }
    fn part(&self, h: &H) -> Result<Part<'_>> {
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
fn assemble(e: &Entry, parts: &[Part<'_>]) -> Result<Vec<u8>> {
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
#[cfg(test)]
fn restore(st: &Store, s: &Snap, dst: &Path, zipout: bool) -> Result<()> {
    restore_with_hooks(st, s, dst, zipout, None, &mut |_, _| {})
}

fn restore_with_hooks(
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
                        if depth != 0 {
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
            .zip(plans)
            .map(|(e, parts)| -> Result<Vec<u8>> {
                safe(&e.name)?;
                let b = assemble(e, &parts)?;
                if zipout {
                    return Ok(b);
                }
                let out = dst.join(&e.name);
                if e.name.ends_with('/') {
                    fs::create_dir_all(out)?
                } else {
                    fs::create_dir_all(out.parent().unwrap())?;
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
            for (e, b) in batch.iter().zip(outputs) {
                if e.name.ends_with('/') {
                    z.add_directory(&e.name, opts)?
                } else {
                    z.start_file(&e.name, opts)?;
                    z.write_all(&b)?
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
#[cfg(test)]
fn compare(s: &Snap, dst: &Path, base: &Path) -> Result<usize> {
    let expected = s.files.iter().filter(|e| !e.name.ends_with('/')).count();
    let count = |p: &Path| -> Result<usize> {
        let mut n = 0;
        for f in walkdir::WalkDir::new(p) {
            if f?.file_type().is_file() {
                n += 1
            }
        }
        Ok(n)
    };
    ensure!(count(dst)? == expected, "restored file count");
    let mut different = 0;
    if base.is_dir() {
        different = s
            .files
            .par_iter()
            .filter(|e| !e.name.ends_with('/'))
            .map(|e| -> Result<usize> {
                let b = fs::read(dst.join(&e.name))?;
                ensure!(hash(&b) == e.digest, "output changed");
                Ok(usize::from(
                    fs::read(base.join(&e.name)).ok().as_ref() != Some(&b),
                ))
            })
            .collect::<Result<Vec<_>>>()?
            .iter()
            .sum();
        different += count(base)?.saturating_sub(expected);
    }
    if !base.is_dir() || different > 0 {
        let mut z = ZipArchive::new(File::open(base.with_extension("zip"))?)?;
        ensure!(z.len() == s.files.len(), "archive size");
        for (i, e) in s.files.iter().enumerate() {
            let mut f = z.by_index(i)?;
            ensure!(e.name == f.name(), "zip order");
            if !f.is_dir() {
                let mut b = vec![];
                f.read_to_end(&mut b)?;
                ensure!(fs::read(dst.join(&e.name))? == b, "zip mismatch")
            }
        }
    }
    Ok(different)
}
#[cfg(test)]
fn run(st: &Store, root: &Path, src: &Path) -> Result<()> {
    let mut sorted: Vec<_> = st.snaps.iter().collect();
    sorted.sort_by_key(|s| &s.id);
    let scratch = root.join("rebuild.tmp");
    ensure!(!scratch.exists(), "scratch exists");
    for (i, s) in sorted.iter().enumerate() {
        let mut base = None;
        for item in src.join(&s.id).read_dir()? {
            let p = item?.path();
            if p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("archive-")
                && p.extension().is_some_and(|x| x == "zip")
            {
                base = Some(p.with_extension(""))
            }
        }
        let base = base.context("missing archive")?;
        let n = s.files.iter().map(|e| e.size).sum::<u64>();
        ensure!(usage(root)? + n < 396_000_000_000, "budget");
        space(root, n)?;
        for rep in 0..if i == 0 || i == sorted.len() / 2 || i + 1 == sorted.len() {
            3
        } else {
            1
        } {
            let t = Instant::now();
            restore(st, s, &scratch, false)?;
            let seconds = t.elapsed().as_secs_f64();
            let diff = if rep == 0 {
                compare(s, &scratch, &base)?
            } else {
                0
            };
            println!(
                "{}",
                serde_json::json!({"id":s.id,"restore":seconds,"rep":rep,"files":s.files.len(),"folder":base.is_dir(),"differences":diff})
            );
            fs::remove_dir_all(&scratch)?;
        }
    }
    Ok(())
}
