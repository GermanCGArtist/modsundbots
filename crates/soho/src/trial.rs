// Compare incremental payload sizes. No experiment modifies a repository.
fn record(b: &[u8], slot: usize) -> Option<&[u8]> {
    let w = u32::from_be_bytes(b.get(slot..slot + 4)?.try_into().ok()?) as usize;
    let a = (w >> 8) * 4096;
    if a < 8192 {
        return None;
    }
    let n = u32::from_be_bytes(b.get(a..a + 4)?.try_into().ok()?) as usize;
    b.get(a..a + 4 + n)
}
fn delta(base: &[u8], target: &[u8]) -> Result<usize> {
    let data = zstd::bulk::Compressor::with_dictionary(3, base)?.compress(target)?;
    ensure!(
        zstd::bulk::Decompressor::with_dictionary(base)?.decompress(&data, target.len())? == target,
        "bad delta"
    );
    Ok(data.len())
}
fn inflate(b: &[u8]) -> Result<Vec<u8>> {
    let mut v = vec![];
    flate2::read::ZlibDecoder::new(b)
        .take(16 * 1024 * 1024)
        .read_to_end(&mut v)?;
    ensure!(v.len() < 16 * 1024 * 1024, "NBT too large");
    Ok(v)
}
fn trial(a: &Path, b: &Path) -> Result<()> {
    let mut left = ZipArchive::new(File::open(a)?)?;
    let mut right = ZipArchive::new(File::open(b)?)?;
    let mut ids = vec![];
    for i in 0..right.len() {
        let f = right.by_index_raw(i)?;
        if f.name().ends_with(".mca")
            && f.size() < 64 << 20
            && let Ok(g) = left.by_name(f.name())
            && g.size() < 64 << 20
            && g.crc32() != f.crc32()
        {
            ids.push(i)
        }
    }
    let mut totals = [0u64; 13];
    let start = Instant::now();
    for &i in ids.iter().step_by(ids.len().div_ceil(48).max(1)).take(48) {
        let mut f = right.by_index(i)?;
        let mut g = left.by_name(f.name())?;
        let (mut x, mut y) = (vec![], vec![]);
        g.read_to_end(&mut x)?;
        f.read_to_end(&mut y)?;
        let (Some(p), Some(q)) = (ranges(&x), ranges(&y)) else {
            continue;
        };
        let mut seen: HashSet<H> = p.iter().map(|&(a, z)| hash(&x[a..z])).collect();
        let mut by_start = HashMap::new();
        for slot in (0..4096).step_by(4) {
            if let Some(r) = record(&y, slot) {
                by_start.insert(r.as_ptr() as usize, slot);
            }
        }
        totals[0] += 1;
        totals[1] += y.len() as u64;
        totals[2] += zstd::bulk::compress(&y, 1)?.len().min(y.len()) as u64;
        let work: Vec<_> = q
            .into_iter()
            .filter(|&(a, z)| seen.insert(hash(&y[a..z])))
            .collect();
        let rows = work
            .par_iter()
            .map(|&(a, z)| -> Result<[u64; 10]> {
                let new = &y[a..z];
                let raw = new.len();
                let full = if raw > 32 {
                    raw.min(zstd::bulk::compress(new, 1)?.len())
                } else {
                    raw
                };
                let mut binary = full;
                let mut nbt = full;
                let mut candidates = 0;
                let mut exact = 0;
                let mut t1 = 0;
                let mut t2 = 0;
                if let Some(old) = by_start
                    .get(&(new.as_ptr() as usize))
                    .and_then(|&slot| record(&x, slot))
                {
                    candidates = 1;
                    let t = Instant::now();
                    binary = full.min(delta(old, new)? + 33);
                    t1 = t.elapsed().as_nanos() as u64;
                    if old.get(4) == Some(&2) && new.get(4) == Some(&2) {
                        let t = Instant::now();
                        if let (Ok(u), Ok(v)) = (inflate(&old[5..]), inflate(&new[5..])) {
                            let d = delta(&u, &v)?;
                            let mut enc = flate2::write::ZlibEncoder::new(
                                vec![],
                                flate2::Compression::default(),
                            );
                            enc.write_all(&v)?;
                            let recompressed = enc.finish()?;
                            let correction = if recompressed == new[5..] {
                                exact = 1;
                                0
                            } else {
                                delta(&recompressed, &new[5..])?
                            };
                            nbt = full.min(42 + d + correction);
                        }
                        t2 = t.elapsed().as_nanos() as u64;
                    }
                }
                Ok([
                    raw as u64,
                    full as u64,
                    binary as u64,
                    nbt as u64,
                    binary.min(nbt) as u64,
                    candidates,
                    exact,
                    u64::from(binary.min(nbt) < full),
                    t1,
                    t2,
                ])
            })
            .collect::<Result<Vec<_>>>()?;
        for row in rows {
            for (i, v) in row.into_iter().enumerate() {
                totals[i + 3] += v
            }
        }
    }
    let mut out =
        serde_json::json!({"seconds":start.elapsed().as_secs_f64(),"changed_regions":ids.len()});
    for (k, v) in [
        "sample",
        "whole",
        "whole_zstd",
        "chunk",
        "chunk_zstd",
        "binary",
        "nbt",
        "adaptive",
        "candidates",
        "exact",
        "wins",
        "binary_cpu_ns",
        "nbt_cpu_ns",
    ]
    .iter()
    .zip(totals)
    {
        out[k] = v.into()
    }
    println!("{out}");
    Ok(())
}
