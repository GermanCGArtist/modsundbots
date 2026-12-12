use super::*;
#[test]
fn cache_is_byte_bounded_and_promotes_hits() {
    let mut c = ChunkCache::new(4);
    c.put((0, 0), Arc::from([1, 2]));
    c.put((1, 0), Arc::from([3, 4]));
    assert!(c.get((0, 0)).is_some());
    c.put((2, 0), Arc::from([5, 6]));
    assert!(c.get((1, 0)).is_none());
    c.put((3, 0), Arc::from([0; 5]));
    assert_eq!(c.used, 4);
    let mut disabled = ChunkCache::new(0);
    disabled.put((1, 0), Arc::from([1]));
    assert!(disabled.items.is_empty());
}

#[test]
fn replay_negative_coordinates_and_corruption() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "soho-replay-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let input = root.join("input");
    let repo = root.join("repo");
    fs::create_dir_all(&input)?;
    fs::create_dir(&repo)?;
    let mut b = region();
    b.copy_within(0..4, 4092);
    b[..4].fill(0);
    fs::write(input.join("r.-1.-1.mca"), b)?;
    let mut st = Store::default();
    backup(&repo, &input, "view".into(), "zstd", &mut st)?;
    build_index(&repo)?;
    let st = open_restore(&repo, "view")?;
    assert!(st.mapped.is_some());
    let h = st.snaps[0].files[0].parts[1];
    let (p, l) = st.locate(&h)?;
    {
        let t = Terrain::new(&st, &st.snaps[0], ".")?;
        assert_eq!(&*t.read((-1, -1))?.unwrap(), &[42]);
        assert!(t.read((-2, -1))?.is_none());
        assert!(t.read((0, 0))?.is_none());
    }
    let pack = shard(&st.paths[p], l.shard as usize);
    let mut bytes = fs::read(&pack)?;
    bytes[l.off as usize] ^= 1;
    fs::write(pack, bytes)?;
    let t = Terrain::new(&st, &st.snaps[0], ".")?;
    assert!(t.read((-1, -1)).is_err());
    drop(t);
    drop(st);
    fs::remove_dir_all(root)?;
    Ok(())
}
fn region() -> Vec<u8> {
    let mut b = vec![0; 16384];
    b[2] = 2;
    b[3] = 1;
    b[8195] = 2;
    b[8196] = 3;
    b[8197] = 42;
    b[9999] = 17;
    b[16000] = 33;
    b
}
#[test]
fn layout() {
    let mut b = region();
    assert_eq!(
        ranges(&b).unwrap(),
        [(0, 8192), (8192, 8198), (8198, 12288), (12288, 16384)]
    );
    b[6] = 2;
    b[7] = 1;
    assert!(ranges(&b).is_none());
    b[8192] = 255;
    assert!(ranges(&b).is_none());
    assert!(ranges(&[]).is_none());
    for bad in ["../bad", "/abs", "x\\y", "a:b", "./foo", "a//b"] {
        assert!(safe(bad).is_err())
    }
}
#[test]
fn end_to_end() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "soho-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    fs::create_dir(&root)?;
    let repo = root.join("repo");
    fs::create_dir(&repo)?;
    let src = root.join("world");
    fs::create_dir(&src)?;
    let mut b = region();
    fs::write(src.join("r.0.0.mca"), &b)?;
    fs::write(src.join("empty"), [])?;
    fs::write(src.join("external.mcc"), b"abc")?;
    let mut st = Store::default();
    backup(&repo, &src, "one".into(), "zstd", &mut st)?;
    let dir = st.paths[0].clone();
    fs::create_dir(repo.join("pending"))?;
    assert_eq!(open(&repo)?.snaps.len(), 1);
    fs::write(repo.join("pending/0.pack"), b"unfinished")?;
    let cancelled = AtomicBool::new(true);
    let result = backup_with_hooks(
        &repo, &src, "two".into(), "zstd", &mut st, Some(&cancelled), &mut |_, _| {},
    );
    assert_eq!(result.err().unwrap().to_string(), "backup cancelled");
    assert!(!repo.join("pending").exists());
    let saved = root.read_dir()?.flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("repo.interrupted-"))
        .context("missing interrupted backup")?;
    assert_eq!(fs::read(saved.path().join("0.pack"))?, b"unfinished");
    let zip = root.join("test.zip");
    let mut w = zip::ZipWriter::new(File::create_new(&zip)?);
    w.add_directory("empty-dir/", zip::write::SimpleFileOptions::default())?;
    b[8197] = 99;
    w.start_file(
        "r.0.0.mca",
        zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated),
    )?;
    w.write_all(&b)?;
    w.finish()?;
    // Reproduce the exporter’s empty directory with bogus central-directory metadata.
    let mut bytes = fs::read(&zip)?;
    let header = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    bytes[header + 16..header + 20].copy_from_slice(&0x30000000u32.to_le_bytes());
    bytes[header + 24..header + 28].copy_from_slice(&4096u32.to_le_bytes());
    fs::write(&zip, bytes)?;
    backup(&repo, &zip, "two".into(), "zstd", &mut st)?;
    let count = st.index.len();
    backup(&repo, &zip, "three".into(), "zstd", &mut st)?;
    assert_eq!(st.index.len(), count);
    for i in 0..9 {
        let p = shard(&dir, i);
        if i % 2 == 0 {
            fs::remove_file(p)?
        } else {
            fs::write(p, b"truncated")?
        }
        assert!(verify(&dir, false).is_err());
        verify(&dir, true)?;
        verify(&dir, false)?;
    }
    fs::remove_file(dir.join("manifest"))?;
    verify(&dir, true)?;
    let st = open(&repo)?;
    for s in &st.snaps {
        let out = root.join(&s.id);
        restore(&st, s, &out, false)?;
        if s.id != "one" {
            assert!(out.join("empty-dir").is_dir());
        }
        assert_eq!(
            fs::read(out.join("r.0.0.mca"))?,
            if s.id == "one" { region() } else { b.clone() }
        );
        assert!(restore(&st, s, &out, false).is_err())
    }
    let dst = root.join("out.zip");
    restore(&st, &st.snaps[0], &dst, true)?;
    assert!(!ZipArchive::new(File::open(dst)?)?.is_empty());
    fs::remove_file(shard(&dir, 0))?;
    fs::remove_file(shard(&dir, 1))?;
    assert!(verify(&dir, true).is_err());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn is_repo_returns_true_while_marker_is_locked() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "soho-lock-is-repo-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let repo = root.join("repo");
    init(&repo)?;
    let lock = File::options()
        .read(true)
        .write(true)
        .open(repo.join("SOHO"))?;
    fs2::FileExt::try_lock_exclusive(&lock)?;
    assert!(is_repo(&repo));
    drop(lock);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn lock_repo_waits_for_release_and_honors_cancel() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "soho-lock-wait-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let repo = root.join("repo");
    init(&repo)?;

    let lock = File::options()
        .read(true)
        .write(true)
        .open(repo.join("SOHO"))?;
    fs2::FileExt::try_lock_exclusive(&lock)?;
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        drop(lock);
    });
    let stats = list(&repo)?;
    assert_eq!(stats.snapshots.len(), 0);
    handle.join().unwrap();

    let lock = File::options()
        .read(true)
        .write(true)
        .open(repo.join("SOHO"))?;
    fs2::FileExt::try_lock_exclusive(&lock)?;
    let cancelled = AtomicBool::new(true);
    let err = lock_repo(&repo, false, Duration::from_secs(5), Some(&cancelled)).unwrap_err();
    assert!(err.to_string().contains("cancelled"));
    drop(lock);

    fs::remove_dir_all(root)?;
    Ok(())
}
