use std::fs;
use std::path::{Path, PathBuf};

use crate::paths::AppPaths;

/// Reclaimable cache and temporary data categories managed under [`AppPaths`].
///
/// Profiles, worlds/saves, mods, configs, replays, rebuilt worlds, accounts, and
/// downloaded Minecraft assets/libraries/versions/runtimes/tools are never part
/// of any category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CacheKind {
    IconsAndDownloads,
    ArchiveIndex,
    InstanceNatives,
    ArchiveMaps,
    QuickMaps,
    WebviewData,
    ArchiveStaging,
}

impl CacheKind {
    pub const ALL: [CacheKind; 7] = [
        Self::IconsAndDownloads,
        Self::ArchiveIndex,
        Self::InstanceNatives,
        Self::ArchiveMaps,
        Self::QuickMaps,
        Self::WebviewData,
        Self::ArchiveStaging,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::IconsAndDownloads => "cache",
            Self::ArchiveIndex => "archive-index",
            Self::InstanceNatives => "natives",
            Self::ArchiveMaps => "archive-maps",
            Self::QuickMaps => "quick-maps",
            Self::WebviewData => "webview",
            Self::ArchiveStaging => "archive-staging",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::IconsAndDownloads => "Icon & installer cache",
            Self::ArchiveIndex => "Archive index cache",
            Self::InstanceNatives => "Extracted instance natives",
            Self::ArchiveMaps => "Archive map block stores",
            Self::QuickMaps => "Quick map block stores",
            Self::WebviewData => "Embedded webview data",
            Self::ArchiveStaging => "SFTP & archive staging",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::IconsAndDownloads => "Cached mod/pack icons and NeoForge installer JARs.",
            Self::ArchiveIndex => "Cached snapshot listings; reloaded on next refresh.",
            Self::InstanceNatives => "Unpacked .natives folders; re-extracted on launch.",
            Self::ArchiveMaps => "Claudius block stores built for archive repositories.",
            Self::QuickMaps => "Single-world block stores from Quick Maps.",
            Self::WebviewData => "Cached browser data for panel webview windows.",
            Self::ArchiveStaging => "Temporary transfer folders and partial .mub_part files.",
        }
    }

    /// Safe, low-cost caches selected by default.
    pub fn default_selected(self) -> bool {
        matches!(
            self,
            Self::IconsAndDownloads | Self::ArchiveIndex | Self::InstanceNatives
        )
    }

    /// Extra warning for opt-in categories that take time to rebuild or lose resumable state.
    pub fn warning(self) -> Option<&'static str> {
        match self {
            Self::IconsAndDownloads | Self::ArchiveIndex | Self::InstanceNatives => None,
            Self::ArchiveMaps => Some("Slow to rebuild from large archive repos"),
            Self::QuickMaps => Some("Removes saved quick-preview maps"),
            Self::WebviewData => Some("May sign out embedded panel webviews"),
            Self::ArchiveStaging => Some("Drops unfinished resumable .mub_part downloads"),
        }
    }

    pub fn is_archive_data(self) -> bool {
        matches!(
            self,
            Self::ArchiveMaps | Self::QuickMaps | Self::ArchiveStaging
        )
    }
}

#[derive(Debug, Clone)]
pub struct CacheCategoryUsage {
    pub kind: CacheKind,
    pub bytes: u64,
    pub files: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct CacheReport {
    pub categories: Vec<CacheCategoryUsage>,
    pub total_bytes: u64,
}

impl CacheReport {
    pub fn get(&self, kind: CacheKind) -> Option<&CacheCategoryUsage> {
        self.categories.iter().find(|c| c.kind == kind)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CacheClearOptions {
    pub kinds: Vec<CacheKind>,
    /// Skip `InstanceNatives` while any Minecraft/bot instance is running or preparing.
    pub skip_instance_natives: bool,
    /// Skip `ArchiveMaps`, `QuickMaps`, and `ArchiveStaging` while an archive/map job is active.
    pub skip_archive_data: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CacheClearResult {
    pub freed_bytes: u64,
    pub removed_files: u64,
    pub cleared: Vec<CacheKind>,
    pub skipped: Vec<(CacheKind, &'static str)>,
    pub errors: Vec<(CacheKind, String)>,
}

pub fn archive_index_cache_file(paths: &AppPaths) -> PathBuf {
    paths.root().join("archives-index-cache.json")
}

pub fn shared_cache_dir(paths: &AppPaths) -> PathBuf {
    paths.shared_dir().join("cache")
}

fn target_path(paths: &AppPaths, kind: CacheKind) -> PathBuf {
    match kind {
        CacheKind::IconsAndDownloads => shared_cache_dir(paths),
        CacheKind::ArchiveIndex => archive_index_cache_file(paths),
        CacheKind::InstanceNatives => paths.instances_dir(),
        CacheKind::ArchiveMaps => paths.archive_maps_dir(),
        CacheKind::QuickMaps => paths.quick_maps_dir(),
        CacheKind::WebviewData => paths.webview_data_dir(),
        CacheKind::ArchiveStaging => paths.archive_staging_dir(),
    }
}

/// Measure disk usage for every cache category under `paths` without following symlinks/junctions.
pub fn inspect_cache(paths: &AppPaths) -> CacheReport {
    let mut categories = Vec::with_capacity(CacheKind::ALL.len());
    let mut total_bytes = 0u64;

    for kind in CacheKind::ALL {
        let (bytes, files) = match kind {
            CacheKind::InstanceNatives => scan_instance_natives(paths),
            CacheKind::ArchiveIndex => scan_path(&archive_index_cache_file(paths)),
            _ => scan_path(&target_path(paths, kind)),
        };
        total_bytes = total_bytes.saturating_add(bytes);
        categories.push(CacheCategoryUsage {
            kind,
            bytes,
            files,
            path: target_path(paths, kind),
        });
    }

    CacheReport {
        categories,
        total_bytes,
    }
}

/// Clear the requested cache categories under `paths`, respecting active-work guards.
pub fn clear_cache(paths: &AppPaths, opts: &CacheClearOptions) -> CacheClearResult {
    let mut res = CacheClearResult::default();
    let mut seen = std::collections::HashSet::new();

    for &kind in &opts.kinds {
        if !seen.insert(kind) {
            continue;
        }
        if kind == CacheKind::InstanceNatives && opts.skip_instance_natives {
            res.skipped.push((kind, "instances are currently active"));
            continue;
        }
        if kind.is_archive_data() && opts.skip_archive_data {
            res.skipped
                .push((kind, "an archive or map job is currently running"));
            continue;
        }

        let (freed, files, err) = match kind {
            CacheKind::IconsAndDownloads => {
                let dir = shared_cache_dir(paths);
                let out = clear_dir_contents(&dir);
                let _ = fs::create_dir_all(paths.icon_cache_dir());
                out
            }
            CacheKind::ArchiveIndex => clear_file(&archive_index_cache_file(paths)),
            CacheKind::InstanceNatives => clear_instance_natives(paths),
            CacheKind::ArchiveMaps
            | CacheKind::QuickMaps
            | CacheKind::WebviewData
            | CacheKind::ArchiveStaging => clear_dir_contents(&target_path(paths, kind)),
        };

        res.freed_bytes = res.freed_bytes.saturating_add(freed);
        res.removed_files = res.removed_files.saturating_add(files);
        if let Some(msg) = err {
            res.errors.push((kind, msg));
        } else {
            res.cleared.push(kind);
        }
    }

    res
}

/// Human-readable byte formatter (binary units, compact).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn scan_path(path: &Path) -> (u64, u64) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if is_reparse_point(&meta) {
        return (0, 0);
    }
    if meta.is_file() {
        return (meta.len(), 1);
    }
    if !meta.is_dir() {
        return (0, 0);
    }

    let mut bytes = 0u64;
    let mut files = 0u64;
    let Ok(rd) = fs::read_dir(path) else {
        return (0, 0);
    };
    for entry in rd.flatten() {
        let (b, f) = scan_path(&entry.path());
        bytes = bytes.saturating_add(b);
        files = files.saturating_add(f);
    }
    (bytes, files)
}

fn instance_natives_dirs(paths: &AppPaths) -> Vec<PathBuf> {
    let instances = paths.instances_dir();
    let Ok(meta) = fs::symlink_metadata(&instances) else {
        return Vec::new();
    };
    if is_reparse_point(&meta) || !meta.is_dir() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(&instances) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let inst = entry.path();
        let Ok(inst_meta) = fs::symlink_metadata(&inst) else {
            continue;
        };
        if is_reparse_point(&inst_meta) || !inst_meta.is_dir() {
            continue;
        }
        let natives = inst.join(".natives");
        if natives.exists() {
            out.push(natives);
        }
    }
    out
}

fn scan_instance_natives(paths: &AppPaths) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    for dir in instance_natives_dirs(paths) {
        let (b, f) = scan_path(&dir);
        bytes = bytes.saturating_add(b);
        files = files.saturating_add(f);
    }
    (bytes, files)
}

fn clear_instance_natives(paths: &AppPaths) -> (u64, u64, Option<String>) {
    let mut freed = 0u64;
    let mut files = 0u64;
    let mut first_err = None;
    for dir in instance_natives_dirs(paths) {
        let (b, f, err) = remove_tree_contents(&dir, true);
        freed = freed.saturating_add(b);
        files = files.saturating_add(f);
        if first_err.is_none() {
            first_err = err;
        }
    }
    (freed, files, first_err)
}

fn clear_file(path: &Path) -> (u64, u64, Option<String>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0, None);
    };
    if is_reparse_point(&meta) || !meta.is_file() {
        return (0, 0, None);
    }
    match fs::remove_file(path) {
        Ok(()) => (meta.len(), 1, None),
        Err(e) => (0, 0, Some(format!("{}: {e}", path.display()))),
    }
}

fn clear_dir_contents(dir: &Path) -> (u64, u64, Option<String>) {
    remove_tree_contents(dir, false)
}

fn remove_tree_contents(dir: &Path, remove_self: bool) -> (u64, u64, Option<String>) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return (0, 0, None);
    };
    if is_reparse_point(&meta) || !meta.is_dir() {
        return (0, 0, None);
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => return (0, 0, Some(format!("{}: {e}", dir.display()))),
    };

    let mut freed = 0u64;
    let mut files = 0u64;
    let mut first_err = None;

    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(entry_meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if is_reparse_point(&entry_meta) {
            continue;
        }
        if entry_meta.is_file() {
            match fs::remove_file(&p) {
                Ok(()) => {
                    freed = freed.saturating_add(entry_meta.len());
                    files = files.saturating_add(1);
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(format!("{}: {e}", p.display()));
                    }
                }
            }
        } else if entry_meta.is_dir() {
            let (b, f, err) = remove_tree_contents(&p, true);
            freed = freed.saturating_add(b);
            files = files.saturating_add(f);
            if first_err.is_none() {
                first_err = err;
            }
        }
    }

    if remove_self
        && let Err(e) = fs::remove_dir(dir)
        && first_err.is_none()
    {
        first_err = Some(format!("{}: {e}", dir.display()));
    }

    (freed, files, first_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths() -> (PathBuf, AppPaths) {
        let dir = std::env::temp_dir().join(format!("mub-cache-test-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        paths.ensure_dirs().unwrap();
        (dir, paths)
    }

    #[test]
    fn inspect_and_clear_preserves_user_data_and_respects_selection() {
        let (dir, paths) = temp_paths();

        // Populate caches
        fs::write(paths.icon_cache_dir().join("abc.img"), vec![1u8; 1024]).unwrap();
        fs::write(archive_index_cache_file(&paths), b"{}").unwrap();
        let inst_dir = paths.instance_dir("bot-1");
        fs::create_dir_all(paths.natives_dir("bot-1")).unwrap();
        fs::write(
            paths.natives_dir("bot-1").join("lwjgl.dll"),
            vec![2u8; 2048],
        )
        .unwrap();
        fs::create_dir_all(paths.archive_map_store_dir("repo-1")).unwrap();
        fs::write(
            paths.archive_map_store_dir("repo-1").join("claudius.db"),
            vec![3u8; 4096],
        )
        .unwrap();
        fs::create_dir_all(paths.archive_staging_dir().join("job1")).unwrap();
        fs::write(
            paths
                .archive_staging_dir()
                .join("job1")
                .join("part.zip.mub_part"),
            vec![4u8; 8192],
        )
        .unwrap();

        // Populate user data that must NEVER be touched
        let save_file = paths.saves_dir("bot-1").join("level.dat");
        fs::create_dir_all(save_file.parent().unwrap()).unwrap();
        fs::write(&save_file, b"keep-save").unwrap();
        let mod_file = paths.mods_dir("bot-1").join("sodium.jar");
        fs::create_dir_all(mod_file.parent().unwrap()).unwrap();
        fs::write(&mod_file, b"keep-mod").unwrap();
        let replay_file = paths.replays_raw_dir().join("clip.zip");
        fs::write(&replay_file, b"keep-replay").unwrap();
        let rebuilt_file = paths.root().join("rebuilt_worlds").join("world.dat");
        fs::create_dir_all(rebuilt_file.parent().unwrap()).unwrap();
        fs::write(&rebuilt_file, b"keep-rebuilt").unwrap();
        fs::write(paths.profiles_file(), b"{\"profiles\":[]}").unwrap();

        let report = inspect_cache(&paths);
        assert_eq!(
            report.get(CacheKind::IconsAndDownloads).unwrap().bytes,
            1024
        );
        assert_eq!(report.get(CacheKind::ArchiveIndex).unwrap().bytes, 2);
        assert_eq!(report.get(CacheKind::InstanceNatives).unwrap().bytes, 2048);
        assert_eq!(report.get(CacheKind::ArchiveMaps).unwrap().bytes, 4096);
        assert_eq!(report.get(CacheKind::ArchiveStaging).unwrap().bytes, 8192);

        // Clear only default-selected categories
        let defaults: Vec<_> = CacheKind::ALL
            .into_iter()
            .filter(|k| k.default_selected())
            .collect();
        let res = clear_cache(
            &paths,
            &CacheClearOptions {
                kinds: defaults,
                skip_instance_natives: false,
                skip_archive_data: false,
            },
        );
        assert!(res.errors.is_empty());
        assert!(res.skipped.is_empty());
        assert_eq!(res.freed_bytes, 1024 + 2 + 2048);
        assert_eq!(res.removed_files, 3);
        assert!(paths.icon_cache_dir().is_dir());
        assert!(!archive_index_cache_file(&paths).exists());
        assert!(!inst_dir.join(".natives").exists());

        // Opt-in archive data and all user data remain untouched
        assert!(
            paths
                .archive_map_store_dir("repo-1")
                .join("claudius.db")
                .exists()
        );
        assert!(
            paths
                .archive_staging_dir()
                .join("job1")
                .join("part.zip.mub_part")
                .exists()
        );
        assert!(save_file.exists());
        assert!(mod_file.exists());
        assert!(replay_file.exists());
        assert!(rebuilt_file.exists());
        assert!(paths.profiles_file().exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_cache_respects_active_work_guards() {
        let (dir, paths) = temp_paths();
        fs::create_dir_all(paths.natives_dir("bot-1")).unwrap();
        let native = paths.natives_dir("bot-1").join("openal.dll");
        fs::write(&native, b"dll").unwrap();
        fs::create_dir_all(paths.archive_staging_dir().join("sftp_1")).unwrap();
        let part = paths
            .archive_staging_dir()
            .join("sftp_1")
            .join("a.mub_part");
        fs::write(&part, b"part").unwrap();

        let res = clear_cache(
            &paths,
            &CacheClearOptions {
                kinds: vec![CacheKind::InstanceNatives, CacheKind::ArchiveStaging],
                skip_instance_natives: true,
                skip_archive_data: true,
            },
        );
        assert_eq!(res.freed_bytes, 0);
        assert_eq!(res.skipped.len(), 2);
        assert!(native.exists());
        assert!(part.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_bytes_uses_expected_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GB");
    }
}
