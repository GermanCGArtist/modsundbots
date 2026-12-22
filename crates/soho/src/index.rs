use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

use crate::{
    H, Loc, Store, generations, mapped::compile_map, mapped::mapped_open, meta, pack_sizes, space,
};

// Disposable per-generation lookup tables. Only a verified manifest supplies file
// paths and hashes. The cache key is the hash of the immutable source manifest.
pub(crate) fn lookup_file(dir: &Path) -> PathBuf {
    dir.with_extension("soho-idx1")
}

pub(crate) fn build_index(root: &Path) -> Result<()> {
    for dir in generations(root)? {
        let path = lookup_file(&dir);
        if read_lookup(&dir).is_ok() {
            continue;
        }
        // The map lists a damaged generation without objects.
        let Ok((s, _)) = meta(&dir) else { continue };
        let mut bytes = bincode::serialize(&(s.id, s.new))?;
        let dir_name = dir
            .file_name()
            .with_context(|| format!("missing generation directory name: {}", dir.display()))?;
        let mut h = blake3::Hasher::new();
        h.update(dir_name.as_encoded_bytes()).update(&bytes);
        bytes.extend_from_slice(h.finalize().as_bytes());
        space(root, bytes.len() as u64)?;
        let tmp = path.with_extension(format!("idx-tmp-{}", std::process::id()));
        let mut f = File::create_new(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, path)?;
    }
    compile_map(root)?;
    Ok(())
}

pub(crate) fn read_lookup(dir: &Path) -> Result<Vec<u8>> {
    let mut bytes = fs::read(lookup_file(dir))?;
    ensure!(bytes.len() >= 32, "short lookup");
    let n = bytes.len() - 32;
    let dir_name = dir
        .file_name()
        .with_context(|| format!("missing generation directory name: {}", dir.display()))?;
    let mut h = blake3::Hasher::new();
    h.update(dir_name.as_encoded_bytes()).update(&bytes[..n]);
    ensure!(
        h.finalize().as_bytes() == &bytes[n..],
        "bad lookup checksum"
    );
    bytes.truncate(n);
    Ok(bytes)
}

/// Snapshot id and objects of a generation from its lookup file, if that is intact.
pub(crate) fn lookup_entries(dir: &Path) -> Option<(String, Vec<(H, Loc)>)> {
    bincode::deserialize(&read_lookup(dir).ok()?).ok()
}

pub(crate) fn open_restore(root: &Path, id: &str) -> Result<Store> {
    if let Ok(st) = mapped_open(root, id) {
        return Ok(st);
    }
    let mut st = Store::default();
    let dirs = generations(root)?;
    let mut objects = 0u64;
    for dir in &dirs {
        if let Ok(m) = lookup_file(dir).metadata() {
            objects += m.len() / 49;
        }
    }
    st.index.try_reserve(objects.min(20_000_000) as usize)?;
    for dir in dirs {
        let new = match lookup_entries(&dir) {
            Some((name, entries)) if name != id => entries,
            cached => {
                let mut snap = match meta(&dir) {
                    Ok((snap, _)) => snap,
                    // The wanted snapshot itself is lost.
                    Err(e) if cached.is_some() => return Err(e),
                    Err(_) => {
                        st.damaged += 1;
                        continue;
                    }
                };
                let entries = std::mem::take(&mut snap.new);
                if snap.id == id {
                    st.snaps.push(snap);
                }
                entries
            }
        };
        let p = st.paths.len();
        // Another generation may hold an intact copy of what a damaged pack lost.
        let sizes = pack_sizes(&dir);
        let present = |l: &Loc| {
            let size = sizes.get(usize::from(l.shard)).copied().flatten();
            size.is_some_and(|n| l.off.saturating_add(u64::from(l.len)) <= n)
        };
        let new = new.into_iter().filter(|(_, l)| present(l));
        st.index.extend(new.map(|(h, l)| (h, (p, l))));
        st.paths.push(dir);
    }
    Ok(st)
}
