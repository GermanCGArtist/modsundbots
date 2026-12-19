use super::*;
use crate::{backup::backup, backup::ranges, restore::restore};
use zip::ZipArchive;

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
        &src,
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
    drop(lock);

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
