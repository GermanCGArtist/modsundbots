mod gdrive;
mod restic;
mod scanner;
mod soho;
mod staging;
mod store;
mod tools;

use std::path::{Path, PathBuf};

pub use ::soho::{
    BackupMode as SohoBackupMode, BackupReport as SohoBackupReport, IndexReport as SohoIndexReport,
    RepoStats as SohoRepoStats, SnapSummary as SohoSnapSummary, VerifyReport as SohoVerifyReport,
};
pub use gdrive::{
    connect_google_drive, normalize_rclone_repo_target, strip_rclone_prefix, sync_repo_to_gdrive,
};
pub use restic::{
    check_repo, import_existing_restic_repo, init_local_repo, list_snapshots,
    list_snapshots_target, rebuild_snapshots, run_archive_queue,
};
pub use scanner::{compare_day_labels, inspect_zip_is_world, scan_dropped_paths};
pub use soho::{
    backup_soho_snapshot, import_existing_soho_repo, index_soho_repo, index_soho_repo_path,
    init_local_soho_repo, list_soho_stats, repair_soho_repo, repair_soho_repo_path,
    restore_soho_snapshot, verify_soho_repo,
};
pub use staging::{clean_staging_dir, unwrap_single_dir};
pub use store::{ArchiveEngine, ArchiveRepoConfig, ArchiveRepoStore};
pub use tools::{check_tool_health, install_rclone_tool, install_restic_tool, resolve_tool_binary};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    pub renders: Vec<PathBuf>,
    pub other_files: Vec<PathBuf>,
    pub total_source_bytes: u64,
    pub already_in_repo: bool,
    pub selected: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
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
    crate::fs_util::available_disk_bytes(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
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
        while let Ok(ev) = rx.try_recv() {
            if let ArchiveProgressEvent::Completed { processed, .. } = ev {
                assert_eq!(processed, 2);
                completed_ok = true;
            }
        }
        assert!(completed_ok);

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
}
