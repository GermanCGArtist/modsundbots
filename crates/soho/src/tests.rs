use super::*;
use crate::{backup::backup, backup::ranges, restore::restore};
use zip::ZipArchive;

/// Check one generation, with a problem as the error.
fn verify_gen(dir: &Path, repair: bool) -> Result<bool> {
    let (s, manifest) = meta(dir)?;
    let found = check_gen(dir, &s, &manifest, repair);
    ensure!(found.problems.is_empty(), "{:?}", found.problems);
    Ok(found.repaired)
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
fn oversized_deflated_zip_entry_round_trips() -> Result<()> {
    use crate::backup::{STREAM_PART, STREAM_THRESHOLD};
    use std::io::Read;
    use zip::write::SimpleFileOptions;

    let root = std::env::temp_dir().join(format!(
        "soho-large-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    fs::create_dir(&root)?;
    let result = (|| -> Result<()> {
        let repo = root.join("repo");
        fs::create_dir(&repo)?;
        let input = root.join("input.zip");
        let mut zip = zip::ZipWriter::new(File::create_new(&input)?);
        zip.start_file(
            "nested/archive.zip",
            SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .compression_level(Some(1))
                .large_file(true),
        )?;
        let block = vec![37; STREAM_PART];
        for _ in 0..STREAM_THRESHOLD / STREAM_PART as u64 {
            zip.write_all(&block)?;
        }
        zip.write_all(b"tail")?;
        zip.finish()?;

        let mut st = Store::default();
        backup(&repo, &input, "large".into(), "zstd", &mut st)?;
        let st = open(&repo)?;
        let entry = &st.snaps[0].files[0];
        assert_eq!(entry.size, STREAM_THRESHOLD + 4);
        assert_eq!(
            entry.parts.len() as u64,
            STREAM_THRESHOLD / STREAM_PART as u64 + 1
        );
        assert_eq!(st.index.len(), 2);

        let output = root.join("output.zip");
        restore(&st, &st.snaps[0], &output, true)?;
        let mut zip = ZipArchive::new(File::open(output)?)?;
        let mut restored = zip.by_name("nested/archive.zip")?;
        let mut buffer = vec![0; STREAM_PART];
        for _ in 0..STREAM_THRESHOLD / STREAM_PART as u64 {
            restored.read_exact(&mut buffer)?;
            assert_eq!(buffer, block);
        }
        let mut tail = Vec::new();
        restored.read_to_end(&mut tail)?;
        assert_eq!(tail, b"tail");
        Ok(())
    })();
    let cleanup = fs::remove_dir_all(&root);
    result?;
    cleanup?;
    Ok(())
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
        &repo,
        Input::Path(&src),
        "two".into(),
        "zstd",
        &mut st,
        Some(&cancelled),
        &mut |_, _| {},
    );
    assert_eq!(result.err().unwrap().to_string(), "backup cancelled");
    assert!(!repo.join("pending").exists());
    let saved = root
        .read_dir()?
        .flatten()
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("repo.interrupted-")
        })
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
    // Reproduce the exporter's empty directory with bogus central-directory metadata.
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
        assert!(verify_gen(&dir, false).is_err());
        verify_gen(&dir, true)?;
        verify_gen(&dir, false)?;
    }
    fs::remove_file(dir.join("manifest"))?;
    verify_gen(&dir, true)?;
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
    assert!(verify_gen(&dir, true).is_err());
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
    let err = list_with_cancel(&repo, Duration::from_secs(5), Some(&cancelled)).unwrap_err();
    assert!(err.to_string().contains("cancelled"));
    drop(lock);

    // Concurrent shared read locks must coexist, while excluding writers.
    let shared_a =
        lock_repo_with_mode(&repo, LockMode::Shared, false, Duration::from_secs(5), None)?;
    let shared_b =
        lock_repo_with_mode(&repo, LockMode::Shared, false, Duration::from_secs(5), None)?;
    assert_eq!(
        list_with_cancel(&repo, Duration::from_secs(1), None)?
            .snapshots
            .len(),
        0
    );
    let writer_err = lock_repo(&repo, false, Duration::from_millis(200), None).unwrap_err();
    assert!(
        writer_err.to_string().contains("busy"),
        "unexpected err: {writer_err}"
    );
    drop(shared_a);
    drop(shared_b);

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn public_index_verify_repair_and_stray_dirs() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "soho-public-ops-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let repo = root.join("repo");
    let src = root.join("world");
    fs::create_dir_all(&src)?;
    fs::write(src.join("r.0.0.mca"), region())?;
    init(&repo)?;

    let report = backup_snapshot(
        &repo,
        &src,
        "day1".into(),
        BackupMode::Zstd,
        None,
        &mut |_, _| {},
    )?;
    assert_eq!(report.id, "day1");

    // Stray non-generation folders (e.g. OS or cloud sync metadata) must not break operations.
    fs::create_dir_all(repo.join(".DS_Store_dir"))?;

    let idx = index_repo(&repo)?;
    assert_eq!(idx.generations, 1);
    assert!(idx.has_mapped_index);

    let v = verify_repo(&repo)?;
    assert_eq!(v.generations_checked, 1);
    assert_eq!(v.repaired_generations, 0);

    // Delete SOHO marker and corrupt one pack; repair_repo restores both.
    fs::remove_file(repo.join("SOHO"))?;
    let gen_dir = generations(&repo)?.into_iter().next().unwrap();
    fs::write(shard(&gen_dir, 2), b"corrupt")?;
    let r = repair_repo(&repo)?;
    assert_eq!(r.generations_checked, 1);
    assert_eq!(r.repaired_generations, 1);
    assert!(is_repo(&repo));

    let out = root.join("restored");
    restore_snapshot(&repo, "day1", &out, false, None, &mut |_, _| {})?;
    assert_eq!(fs::read(out.join("r.0.0.mca"))?, region());

    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn read_only_repo_api_reads_files_and_chunks() -> Result<()> {
    let root = std::env::temp_dir().join(format!(
        "soho-api-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let repo_dir = root.join("repo");
    let src = root.join("world");
    fs::create_dir_all(src.join("region"))?;
    fs::write(src.join("level.dat"), b"level-nbt")?;

    // Build a valid 1-chunk region with uncompressed NBT payload (codec 3).
    let payload = b"fake-nbt-payload";
    let mut mca = vec![0u8; 16384];
    // Slot 0 at sector offset 2 (byte 8192), 1 sector.
    mca[2] = 2;
    mca[3] = 1;
    let rec_len = (1 + payload.len()) as u32;
    mca[8192..8196].copy_from_slice(&rec_len.to_be_bytes());
    mca[8196] = 3; // raw uncompressed
    mca[8197..8197 + payload.len()].copy_from_slice(payload);
    fs::write(src.join("region/r.0.0.mca"), &mca)?;

    init(&repo_dir)?;
    backup_snapshot(
        &repo_dir,
        &src,
        "Day_01".into(),
        BackupMode::Zstd,
        None,
        &mut |_, _| {},
    )?;

    let repo = Repo::open(&repo_dir)?;
    // Repo::open keeps only a shared read lock after indexing, so list() must not block.
    assert_eq!(
        list_with_cancel(&repo_dir, Duration::from_millis(200), None)?
            .snapshots
            .len(),
        1
    );
    let ids: Vec<&str> = repo.ids().collect();
    assert_eq!(ids, vec!["Day_01"]);

    let snap = repo.snapshot("Day_01")?;
    let names: Vec<&str> = snap.files().map(|f| f.name).collect();
    assert!(names.contains(&"level.dat"));
    assert!(names.contains(&"region/r.0.0.mca"));
    assert_eq!(snap.read_file("level.dat")?, b"level-nbt");

    let chunks = snap.region_chunks("region/r.0.0.mca")?;
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].slot, 0);
    assert_eq!(snap.chunk_nbt("region/r.0.0.mca", &chunks[0])?, payload);

    drop(snap);
    drop(repo);
    fs::remove_dir_all(root)?;
    Ok(())
}

/// Temporary folder, removed at the end of the test.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("soho-{name}-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    /// A repository, and a world folder with two files that differ per `seed`.
    fn repo(&self) -> PathBuf {
        let repo = self.0.join("repo");
        init(&repo).unwrap();
        repo
    }

    fn world(&self, name: &str, seed: u8) -> PathBuf {
        let world = self.0.join(name);
        fs::create_dir_all(&world).unwrap();
        fs::write(world.join("level.dat"), vec![seed; 100]).unwrap();
        // Incompressible, so that the packs hold real content.
        let mut noise = vec![0; 200_000];
        blake3::Hasher::new()
            .update(&[seed])
            .finalize_xof()
            .fill(&mut noise);
        fs::write(world.join("data.bin"), noise).unwrap();
        world
    }

    fn leftovers(&self) -> usize {
        let entries = self.0.read_dir().unwrap().flatten();
        entries
            .filter(|e| e.file_name().to_string_lossy().starts_with(".soho-partial"))
            .count()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn add(repo: &Path, src: &Path, id: &str) -> Result<BackupReport> {
    let mode = BackupMode::Zstd;
    backup_snapshot(repo, src, id.into(), mode, None, &mut |_, _| {})
}

fn get(repo: &Path, id: &str, dst: &Path) -> Result<()> {
    restore_snapshot(repo, id, dst, false, None, &mut |_, _| {})
}

fn same(a: &Path, b: &Path) -> bool {
    ["level.dat", "data.bin"]
        .iter()
        .all(|n| fs::read(a.join(n)).unwrap() == fs::read(b.join(n)).unwrap())
}

fn generation(repo: &Path, id: &str) -> PathBuf {
    let mut dirs = generations(repo).unwrap().into_iter();
    dirs.find(|d| meta(d).is_ok_and(|(s, _)| s.id == id))
        .unwrap()
}

#[test]
fn lost_manifests_are_reported_and_not_built_upon() -> Result<()> {
    for indexed in [false, true] {
        let t = Dir::new("lost-manifests");
        let repo = t.repo();
        let (one, other) = (t.world("one", 1), t.world("other", 2));
        add(&repo, &one, "one")?;
        add(&repo, &other, "other")?;
        if indexed {
            index_repo(&repo)?;
        }
        let dir = generation(&repo, "one");
        fs::remove_file(dir.join("manifest"))?;
        fs::remove_file(dir.join("mirror"))?;

        let e = verify_repo(&repo).unwrap_err().to_string();
        assert!(e.contains(&dir_name(&dir)), "{e}");
        assert_eq!(list(&repo)?.damaged, [dir_name(&dir)]);

        let report = add(&repo, &one, "again")?;
        assert_eq!(report.damaged_generations, 1);
        assert!(report.new_bytes > 200_000, "{report:?}");
        get(&repo, "again", &t.0.join("out"))?;
        assert!(same(&one, &t.0.join("out")));

        // Also through a new map, which lists the damaged generation.
        index_repo(&repo)?;
        get(&repo, "again", &t.0.join("out2"))?;
        assert!(same(&one, &t.0.join("out2")));
        let api = Repo::open(&repo)?;
        assert!(api.is_readable("again") && !api.is_readable("one"));
    }
    Ok(())
}

#[test]
fn corrupt_manifests_do_not_lock_out_other_snapshots() -> Result<()> {
    let t = Dir::new("corrupt-manifests");
    let repo = t.repo();
    let (one, two) = (t.world("one", 1), t.world("two", 2));
    add(&repo, &one, "one")?;
    add(&repo, &two, "two")?;
    let dir = generation(&repo, "one");
    fs::write(dir.join("manifest"), b"x")?;
    fs::write(dir.join("mirror"), b"y")?;

    let stats = list(&repo)?;
    assert_eq!(stats.snapshots.len(), 1);
    assert_eq!(stats.damaged.len(), 1);
    get(&repo, "two", &t.0.join("out"))?;
    assert!(same(&two, &t.0.join("out")));
    let e = get(&repo, "one", &t.0.join("none")).unwrap_err();
    assert!(e.to_string().contains("1 damaged snapshot"), "{e}");
    add(&repo, &t.world("three", 3), "three")?;
    assert!(verify_repo(&repo).is_err());
    Ok(())
}

#[test]
fn verify_reports_snapshots_that_need_lost_objects() -> Result<()> {
    let t = Dir::new("missing-objects");
    let repo = t.repo();
    let one = t.world("one", 1);
    add(&repo, &one, "one")?;
    // Shares everything with the first snapshot.
    assert_eq!(add(&repo, &one, "two")?.new_bytes, 0);
    fs::remove_dir_all(generation(&repo, "one"))?;
    let e = verify_repo(&repo).unwrap_err().to_string();
    assert!(e.contains("two: 2 object(s)"), "{e}");

    // Backing up the same world heals the snapshot that shares its content.
    add(&repo, &one, "three")?;
    verify_repo(&repo)?;
    get(&repo, "two", &t.0.join("out"))?;
    assert!(same(&one, &t.0.join("out")));
    Ok(())
}

#[test]
fn backup_stores_again_what_a_missing_pack_held() -> Result<()> {
    let t = Dir::new("missing-pack");
    let repo = t.repo();
    let one = t.world("one", 1);
    add(&repo, &one, "one")?;
    let dir = generation(&repo, "one");
    for i in 0..8 {
        fs::remove_file(shard(&dir, i))?;
    }
    let report = add(&repo, &one, "two")?;
    assert_eq!(report.damaged_generations, 1);
    // With and without the map, which knows both copies.
    get(&repo, "two", &t.0.join("out"))?;
    index_repo(&repo)?;
    get(&repo, "two", &t.0.join("out2"))?;
    get(&repo, "one", &t.0.join("out3"))?;
    for out in ["out", "out2", "out3"] {
        assert!(same(&one, &t.0.join(out)), "{out}");
    }
    Ok(())
}

#[test]
fn repair_ignores_leftovers_and_goes_on_after_a_hopeless_snapshot() -> Result<()> {
    let t = Dir::new("repair");
    let repo = t.repo();
    for i in 1..=3 {
        add(&repo, &t.world("w", i), &format!("s{i}"))?;
    }
    // Damage in the order in which generations are checked.
    let dirs = generations(&repo)?;
    for i in [0, 1] {
        fs::write(shard(&dirs[0], i), b"damaged")?;
    }
    for dir in &dirs[1..] {
        fs::write(shard(dir, 0), b"damaged")?;
        fs::write(dir.join("recovery"), b"interrupted")?;
    }
    let e = verify_repo(&repo).unwrap_err().to_string();
    assert!(e.matches("damaged pack").count() == 3, "{e}");

    let e = repair_repo(&repo).unwrap_err().to_string();
    assert!(e.starts_with("repaired 2 generation(s)"), "{e}");
    for dir in &dirs[1..] {
        assert!(!dir.join("recovery").exists());
        assert!(!verify_gen(dir, false)?);
    }
    assert!(verify_gen(&dirs[0], false).is_err());
    Ok(())
}

#[test]
fn failed_or_cancelled_restore_leaves_nothing() -> Result<()> {
    let t = Dir::new("partial-restore");
    let repo = t.repo();
    let src = t.world("w", 1);
    for i in 0..100 {
        fs::write(src.join(format!("f{i}")), format!("{i}"))?;
    }
    add(&repo, &src, "s")?;
    let out = t.0.join("out");
    let cancel = AtomicBool::new(false);
    for zip in [false, true] {
        let e = restore_snapshot(&repo, "s", &out, zip, Some(&cancel), &mut |_, _| {
            cancel.store(true, Ordering::Relaxed)
        })
        .unwrap_err();
        assert!(e.to_string().contains("cancelled"), "{e}");
        cancel.store(false, Ordering::Relaxed);
        assert!(!out.exists() && t.leftovers() == 0);
    }

    let dir = generation(&repo, "s");
    for i in 0..8 {
        let p = shard(&dir, i);
        let n = p.metadata()?.len() as usize;
        fs::write(p, vec![0x5a; n])?;
    }
    for zip in [false, true] {
        assert!(restore_snapshot(&repo, "s", &out, zip, None, &mut |_, _| {}).is_err());
        assert!(!out.exists() && t.leftovers() == 0);
    }

    // An existing destination is never touched.
    fs::create_dir(&out)?;
    fs::write(out.join("mine"), b"keep")?;
    assert!(get(&repo, "s", &out).is_err());
    assert_eq!(fs::read(out.join("mine"))?, b"keep");
    Ok(())
}

#[test]
fn several_sources_share_one_snapshot() -> Result<()> {
    let t = Dir::new("sources");
    let repo = t.repo();
    let (a, b) = (t.world("a", 1), t.world("b", 2));
    let sources = [
        ("world".to_string(), a.clone()),
        ("world_nether".to_string(), b.clone()),
        ("notes.dat".to_string(), a.join("level.dat")),
    ];
    let mode = BackupMode::Zstd;
    backup_files(&repo, &sources, "s".into(), mode, None, &mut |_, _| {})?;
    let out = t.0.join("out");
    get(&repo, "s", &out)?;
    assert!(same(&a, &out.join("world")) && same(&b, &out.join("world_nether")));
    assert_eq!(fs::read(out.join("notes.dat"))?, vec![1; 100]);

    let inside = [("all".to_string(), t.0.clone())];
    assert!(backup_files(&repo, &inside, "x".into(), mode, None, &mut |_, _| {}).is_err());
    Ok(())
}
