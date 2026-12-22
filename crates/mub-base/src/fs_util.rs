use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use sha1::{Digest, Sha1};

use crate::error::{MubError, Result};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically write `data` to `path` via a unique sibling temp file, fsync, and rename.
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        rename_with_retry(&tmp, path)
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(write_res?)
}

fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if is_transient_rename_error(&e) && attempt < 4 => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(20 * (attempt + 1)));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn is_transient_rename_error(err: &std::io::Error) -> bool {
    let denied = err.kind() == std::io::ErrorKind::PermissionDenied;
    #[cfg(windows)]
    {
        denied || matches!(err.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        denied
    }
}

/// Atomically serialize `value` as pretty JSON to `path`.
pub fn atomic_write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(value)?;
    atomic_write_bytes(path, json.as_bytes())
}

pub fn sha1_hex(bytes: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

pub fn sha1_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Validate a single remote filename (rejects empty names, path separators, traversal, or drive colons).
pub fn sanitize_filename(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', ':', '\0'])
    {
        return Err(MubError::Download(format!(
            "Unsafe filename '{raw}' rejected"
        )));
    }
    Ok(trimmed.to_string())
}

/// Validate and normalize a relative archive entry path against zip-slip traversal.
pub fn sanitize_rel_path(raw: &str) -> Result<PathBuf> {
    let normalized = raw.replace('\\', "/");
    if normalized.contains(':') || normalized.contains('\0') {
        return Err(MubError::Modpack(format!("Unsafe path '{raw}' in archive")));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(MubError::Modpack(format!("Unsafe path '{raw}' in archive")));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(MubError::Modpack(format!("Empty path '{raw}' in archive")));
    }
    Ok(clean)
}

/// Total size in bytes of all files under `path` (0 if missing).
pub fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            }
        }
    }
    total
}

/// Cross-platform available disk space in bytes at `path` (or nearest existing ancestor).
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let mut probe = Some(path);
    while let Some(cur) = probe {
        if cur.exists() {
            return fs2::available_space(cur).ok();
        }
        probe = cur.parent();
    }
    None
}

/// Configure a `std::process::Command` so it does not flash a console window on Windows.
pub fn configure_background_std_command(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Configure a `tokio::process::Command` so it does not flash a console window on Windows.
pub fn configure_background_tokio_command(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Copy directory tree `src` recursively into `dst` (creating `dst` if needed).
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_overwrites_cleanly_and_leaves_no_tmp() {
        let dir = std::env::temp_dir().join(format!("mub-fs-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("store.json");

        atomic_write_json(&file, &serde_json::json!({ "v": 1 })).unwrap();
        atomic_write_json(&file, &serde_json::json!({ "v": 2 })).unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(val["v"], 2);
        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(entries.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_filename_and_rel_path_reject_traversal() {
        assert_eq!(
            sanitize_filename("sodium-0.6.jar").unwrap(),
            "sodium-0.6.jar"
        );
        for bad in [
            "",
            "  ",
            ".",
            "..",
            "../evil.jar",
            "a/b.jar",
            "a\\b.jar",
            "C:x.jar",
        ] {
            assert!(sanitize_filename(bad).is_err(), "expected err for {bad:?}");
        }

        assert_eq!(
            sanitize_rel_path("config/sodium.json").unwrap(),
            PathBuf::from("config").join("sodium.json")
        );
        for bad in ["../escape.txt", "/etc/passwd", "a/../../b", "C:\\x"] {
            assert!(sanitize_rel_path(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn available_disk_bytes_works_for_missing_child_path() {
        let probe = std::env::temp_dir().join("nonexistent-mub-subdir-xyz");
        assert!(available_disk_bytes(&probe).unwrap_or(0) > 0);
    }
}
