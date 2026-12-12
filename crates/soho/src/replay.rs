use std::{
    collections::BTreeMap,
    io::BufRead,
    sync::{Arc, OnceLock},
};

type Coord = (i32, i32);
type Payload = Arc<[u8]>;
struct ChunkCache {
    budget: usize,
    used: usize,
    clock: u64,
    order: BTreeMap<u64, Coord>,
    items: HashMap<Coord, (u64, Payload)>,
}
impl ChunkCache {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            used: 0,
            clock: 0,
            order: BTreeMap::new(),
            items: HashMap::new(),
        }
    }
    fn get(&mut self, k: Coord) -> Option<Payload> {
        let (stamp, v) = self.items.get_mut(&k)?;
        self.order.remove(stamp);
        self.clock += 1;
        *stamp = self.clock;
        self.order.insert(*stamp, k);
        Some(v.clone())
    }
    fn put(&mut self, k: Coord, v: Payload) {
        if v.len() > self.budget || v.is_empty() || self.items.contains_key(&k) {
            return;
        }
        while self.used + v.len() > self.budget {
            let (_, key) = self.order.pop_first().unwrap();
            self.used -= self.items.remove(&key).unwrap().1.len();
        }
        self.clock += 1;
        self.used += v.len();
        self.order.insert(self.clock, k);
        self.items.insert(k, (self.clock, v));
    }
}
struct Region<'a> {
    entry: &'a Entry,
    slots: OnceLock<Result<Box<[u16; 1024]>, String>>,
}
struct Terrain<'a> {
    reader: Reader<'a>,
    files: HashMap<&'a str, &'a Entry>,
    regions: HashMap<Coord, Region<'a>>,
    prefix: String,
}
impl<'a> Terrain<'a> {
    fn new(st: &'a Store, s: &'a Snap, prefix: &str) -> Result<Self> {
        let prefix = if prefix.is_empty() || prefix == "." {
            String::new()
        } else {
            format!("{}/", prefix.trim_end_matches('/'))
        };
        let mut files = HashMap::new();
        let mut regions = HashMap::new();
        for e in &s.files {
            let Some(name) = e.name.strip_prefix(&prefix) else {
                continue;
            };
            files.insert(name, e);
            if e.size == 0 {
                continue;
            }
            if let Some(pair) = name
                .strip_prefix("r.")
                .and_then(|n| n.strip_suffix(".mca"))
                .and_then(|n| n.split_once('.'))
                && let (Ok(x), Ok(z)) = (pair.0.parse(), pair.1.parse())
            {
                regions.insert(
                    (x, z),
                    Region {
                        entry: e,
                        slots: OnceLock::new(),
                    },
                );
            }
        }
        ensure!(!regions.is_empty(), "no region files under {prefix}");
        Ok(Self {
            reader: Reader::new(st),
            files,
            regions,
            prefix,
        })
    }
    fn object(&self, h: &H) -> Result<Vec<u8>> {
        let part = self.reader.part(h)?;
        let mut b = vec![0; part.size];
        part.write(&mut b)?;
        ensure!(hash(&b) == *h, "bad replay object");
        Ok(b)
    }
    fn slots(&self, reg: &Region) -> Result<Box<[u16; 1024]>> {
        let parts = &reg.entry.parts;
        let head = self.object(&parts[0])?;
        ensure!(head.len() == 8192, "invalid region header");
        let mut offsets = HashMap::new();
        let mut pos = 8192usize;
        for (i, h) in parts.iter().enumerate().skip(1) {
            if pos.is_multiple_of(4096) {
                offsets.insert(pos, i as u16);
            }
            pos += self.reader.st.locate(h)?.1.orig as usize;
        }
        let mut slots = Box::new([0; 1024]);
        for (i, p) in head[..4096].as_chunks::<4>().0.iter().enumerate() {
            let off = (u32::from_be_bytes(*p) >> 8) as usize * 4096;
            if off != 0 {
                slots[i] = *offsets.get(&off).context("missing chunk offset")?;
            }
        }
        Ok(slots)
    }
    fn read(&self, (x, z): Coord) -> Result<Option<Payload>> {
        let Some(reg) = self.regions.get(&(x.div_euclid(32), z.div_euclid(32))) else {
            return Ok(None);
        };
        let slot = (x.rem_euclid(32) + 32 * z.rem_euclid(32)) as usize;
        let parts = &reg.entry.parts;
        let record = if parts.len() == 1 {
            let b = self.object(&parts[0])?;
            let Some(chunk) = record(&b, slot * 4) else {
                return Ok(None);
            };
            chunk.to_vec()
        } else {
            let slots = reg
                .slots
                .get_or_init(|| self.slots(reg).map_err(|e| e.to_string()))
                .as_ref()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let index = slots[slot] as usize;
            if index == 0 {
                return Ok(None);
            }
            self.object(&parts[index])?
        };
        ensure!(
            record.len() >= 5
                && u32::from_be_bytes(record[..4].try_into()?) as usize == record.len() - 4,
            "invalid chunk length"
        );
        let external;
        let data = if record[4] & 128 != 0 {
            let e = self
                .files
                .get(format!("c.{x}.{z}.mcc").as_str())
                .context("missing external chunk")?;
            external = self.object(&e.parts[0])?;
            &external[..]
        } else {
            &record[5..]
        };
        let mut nbt = vec![];
        const LIMIT: u64 = 64 << 20;
        match record[4] & 127 {
            1 => {
                flate2::read::GzDecoder::new(data)
                    .take(LIMIT + 1)
                    .read_to_end(&mut nbt)?;
            }
            2 => {
                flate2::read::ZlibDecoder::new(data)
                    .take(LIMIT + 1)
                    .read_to_end(&mut nbt)?;
            }
            3 => {
                ensure!(data.len() <= LIMIT as usize, "large raw chunk");
                nbt.extend_from_slice(data);
            }
            c => bail!("unsupported Minecraft compression {c} at {x},{z}"),
        }
        ensure!(
            !nbt.is_empty() && nbt.len() <= LIMIT as usize,
            "invalid NBT size"
        );
        Ok(Some(nbt.into()))
    }
}
#[derive(Deserialize)]
struct Request {
    chunks: Vec<Coord>,
    #[serde(default)]
    prefetch: bool,
}
fn replay(st: &Store, s: &Snap, args: &[String]) -> Result<()> {
    let prefix = args.get(3).context("expected region directory")?;
    let mib = match &args[4..] {
        [] => 512usize,
        [flag, n] if flag == "--cache-mib" => n.parse()?,
        _ => bail!("expected --cache-mib N"),
    };
    let terrain = Terrain::new(st, s, prefix)?;
    let mut cache = ChunkCache::new(mib.checked_mul(BLOCK).context("cache size overflow")?);
    let mut out = BufWriter::new(std::io::stdout().lock());
    eprintln!("serving {} with {mib} MiB RAM cache", terrain.prefix);
    for line in std::io::stdin().lock().lines() {
        let req: Request = serde_json::from_str(&line?)?;
        ensure!(req.chunks.len() <= 4096, "maximum 4096 coordinates");
        let start = Instant::now();
        let (mut hits, mut present, mut bytes) = (0, 0, 0usize);
        for batch in req.chunks.chunks(64) {
            let mut found: Vec<_> = batch.iter().map(|&k| cache.get(k)).collect();
            let missing: Vec<_> = found
                .iter()
                .enumerate()
                .filter_map(|(i, v)| v.is_none().then_some(i))
                .collect();
            hits += batch.len() - missing.len();
            let loaded = missing
                .par_iter()
                .map(|&i| terrain.read(batch[i]))
                .collect::<Result<Vec<_>>>()?;
            for (i, v) in missing.into_iter().zip(loaded) {
                if let Some(b) = &v {
                    cache.put(batch[i], b.clone())
                }
                found[i] = v;
            }
            for b in found {
                let b = b.as_deref().unwrap_or_default();
                if !b.is_empty() {
                    present += 1;
                    bytes += b.len();
                }
                if !req.prefetch {
                    out.write_all(&(b.len() as u32).to_le_bytes())?;
                    out.write_all(b)?;
                }
            }
        }
        let stats = serde_json::json!({"hits":hits,"present":present,"bytes":bytes,"cached":cache.used,"us":start.elapsed().as_micros()});
        writeln!(out, "{stats}")?;
        out.flush()?;
    }
    Ok(())
}
