mod gdrive;
mod map;
mod restic;
mod scanner;
pub mod sftp;
mod soho;
mod staging;
mod store;
mod tools;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub use ::soho::{
    BackupMode as SohoBackupMode, BackupReport as SohoBackupReport, IndexReport as SohoIndexReport,
    RepoStats as SohoRepoStats, SnapSummary as SohoSnapSummary, VerifyReport as SohoVerifyReport,
};
pub use gdrive::{
    connect_google_drive, normalize_rclone_repo_target, strip_rclone_prefix, sync_repo_to_gdrive,
};
pub use map::{
    DayReport, DimBounds, IngestProgress, MapCell, MapIngestSummary, MapRenderer, MapStoreStatus,
    MapTileOutcome, MapView, MapWebServer, ProbeHit, QuickMap, StoreDay, add_quick_map,
    clear_map_tile_cache, export, forget_damaged_map_days, ingest_soho_to_map,
    ingest_soho_to_map_with_progress, inspect_map_store, list_quick_maps, open_map_renderer,
    parse_day_spec, remove_quick_map, resolve_client_jar, serve_map_web_blocking,
    start_map_web_server, sweep_map_thumbs,
};
pub use restic::{
    check_repo, import_existing_restic_repo, init_local_repo, list_snapshots,
    list_snapshots_target, rebuild_snapshots, run_archive_queue,
};
pub use scanner::{
    NOT_ARCHIVED_NOTE, compare_day_labels, inspect_zip_is_world, parse_day_number,
    scan_dropped_paths,
};
pub use sftp::{
    HostKeyPolicy, KnownHostEntry, SftpArchiveMode, SftpAuthKind, SftpClient, SftpCredentials,
    SftpEntry, SftpKnownHostsStore, SftpProgressEvent, SftpServerConfig, SftpServerStore,
    detect_archive_mode, download_and_archive_from_sftp, download_remote_entries, join_remote_path,
    normalize_sftp_host_and_port, parent_remote_path, suggest_next_snapshot_label,
};
pub use soho::{
    backup_soho_snapshot, import_existing_soho_repo, index_soho_repo, index_soho_repo_path,
    init_local_soho_repo, list_soho_stats, mark_archived_items, repair_soho_repo,
    repair_soho_repo_path, restore_soho_snapshot, verify_soho_repo,
};
pub use staging::{clean_staging_dir, unwrap_single_dir};
pub use store::{ArchiveEngine, ArchiveRepoConfig, ArchiveRepoStore};
pub use tools::{
    check_tool_health, find_ffmpeg, install_ffmpeg_tool, install_rclone_tool, install_restic_tool,
    resolve_tool_binary,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum RepoSource {
    Local,
    GoogleDrive,
}

#[derive(Debug, Clone, Default)]
pub struct ToolHealth {
    pub restic_version: Option<String>,
    pub rclone_version: Option<String>,
    pub rclone_remotes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveItemMode {
    Standard,
    MultiZip,
    RendersOrExtrasOnly,
    EmptySkip,
}

impl ArchiveItemMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "WORLD",
            Self::MultiZip => "MULTI-ZIP",
            Self::RendersOrExtrasOnly => "RENDERS",
            Self::EmptySkip => "EMPTY",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveQueueItem {
    pub id: String,
    pub label: String,
    pub source_dir: PathBuf,
    pub mode: ArchiveItemMode,
    pub primary_zip: Option<PathBuf>,
    pub secondary_world_zips: Vec<PathBuf>,
    pub non_world_zips: Vec<PathBuf>,
    pub fallback_world_dir: Option<PathBuf>,
    /// Further world folders next to `fallback_world_dir`, such as `world_nether`.
    pub extra_world_dirs: Vec<PathBuf>,
    pub renders: Vec<PathBuf>,
    pub other_files: Vec<PathBuf>,
    pub total_source_bytes: u64,
    pub already_in_repo: bool,
    pub selected: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ArchiveSnapshot {
    pub id: String,
    pub short_id: String,
    pub time: String,
    pub day_tag: Option<String>,
    pub project_tag: Option<String>,
    pub tags: Vec<String>,
    pub hostname: String,
}

impl ArchiveSnapshot {
    pub fn display_label(&self) -> &str {
        self.day_tag.as_deref().unwrap_or(&self.short_id)
    }
}

#[derive(Debug, Clone)]
pub struct ImportedRepoInfo {
    pub repo_target: String,
    pub snapshot_count: usize,
    pub suggested_name: String,
    pub suggested_project_tag: String,
    pub latest_snapshot_time: Option<String>,
    pub snapshots: Vec<ArchiveSnapshot>,
}

/// Backwards-compatible alias for [`ImportedRepoInfo`].
pub type ImportedResticInfo = ImportedRepoInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildScope {
    WorldOnly,
    FullSnapshot,
}

#[derive(Debug, Clone)]
pub struct RebuildRequest {
    pub tools_dir: PathBuf,
    pub cfg: ArchiveRepoConfig,
    pub source: RepoSource,
    pub snapshots: Vec<ArchiveSnapshot>,
    pub scope: RebuildScope,
    pub target: RebuildTarget,
    pub default_staging: PathBuf,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
pub enum RebuildTarget {
    ExtractToFolder(PathBuf),
    ExportAsZip(PathBuf),
    IntoInstanceSaves {
        saves_dir: PathBuf,
        world_name_prefix: String,
    },
}

#[derive(Debug, Clone)]
pub enum ArchiveProgressEvent {
    /// A world of the running queue was added to the repository's map.
    MapDayAdded {
        day: u32,
        snapshot: String,
    },
    Stage {
        index: usize,
        total: usize,
        label: String,
        message: String,
    },
    ItemProgress {
        label: String,
        phase: String,
        percent: f32,
        detail: String,
    },
    ItemFinished {
        index: usize,
        total: usize,
        label: String,
        mode: ArchiveItemMode,
        snapshot_id: String,
        raw_bytes: u64,
        packed_added: u64,
        elapsed_secs: f64,
    },
    ItemSkipped {
        index: usize,
        total: usize,
        label: String,
        reason: String,
    },
    /// One item failed. The queue goes on, and `Completed` or `Error` still follows.
    ItemFailed {
        index: usize,
        total: usize,
        label: String,
        error: String,
    },
    SyncProgress {
        line: String,
    },
    Paused(bool),
    Log(String),
    Completed {
        processed: usize,
        total_raw: u64,
        total_packed_added: u64,
        cancelled: bool,
    },
    SyncCompleted {
        cancelled: bool,
    },
    RebuildFinished {
        rebuilt: usize,
        output_paths: Vec<PathBuf>,
    },
    /// The job ended because of an error. Nothing follows.
    Error(String),
}

pub fn measure_local_repo_bytes(path: &Path) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut files = 0usize;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(meta) = entry.metadata() {
                bytes = bytes.saturating_add(meta.len());
                files += 1;
            }
        }
    }
    (bytes, files)
}

/// Check available free disk bytes for the volume containing `path`.
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    mub_base::fs_util::available_disk_bytes(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mub_base::paths::AppPaths;
    use std::collections::HashSet;
    use std::fs::{self, File};
    use std::io::Write;
    use tokio::sync::mpsc;
    use uuid::Uuid;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn create_test_zip(path: &Path, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let f = File::create(path).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn resolve_tool_binary_prefers_tools_dir() {
        let dir = std::env::temp_dir().join(format!("mub_tools_res_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let bin_name = if cfg!(windows) {
            "restic.exe"
        } else {
            "restic"
        };
        // Before file exists -> falls back to bare name
        assert_eq!(resolve_tool_binary("restic", &dir), PathBuf::from(bin_name));
        // After file exists -> resolves inside tools_dir
        let managed = dir.join(bin_name);
        fs::write(&managed, b"stub").unwrap();
        assert_eq!(resolve_tool_binary("restic", &dir), managed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mub_arch_store_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("archives.json");

        let mut store = ArchiveRepoStore::default();
        let mut cfg = ArchiveRepoConfig::new(
            "survival_world",
            "survival_world",
            Some(dir.join("repo")),
            "528491",
            Some("gdrive:Minecraft/Backups/restic_repo".into()),
        );
        cfg.source_world_folder = Some(dir.join("worlds"));
        cfg.unzip_workers = 2;
        let id = cfg.id.clone();
        store.upsert(cfg);
        store.save(&file).unwrap();

        let loaded = ArchiveRepoStore::load(&file).unwrap();
        assert_eq!(loaded.repos.len(), 1);
        let r = loaded.get(&id).unwrap();
        assert_eq!(r.name, "survival_world");
        assert_eq!(r.password, "528491");
        assert_eq!(r.unzip_workers, 2);
        assert!(r.has_local());
        assert!(r.has_remote());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scanner_classifies_standard_multizip_and_empty_days() {
        let dir = std::env::temp_dir().join(format!("mub_arch_scan_{}", Uuid::new_v4()));
        let worlds = dir.join("worlds");
        fs::create_dir_all(&worlds).unwrap();

        create_test_zip(
            &worlds.join("Day_2").join("world (2).zip"),
            &[
                ("world (2)/world/level.dat", b"level2"),
                ("world (2)/world/region/r.0.0.mca", b"region2"),
            ],
        );
        fs::write(worlds.join("Day_2").join("frame_02.png"), b"png2").unwrap();

        create_test_zip(
            &worlds.join("Day_10").join("world (10).zip"),
            &[("world/level.dat", b"level10")],
        );
        create_test_zip(
            &worlds.join("Day_10").join("textures.zip"),
            &[("concrete.jpg", b"jpg")],
        );

        fs::create_dir_all(worlds.join("Day_41")).unwrap();
        fs::create_dir_all(worlds.join("Day_170")).unwrap();
        fs::write(worlds.join("Day_170").join("frame_170.png"), b"png170").unwrap();

        let mut existing = HashSet::new();
        existing.insert("Day_2".to_string());

        let items = scan_dropped_paths(std::slice::from_ref(&worlds), &existing);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].label, "Day_2");
        assert_eq!(items[0].mode, ArchiveItemMode::Standard);
        assert!(items[0].already_in_repo);
        assert!(!items[0].selected);

        assert_eq!(items[1].label, "Day_10");
        assert_eq!(items[1].mode, ArchiveItemMode::MultiZip);
        assert!(items[1].primary_zip.is_some());
        assert_eq!(items[1].non_world_zips.len(), 1);
        assert!(items[1].selected);

        assert_eq!(items[2].label, "Day_41");
        assert_eq!(items[2].mode, ArchiveItemMode::EmptySkip);
        assert!(!items[2].selected);

        assert_eq!(items[3].label, "Day_170");
        assert_eq!(items[3].mode, ArchiveItemMode::RendersOrExtrasOnly);
        assert_eq!(items[3].renders.len(), 1);
        assert!(items[3].selected);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwrap_single_dir_preserves_multidimension_root() {
        let dir = std::env::temp_dir().join(format!("mub_unwrap_{}", Uuid::new_v4()));
        let c1 = dir.join("case1");
        fs::create_dir_all(c1.join("world (44)").join("world").join("region")).unwrap();
        fs::write(c1.join("world (44)").join("world").join("level.dat"), b"x").unwrap();
        let u1 = unwrap_single_dir(&c1);
        assert_eq!(u1, c1.join("world (44)").join("world"));

        let c2 = dir.join("case2");
        fs::create_dir_all(c2.join("archive").join("world").join("region")).unwrap();
        fs::create_dir_all(c2.join("archive").join("world_nether")).unwrap();
        let u2 = unwrap_single_dir(&c2);
        assert_eq!(u2, c2.join("archive"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn end_to_end_restic_backup_and_rebuild() {
        let tools_dir = std::env::temp_dir().join(format!("mub_tools_e2e_{}", Uuid::new_v4()));
        let health = check_tool_health(&tools_dir).await;
        if health.restic_version.is_none() {
            return;
        }

        let dir = std::env::temp_dir().join(format!("mub_e2e_restic_{}", Uuid::new_v4()));
        let worlds = dir.join("worlds");
        let repo = dir.join("restic_repo");
        let staging = dir.join("archive_stage");
        fs::create_dir_all(&worlds).unwrap();

        let shared_region = vec![b'R'; 128 * 1024];
        create_test_zip(
            &worlds.join("Day_01").join("world (1).zip"),
            &[
                ("world (1)/world/level.dat", b"day1"),
                ("world (1)/world/region/r.0.0.mca", &shared_region),
            ],
        );
        fs::write(worlds.join("Day_01").join("frame_01.png"), b"png1").unwrap();

        create_test_zip(
            &worlds.join("Day_02").join("world (2).zip"),
            &[
                ("world (2)/world/level.dat", b"day2"),
                ("world (2)/world/region/r.0.0.mca", &shared_region),
            ],
        );

        let mut cfg = ArchiveRepoConfig::new(
            "test_proj",
            "test_proj",
            Some(repo.clone()),
            "testpass123",
            None,
        );
        // Exercise parallel producer-consumer unzip pipeline
        cfg.unzip_workers = 2;
        // Temp dirs under CI/dev hosts may have less than the 50 GB default free-space guard
        cfg.min_free_gb = 0.0;

        let items = scan_dropped_paths(std::slice::from_ref(&worlds), &HashSet::new());
        assert_eq!(items.len(), 2);

        let pause = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, mut rx) = mpsc::unbounded_channel();
        run_archive_queue(
            cfg.clone(),
            tools_dir.clone(),
            staging.clone(),
            items,
            pause,
            cancel,
            tx,
        )
        .await;

        let mut completed_ok = false;
        let mut errors = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ArchiveProgressEvent::Completed { processed, .. } => {
                    assert_eq!(processed, 2);
                    completed_ok = true;
                }
                ArchiveProgressEvent::Error(err) => errors.push(err),
                _ => {}
            }
        }
        assert!(
            completed_ok,
            "restic archive queue did not complete; errors: {errors:?}"
        );

        let snaps = list_snapshots(&tools_dir, &cfg, RepoSource::Local)
            .await
            .unwrap();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].display_label(), "Day_01");
        assert_eq!(snaps[1].display_label(), "Day_02");

        // Rebuild 1: ExtractToFolder
        let out_folder = dir.join("out_folder");
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        rebuild_snapshots(
            RebuildRequest {
                tools_dir: tools_dir.clone(),
                cfg: cfg.clone(),
                source: RepoSource::Local,
                snapshots: vec![snaps[0].clone()],
                scope: RebuildScope::FullSnapshot,
                target: RebuildTarget::ExtractToFolder(out_folder.clone()),
                default_staging: staging.clone(),
                cancel: Default::default(),
            },
            tx1,
        )
        .await;
        let mut rebuilt_folder = None;
        while let Ok(ev) = rx1.try_recv() {
            if let ArchiveProgressEvent::RebuildFinished { output_paths, .. } = ev {
                rebuilt_folder = output_paths.into_iter().next();
            }
        }
        let rf = rebuilt_folder.unwrap();
        assert!(rf.join("world").join("level.dat").is_file());
        assert!(rf.join("renders").join("frame_01.png").is_file());

        // Rebuild 2: ExportAsZip
        let out_zips = dir.join("out_zips");
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        rebuild_snapshots(
            RebuildRequest {
                tools_dir: tools_dir.clone(),
                cfg: cfg.clone(),
                source: RepoSource::Local,
                snapshots: vec![snaps[1].clone()],
                scope: RebuildScope::WorldOnly,
                target: RebuildTarget::ExportAsZip(out_zips.clone()),
                default_staging: staging.clone(),
                cancel: Default::default(),
            },
            tx2,
        )
        .await;
        let mut rebuilt_zip = None;
        while let Ok(ev) = rx2.try_recv() {
            if let ArchiveProgressEvent::RebuildFinished { output_paths, .. } = ev {
                rebuilt_zip = output_paths.into_iter().next();
            }
        }
        let rz = rebuilt_zip.unwrap();
        assert!(rz.is_file());
        assert!(inspect_zip_is_world(&rz).unwrap());

        // Rebuild 3: IntoInstanceSaves
        let saves_dir = dir.join("instance_saves");
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        rebuild_snapshots(
            RebuildRequest {
                tools_dir,
                cfg: cfg.clone(),
                source: RepoSource::Local,
                snapshots: vec![snaps[0].clone()],
                scope: RebuildScope::WorldOnly,
                target: RebuildTarget::IntoInstanceSaves {
                    saves_dir: saves_dir.clone(),
                    world_name_prefix: "pilot".into(),
                },
                default_staging: staging,
                cancel: Default::default(),
            },
            tx3,
        )
        .await;
        let mut rebuilt_save = None;
        while let Ok(ev) = rx3.try_recv() {
            if let ArchiveProgressEvent::RebuildFinished { output_paths, .. } = ev {
                rebuilt_save = output_paths.into_iter().next();
            }
        }
        let rs = rebuilt_save.unwrap();
        assert!(rs.join("level.dat").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn end_to_end_soho_backup_index_verify_restore() {
        let dir = std::env::temp_dir().join(format!("mub_e2e_soho_{}", Uuid::new_v4()));
        let world_dir = dir.join("world_src");
        let repo_dir = dir.join("soho_repo");
        let restore_dir = dir.join("restored_world");
        fs::create_dir_all(world_dir.join("region")).unwrap();
        fs::write(world_dir.join("level.dat"), b"soho-level-data").unwrap();
        fs::write(
            world_dir.join("region").join("r.0.0.mca"),
            vec![0x42u8; 4096],
        )
        .unwrap();

        init_local_soho_repo(&repo_dir).unwrap();
        let report =
            backup_soho_snapshot(&repo_dir, &world_dir, "Day_01", SohoBackupMode::Zstd, None)
                .unwrap();
        assert_eq!(report.id, "Day_01");
        assert!(report.world_bytes > 0);

        let stats = list_soho_stats(&repo_dir).unwrap();
        assert_eq!(stats.snapshots.len(), 1);
        assert_eq!(stats.snapshots[0].id, "Day_01");

        let verify = verify_soho_repo(&repo_dir).unwrap();
        assert_eq!(verify.generations_checked, 1);

        let idx = index_soho_repo_path(&repo_dir).unwrap();
        assert_eq!(idx.generations, 1);

        let info = import_existing_soho_repo(&repo_dir).unwrap();
        assert_eq!(info.snapshot_count, 1);

        restore_soho_snapshot(&repo_dir, "Day_01", &restore_dir, false, None).unwrap();
        assert_eq!(
            fs::read(restore_dir.join("level.dat")).unwrap(),
            b"soho-level-data"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn build_test_anvil_mca(block_name: &str) -> Vec<u8> {
        let mut b = Vec::new();
        let push_str = |buf: &mut Vec<u8>, s: &str| {
            buf.extend((s.len() as u16).to_be_bytes());
            buf.extend(s.as_bytes());
        };
        let push_int = |buf: &mut Vec<u8>, k: &str, v: i32| {
            buf.push(3);
            push_str(buf, k);
            buf.extend(v.to_be_bytes());
        };
        let push_str_tag = |buf: &mut Vec<u8>, k: &str, v: &str| {
            buf.push(8);
            push_str(buf, k);
            push_str(buf, v);
        };
        b.push(10);
        push_str(&mut b, "");
        push_int(&mut b, "DataVersion", 3465);
        push_str_tag(&mut b, "Status", "minecraft:full");
        push_int(&mut b, "xPos", 0);
        push_int(&mut b, "zPos", 0);
        push_int(&mut b, "yPos", -4);
        b.push(9);
        push_str(&mut b, "sections");
        b.push(10);
        b.extend(1i32.to_be_bytes());
        b.push(1);
        push_str(&mut b, "Y");
        b.push(0);
        b.push(10);
        push_str(&mut b, "block_states");
        b.push(9);
        push_str(&mut b, "palette");
        b.push(10);
        b.extend(1i32.to_be_bytes());
        push_str_tag(&mut b, "Name", block_name);
        b.push(0);
        b.push(0);
        b.push(10);
        push_str(&mut b, "biomes");
        b.push(9);
        push_str(&mut b, "palette");
        b.push(8);
        b.extend(1i32.to_be_bytes());
        push_str(&mut b, "minecraft:plains");
        b.push(0);
        b.push(0);
        b.push(0);

        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&b).unwrap();
        let compressed = enc.finish().unwrap();
        let payload_len = 1 + compressed.len();
        let sectors = (4 + payload_len).div_ceil(4096);
        let mut mca = vec![0u8; (2 + sectors) * 4096];
        mca[2] = 2;
        mca[3] = sectors as u8;
        mca[8192..8196].copy_from_slice(&(payload_len as u32).to_be_bytes());
        mca[8196] = 2;
        mca[8197..8197 + compressed.len()].copy_from_slice(&compressed);
        mca
    }

    fn write_world(dir: &Path, block: &str) {
        fs::create_dir_all(dir.join("region")).unwrap();
        fs::write(dir.join("level.dat"), b"level").unwrap();
        fs::write(
            dir.join("region").join("r.0.0.mca"),
            build_test_anvil_mca(block),
        )
        .unwrap();
    }

    #[test]
    fn quick_maps_from_folder_and_zip_can_be_removed() {
        let dir = std::env::temp_dir().join(format!("mub_quick_{}", Uuid::new_v4()));
        let paths = AppPaths::from_root(dir.join("data"));
        let world = dir.join("Day_07");
        write_world(&world, "minecraft:stone");

        let zip = dir.join("Base.zip");
        let region = build_test_anvil_mca("minecraft:dirt");
        create_test_zip(&zip, &[("Base/region/r.0.0.mca", &region)]);

        let folder_map = add_quick_map(&paths, &world, None, None).unwrap();
        let zip_map = add_quick_map(&paths, &zip, None, None).unwrap();
        let again = add_quick_map(&paths, &world, None, None).unwrap();
        assert_eq!(folder_map.name, "Day_07");
        assert_eq!(again.name, "Day_07-2");
        assert_eq!(inspect_map_store(&folder_map.store_dir).days[0].day, 7);
        assert_eq!(inspect_map_store(&zip_map.store_dir).days.len(), 1);

        // Nothing is left behind by a source without region files.
        let empty = dir.join("empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(add_quick_map(&paths, &empty, None, None).is_err());
        let names: Vec<_> = list_quick_maps(&paths)
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(names, ["Base", "Day_07", "Day_07-2"]);
        assert_eq!(fs::read_dir(paths.quick_maps_dir()).unwrap().count(), 3);

        assert!(remove_quick_map(&paths, "../data").is_err());
        remove_quick_map(&paths, "Base").unwrap();
        assert_eq!(list_quick_maps(&paths).len(), 2);
        assert!(world.join("region").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn soho_queue_maps_each_world_as_it_is_backed_up() {
        let dir = std::env::temp_dir().join(format!("mub_live_{}", Uuid::new_v4()));
        let mut items = Vec::new();
        for (label, block) in [("Day_01", "minecraft:stone"), ("Day_02", "minecraft:dirt")] {
            let world = dir.join(label);
            write_world(&world, block);
            items.push(ArchiveQueueItem {
                id: label.into(),
                label: label.into(),
                source_dir: world.clone(),
                mode: ArchiveItemMode::Standard,
                primary_zip: None,
                secondary_world_zips: Vec::new(),
                non_world_zips: Vec::new(),
                fallback_world_dir: Some(world),
                extra_world_dirs: Vec::new(),
                renders: Vec::new(),
                other_files: Vec::new(),
                total_source_bytes: 0,
                already_in_repo: false,
                selected: true,
                notes: Vec::new(),
            });
        }
        let cfg = ArchiveRepoConfig::new_soho(
            "live",
            "live",
            Some(dir.join("repo")),
            SohoBackupMode::Zstd,
            None,
        );
        assert!(cfg.map_auto_ingest);
        let store = dir.join("data").join("archive_maps").join(&cfg.id);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        run_archive_queue(
            cfg,
            dir.join("tools"),
            dir.join("data").join("archive_stage"),
            items,
            Default::default(),
            Default::default(),
            tx,
        )
        .await;

        let mut order = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                ArchiveProgressEvent::ItemFinished { label, .. } => order.push(label),
                ArchiveProgressEvent::MapDayAdded { snapshot, .. } => {
                    order.push(format!("map {snapshot}"));
                }
                _ => {}
            }
        }
        assert_eq!(order, ["Day_01", "map Day_01", "Day_02", "map Day_02"]);
        assert_eq!(inspect_map_store(&store).days.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mapping_is_on_for_configs_saved_before_it_existed() {
        let cfg = ArchiveRepoConfig::new_soho(
            "a",
            "a",
            Some(PathBuf::from("repo")),
            SohoBackupMode::Zstd,
            None,
        );
        let mut json = serde_json::to_value(cfg).unwrap();
        json.as_object_mut().unwrap().remove("map_auto_ingest");
        let old: ArchiveRepoConfig = serde_json::from_value(json).unwrap();
        assert!(old.map_auto_ingest);
    }

    #[tokio::test]
    async fn end_to_end_claudius_map_ingest_render_and_web_server() {
        // Minimal valid 1x1 opaque gray PNG (69 bytes).
        const ONE_BY_ONE_PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x90, 0x90, 0x90, 0xF8, 0x0F, 0x00, 0x04, 0x01, 0x01, 0xA0, 0x46, 0xAB,
            0xA2, 0xD2, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];

        let dir = std::env::temp_dir().join(format!("mub_e2e_claudius_{}", Uuid::new_v4()));
        let w1 = dir.join("w1");
        let w2 = dir.join("w2");
        let repo_dir = dir.join("soho_repo");
        let store_dir = dir.join("map_store");
        let jar_path = dir.join("client.jar");

        fs::create_dir_all(w1.join("region")).unwrap();
        fs::write(w1.join("level.dat"), b"level1").unwrap();
        fs::write(
            w1.join("region").join("r.0.0.mca"),
            build_test_anvil_mca("minecraft:stone"),
        )
        .unwrap();

        fs::create_dir_all(w2.join("region")).unwrap();
        fs::write(w2.join("level.dat"), b"level2").unwrap();
        fs::write(
            w2.join("region").join("r.0.0.mca"),
            build_test_anvil_mca("minecraft:grass_block"),
        )
        .unwrap();

        init_local_soho_repo(&repo_dir).unwrap();
        backup_soho_snapshot(&repo_dir, &w1, "Day_01", SohoBackupMode::Zstd, None).unwrap();
        backup_soho_snapshot(&repo_dir, &w2, "Day_02", SohoBackupMode::Zstd, None).unwrap();

        let summary = ingest_soho_to_map(&repo_dir, &store_dir, None, None, |_| {}).unwrap();
        assert_eq!(summary.days_added, 2);
        assert_eq!(summary.total_days, 2);

        let status = inspect_map_store(&store_dir);
        assert!(status.exists);
        assert_eq!(status.days.len(), 2);
        assert_eq!(status.days[0].snapshot, "Day_01");
        assert_eq!(status.days[1].snapshot, "Day_02");
        assert!(status.db_bytes > 0);

        create_test_zip(
            &jar_path,
            &[
                (
                    "assets/minecraft/blockstates/stone.json",
                    br#"{"variants":{"":{"model":"minecraft:block/stone"}}}"#,
                ),
                (
                    "assets/minecraft/blockstates/grass_block.json",
                    br#"{"variants":{"":{"model":"minecraft:block/grass_block"}}}"#,
                ),
                (
                    "assets/minecraft/models/block/cube_all.json",
                    br##"{"textures":{"all":"#all"}}"##,
                ),
                (
                    "assets/minecraft/models/block/stone.json",
                    br#"{"parent":"minecraft:block/cube_all","textures":{"all":"minecraft:block/stone"}}"#,
                ),
                (
                    "assets/minecraft/models/block/grass_block.json",
                    br#"{"parent":"minecraft:block/cube_all","textures":{"all":"minecraft:block/stone"}}"#,
                ),
                ("assets/minecraft/textures/block/stone.png", ONE_BY_ONE_PNG),
            ],
        );

        let renderer = open_map_renderer(&store_dir, &jar_path, &[]).unwrap();
        let v_day2 = MapView {
            day: 2,
            base: None,
            dim: "minecraft:overworld".into(),
            lo: -64,
            hi: 319,
            ghost: false,
        };
        let hit = renderer.probe(&v_day2, 0, 0).unwrap().unwrap();
        assert_eq!(hit.block, "minecraft:grass_block");
        assert_eq!(hit.y, 15);

        let diff_rgba = renderer
            .tile_rgba(
                &MapView {
                    base: Some(1),
                    ..v_day2.clone()
                },
                0,
                0,
                0,
            )
            .unwrap()
            .unwrap();
        assert_eq!(diff_rgba.len(), 512 * 512 * 4);

        let mut server = start_map_web_server(renderer, store_dir.clone(), Some(0), 1).unwrap();
        let base_url = server.url();
        let client = reqwest::Client::new();

        let html = client
            .get(&base_url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(html.contains("<title>Claudius</title>"));
        // The page's own files come from the same server.
        for file in ["viewer.js", "core.js", "viewer.css"] {
            let reply = client.get(format!("{base_url}{file}")).send().await;
            assert_eq!(reply.unwrap().status(), 200, "{file}");
        }

        let days_json: Vec<u32> = client
            .get(format!("{base_url}days"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(days_json, vec![1, 2]);

        let snaps_json: Vec<StoreDay> = client
            .get(format!("{base_url}snapshots"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snaps_json.len(), 2);
        assert_eq!(snaps_json[0].snapshot, "Day_01");
        assert_eq!(snaps_json[1].snapshot, "Day_02");

        let dims_json: serde_json::Value = client
            .get(format!("{base_url}dims?d=2"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(dims_json.get("minecraft:overworld").is_some());

        let probe_json: ProbeHit = client
            .get(format!(
                "{base_url}probe?d=2&dim=minecraft:overworld&lo=-64&hi=319&x=0&z=0"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(probe_json.block, "minecraft:grass_block");

        let tile_bytes = client
            .get(format!(
                "{base_url}tile?d=2&base=1&dim=minecraft:overworld&lo=-64&hi=319&z=0&x=0&y=0"
            ))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert!(tile_bytes.starts_with(b"\x89PNG"));

        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    fn world_at(dir: &Path, regions: &[&str]) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("level.dat"), dir.to_string_lossy().as_bytes()).unwrap();
        for r in regions {
            fs::create_dir_all(dir.join(r)).unwrap();
            fs::write(dir.join(r).join("r.0.0.mca"), r.as_bytes()).unwrap();
        }
    }

    fn scan_one(path: &Path) -> ArchiveQueueItem {
        let mut items = scan_dropped_paths(&[path.to_path_buf()], &HashSet::new());
        assert_eq!(items.len(), 1, "{items:?}");
        items.remove(0)
    }

    #[test]
    fn dropped_world_folder_is_archived_whole() {
        let dir = std::env::temp_dir().join(format!("mub_scan_direct_{}", Uuid::new_v4()));
        for (name, regions) in [
            ("classic", &["region", "DIM-1/region", "DIM1/region"][..]),
            ("overworld_only", &["region"]),
            ("Day_07", &["region", "DIM-1/region"]),
            (
                "new_layout",
                &[
                    "dimensions/minecraft/overworld/region",
                    "dimensions/minecraft/the_nether/region",
                ],
            ),
        ] {
            let world = dir.join(name);
            world_at(&world, regions);
            fs::write(world.join("icon.png"), b"icon").unwrap();
            // A backup someone left in the world must not replace the world.
            create_test_zip(&world.join("old.zip"), &[("level.dat", b"old")]);
            create_test_zip(&world.join("old2.zip"), &[("level.dat", b"old")]);
            let item = scan_one(&world);
            assert_eq!(item.fallback_world_dir.as_deref(), Some(world.as_path()));
            assert_eq!(item.mode, ArchiveItemMode::Standard);
            assert!(item.selected && item.primary_zip.is_none() && item.renders.is_empty());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_dimensions_stay_together_and_unrelated_worlds_do_not() {
        let dir = std::env::temp_dir().join(format!("mub_scan_multi_{}", Uuid::new_v4()));
        for parent in ["Day_05", "server"] {
            let day = dir.join(parent);
            world_at(&day.join("world"), &["region"]);
            world_at(&day.join("world_nether"), &["DIM-1/region"]);
            world_at(&day.join("world_the_end"), &["DIM1/region"]);
            fs::create_dir_all(day.join("plugins")).unwrap();
            let item = scan_one(&day);
            assert_eq!(item.fallback_world_dir, Some(day.join("world")));
            assert_eq!(
                item.extra_world_dirs,
                [day.join("world_nether"), day.join("world_the_end")]
            );
            assert_eq!(item.notes.last().unwrap(), "0_zip_fallback_dir:world");
            assert!(item.notes.contains(&format!("{NOT_ARCHIVED_NOTE}plugins")));

            let slot = dir.join("archive_stage").join("slot_1");
            let (pause, cancel) = Default::default();
            staging::stage_queue_item(&item, &slot, &pause, &cancel, None).unwrap();
            for part in ["world/region", "world_nether/DIM-1", "world_the_end/DIM1"] {
                assert!(slot.join("world").join(part).is_dir(), "{part}");
            }
        }

        let saves = dir.join("saves");
        world_at(&saves.join("Alpha"), &["region"]);
        world_at(&saves.join("Beta"), &["region"]);
        create_test_zip(&saves.join("Gamma.zip"), &[("Gamma/level.dat", b"g")]);
        let items = scan_dropped_paths(&[saves], &HashSet::new());
        let labels: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["Alpha", "Beta", "Gamma"]);
        assert!(items.iter().all(|i| i.selected));
        let _ = fs::remove_dir_all(&dir);
    }

    async fn run_soho_queue(
        dir: &Path,
        repo: &Path,
        items: Vec<ArchiveQueueItem>,
    ) -> (ArchiveRepoConfig, Vec<ArchiveProgressEvent>) {
        let cfg = ArchiveRepoConfig::new_soho(
            "q",
            "q",
            Some(repo.to_path_buf()),
            SohoBackupMode::Zstd,
            None,
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        run_archive_queue(
            cfg.clone(),
            dir.join("tools"),
            dir.join("data").join("archive_stage"),
            items,
            Default::default(),
            Default::default(),
            tx,
        )
        .await;
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        (cfg, events)
    }

    fn snapshot_ids(repo: &Path) -> HashSet<String> {
        let stats = list_soho_stats(repo).unwrap();
        stats.snapshots.into_iter().map(|s| s.id).collect()
    }

    #[tokio::test]
    async fn soho_queue_adds_a_secondary_zip_that_failed_before() {
        let dir = std::env::temp_dir().join(format!("mub_retry_{}", Uuid::new_v4()));
        let (day, repo) = (dir.join("Day_05"), dir.join("repo"));
        let big = vec![1u8; 5000];
        create_test_zip(&day.join("world.zip"), &[("level.dat", &big)]);
        // Names that are the same once sanitized.
        create_test_zip(&day.join("b 1.zip"), &[("level.dat", b"space")]);
        create_test_zip(&day.join("b_1.zip"), &[("level.dat", b"underscore")]);

        // The file vanishes between scan and backup.
        let item = scan_one(&day);
        assert_eq!(item.secondary_world_zips.len(), 2);
        let first = item.secondary_world_zips[0].clone();
        let saved = fs::read(&first).unwrap();
        fs::remove_file(&first).unwrap();
        let (_, events) = run_soho_queue(&dir, &repo, vec![item]).await;
        let is_failure =
            |e: &&ArchiveProgressEvent| matches!(e, ArchiveProgressEvent::ItemFailed { .. });
        assert_eq!(events.iter().filter(is_failure).count(), 1, "{events:?}");
        // The failure does not end the job.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ArchiveProgressEvent::Error(_)))
        );
        assert!(matches!(
            events.last(),
            Some(ArchiveProgressEvent::Completed { .. })
        ));
        assert_eq!(snapshot_ids(&repo).len(), 2);

        fs::write(&first, saved).unwrap();
        let existing = snapshot_ids(&repo);
        let mut items = scan_dropped_paths(std::slice::from_ref(&day), &existing);
        assert!(!items[0].selected);
        mark_archived_items(&mut items, ArchiveEngine::Soho, &existing);
        assert!(items[0].selected && !items[0].already_in_repo);
        let (_, events) = run_soho_queue(&dir, &repo, items).await;
        assert!(!events.iter().any(|e| is_failure(&e)), "{events:?}");

        let ids = snapshot_ids(&repo);
        assert_eq!(
            ids,
            HashSet::from(["Day_05", "Day_05__b_1", "Day_05__b_1_2"].map(String::from))
        );
        let mut contents = HashSet::new();
        for id in ["Day_05__b_1", "Day_05__b_1_2"] {
            let out = dir.join(id);
            restore_soho_snapshot(&repo, id, &out, false, None).unwrap();
            contents.insert(fs::read(out.join("level.dat")).unwrap());
        }
        assert_eq!(
            contents,
            HashSet::from([b"space".to_vec(), b"underscore".to_vec()])
        );

        let mut items = scan_dropped_paths(std::slice::from_ref(&day), &ids);
        mark_archived_items(&mut items, ArchiveEngine::Soho, &ids);
        assert!(items[0].already_in_repo && !items[0].selected);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn soho_queue_stores_renders_and_loose_files() {
        let dir = std::env::temp_dir().join(format!("mub_extras_{}", Uuid::new_v4()));
        let (day, repo) = (dir.join("Day_05"), dir.join("repo"));
        write_world(&day.join("world"), "minecraft:stone");
        fs::write(day.join("frame.png"), b"png").unwrap();
        fs::write(day.join("notes.txt"), b"notes").unwrap();
        create_test_zip(&day.join("textures.zip"), &[("a.jpg", b"jpg")]);
        let renders_only = dir.join("Day_06");
        fs::create_dir_all(&renders_only).unwrap();
        fs::write(renders_only.join("frame.png"), b"png6").unwrap();

        let items = vec![scan_one(&day), scan_one(&renders_only)];
        let (cfg, events) = run_soho_queue(&dir, &repo, items).await;
        let mapped: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ArchiveProgressEvent::MapDayAdded { day, snapshot } => {
                    Some((*day, snapshot.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(mapped, [(5, "Day_05")]);
        let ids = snapshot_ids(&repo);
        let extras = "Day_05__mub-extras";
        assert_eq!(
            ids,
            HashSet::from(["Day_05", extras, "Day_06__mub-extras"].map(String::from))
        );
        let out = dir.join("out");
        restore_soho_snapshot(&repo, extras, &out, false, None).unwrap();
        assert_eq!(fs::read(out.join("renders/frame.png")).unwrap(), b"png");
        assert_eq!(fs::read(out.join("extras/notes.txt")).unwrap(), b"notes");
        assert!(out.join("extras/textures.zip").is_file());

        // A later full map build must not turn the extras into days either.
        let store = dir.join("map");
        let summary = ingest_soho_to_map(&repo, &store, None, None, |_| {}).unwrap();
        assert_eq!(summary.days_added, 1);

        // Only the world goes into an instance, and a stopped restore writes nothing.
        let saves = dir.join("saves");
        let snaps = import_existing_soho_repo(&repo).unwrap().snapshots;
        for stopped in [true, false] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            rebuild_snapshots(
                RebuildRequest {
                    tools_dir: dir.join("tools"),
                    cfg: cfg.clone(),
                    source: RepoSource::Local,
                    snapshots: snaps.clone(),
                    scope: RebuildScope::FullSnapshot,
                    target: RebuildTarget::IntoInstanceSaves {
                        saves_dir: saves.clone(),
                        world_name_prefix: "w".into(),
                    },
                    default_staging: dir.join("data").join("archive_stage"),
                    cancel: Arc::new(AtomicBool::new(stopped)),
                },
                tx,
            )
            .await;
            let mut rebuilt = None;
            while let Ok(ev) = rx.try_recv() {
                if let ArchiveProgressEvent::RebuildFinished { output_paths, .. } = ev {
                    rebuilt = Some(output_paths);
                }
            }
            let expected = if stopped {
                vec![]
            } else {
                vec![saves.join("w_Day_05")]
            };
            assert_eq!(rebuilt.unwrap(), expected);
        }
        assert_eq!(fs::read_dir(&saves).unwrap().count(), 1);
        assert!(saves.join("w_Day_05").join("level.dat").is_file());
        let _ = fs::remove_dir_all(&dir);
    }
}
