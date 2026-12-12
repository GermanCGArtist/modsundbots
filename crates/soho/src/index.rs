// Disposable per-generation lookup tables. Only a verified manifest supplies file
// paths and hashes. The cache key is the hash of the immutable source manifest.
fn lookup_file(dir: &Path) -> PathBuf {
    dir.with_extension("soho-idx1")
}

fn build_index(root: &Path) -> Result<()> {
    let mut count = 0;
    let mut total = 0;
    for item in root.read_dir()? {
        let dir = item?.path();
        if !dir.is_dir() || dir.ends_with("pending") {
            continue;
        }
        let path = lookup_file(&dir);
        if let Ok(bytes) = read_lookup(&dir) {
            total += bytes.len() + 32;
            continue;
        }
        let (s, _) = meta(&dir)?;
        let mut bytes = bincode::serialize(&(s.id, s.new))?;
        let mut h = blake3::Hasher::new();
        h.update(dir.file_name().unwrap().as_encoded_bytes())
            .update(&bytes);
        bytes.extend_from_slice(h.finalize().as_bytes());
        space(root, bytes.len() as u64)?;
        let tmp = path.with_extension(format!("idx-tmp-{}", std::process::id()));
        let mut f = File::create_new(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, path)?;
        total += bytes.len();
        count += 1;
    }
    let _ = (count, total);
    compile_map(root)?;
    Ok(())
}

fn read_lookup(dir: &Path) -> Result<Vec<u8>> {
    let mut bytes = fs::read(lookup_file(dir))?;
    ensure!(bytes.len() >= 32, "short lookup");
    let n = bytes.len() - 32;
    let mut h = blake3::Hasher::new();
    h.update(dir.file_name().unwrap().as_encoded_bytes())
        .update(&bytes[..n]);
    ensure!(
        h.finalize().as_bytes() == &bytes[n..],
        "bad lookup checksum"
    );
    bytes.truncate(n);
    Ok(bytes)
}

fn open_restore(root: &Path, id: &str) -> Result<Store> {
    if let Ok(st) = mapped_open(root,id) { return Ok(st); }
    let mut st = Store::default();
    let mut dirs = Vec::new();
    let mut objects = 0;
    for item in root.read_dir()? {
        let dir = item?.path();
        if !dir.is_dir() || dir.ends_with("pending") {
            continue;
        }
        if let Ok(m) = lookup_file(&dir).metadata() {
            objects += m.len() / 49;
        }
        dirs.push(dir);
    }
    st.index.try_reserve(objects.min(20_000_000) as usize)?;
    for dir in dirs {
        let cached = read_lookup(&dir)
            .ok()
            .and_then(|b| bincode::deserialize::<(String, Vec<(H, Loc)>)>(&b).ok());
        let new = match cached {
            Some((name, entries)) if name != id => entries,
            _ => {
                let (mut snap, _) = meta(&dir)?;
                let entries = std::mem::take(&mut snap.new);
                if snap.id == id {
                    st.snaps.push(snap);
                }
                entries
            }
        };
        let p = st.paths.len();
        st.index.extend(new.into_iter().map(|(h, l)| (h, (p, l))));
        st.paths.push(dir);
    }
    Ok(st)
}
