use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use uuid::Uuid;
use zip::ZipArchive;

use crate::fs_util::dir_size_bytes;

use super::{ArchiveItemMode, ArchiveQueueItem};

pub(crate) fn day_digits(name: &str) -> Option<&str> {
    let (prefix, rest) = name.split_once('_')?;
    if !prefix.eq_ignore_ascii_case("day") {
        return None;
    }
    let digits = rest.split('_').next()?;
    (!digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())).then_some(digits)
}

pub fn parse_day_number(name: &str) -> Option<u64> {
    day_digits(name)?.parse().ok()
}

pub fn compare_day_labels(a: &str, b: &str) -> std::cmp::Ordering {
    match (parse_day_number(a), parse_day_number(b)) {
        (Some(na), Some(nb)) => na.cmp(&nb).then_with(|| a.cmp(b)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()),
    }
}

pub(crate) fn sanitize_tag(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
            out.push(c);
        } else if c.is_whitespace() {
            out.push('_');
        }
    }
    if out.is_empty() {
        "world_archive".to_string()
    } else {
        out
    }
}

pub(crate) fn sanitize_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "snapshot".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn fmt_bytes_short(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GB {
        format!("{:.2} GB", bytes as f64 / GB)
    } else if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// Fast central-directory check of a `.zip` file to see if it contains a Minecraft world.
pub fn inspect_zip_is_world(zip_path: &Path) -> std::result::Result<bool, String> {
    let file = File::open(zip_path).map_err(|e| format!("open failed: {e}"))?;
    let archive = ZipArchive::new(file).map_err(|e| format!("zip header error: {e}"))?;
    for name in archive.file_names().flatten() {
        let norm = name.replace('\\', "/").to_ascii_lowercase();
        if norm == "level.dat"
            || norm.ends_with("/level.dat")
            || norm.starts_with("region/")
            || norm.contains("/region/")
            || norm.ends_with(".mca")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn find_existing_world_dir(day_dir: &Path) -> Option<PathBuf> {
    let Ok(rd) = fs::read_dir(day_dir) else {
        return None;
    };
    let mut children: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    children.sort();

    for child in &children {
        if child.join("level.dat").exists() || child.join("region").is_dir() {
            return Some(child.clone());
        }
        if let Ok(sub_rd) = fs::read_dir(child) {
            for sub in sub_rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
                if sub.join("level.dat").exists() || sub.join("region").is_dir() {
                    return Some(child.clone());
                }
            }
        }
    }
    None
}

fn classify_day_dir(day_dir: &Path, existing_day_tags: &HashSet<String>) -> ArchiveQueueItem {
    let label = day_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Day")
        .to_string();

    let mut zips: Vec<PathBuf> = Vec::new();
    let mut pngs: Vec<PathBuf> = Vec::new();
    let mut other_files: Vec<PathBuf> = Vec::new();

    if let Ok(rd) = fs::read_dir(day_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            match ext.as_str() {
                "zip" => zips.push(p),
                "png" => pngs.push(p),
                _ => other_files.push(p),
            }
        }
    }

    zips.sort();
    pngs.sort();
    other_files.sort();

    let mut world_zips: Vec<(PathBuf, u64)> = Vec::new();
    let mut non_world_zips: Vec<PathBuf> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    for zp in zips {
        let size = fs::metadata(&zp).map(|m| m.len()).unwrap_or(0);
        match inspect_zip_is_world(&zp) {
            Ok(true) => world_zips.push((zp, size)),
            Ok(false) => non_world_zips.push(zp),
            Err(err) => {
                let fname = zp
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("zip")
                    .to_string();
                notes.push(format!("{fname}: {err}"));
                non_world_zips.push(zp);
            }
        }
    }

    world_zips.sort_by_key(|a| std::cmp::Reverse(a.1));
    let primary_zip = world_zips.first().map(|(p, _)| p.clone());
    let secondary_world_zips: Vec<PathBuf> =
        world_zips.into_iter().skip(1).map(|(p, _)| p).collect();

    let mut fallback_world_dir = None;
    if primary_zip.is_none() {
        fallback_world_dir = find_existing_world_dir(day_dir);
        if let Some(ref fd) = fallback_world_dir {
            let fname = fd
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("dir")
                .to_string();
            notes.push(format!("0_zip_fallback_dir:{fname}"));
        }
    }

    let has_content = primary_zip.is_some()
        || fallback_world_dir.is_some()
        || !pngs.is_empty()
        || !other_files.is_empty()
        || !non_world_zips.is_empty();

    let mode = if !has_content {
        ArchiveItemMode::EmptySkip
    } else if primary_zip.is_none() && fallback_world_dir.is_none() {
        ArchiveItemMode::RendersOrExtrasOnly
    } else if !secondary_world_zips.is_empty() || !non_world_zips.is_empty() {
        ArchiveItemMode::MultiZip
    } else {
        ArchiveItemMode::Standard
    };

    let mut total_source_bytes = 0u64;
    if let Some(ref pz) = primary_zip {
        total_source_bytes =
            total_source_bytes.saturating_add(fs::metadata(pz).map(|m| m.len()).unwrap_or(0));
    } else if let Some(ref fd) = fallback_world_dir {
        total_source_bytes = total_source_bytes.saturating_add(dir_size_bytes(fd));
    }
    for f in secondary_world_zips
        .iter()
        .chain(non_world_zips.iter())
        .chain(pngs.iter())
        .chain(other_files.iter())
    {
        total_source_bytes =
            total_source_bytes.saturating_add(fs::metadata(f).map(|m| m.len()).unwrap_or(0));
    }

    let already_in_repo = existing_day_tags.contains(&label);
    let selected = !already_in_repo && mode != ArchiveItemMode::EmptySkip;

    ArchiveQueueItem {
        id: Uuid::new_v4().to_string(),
        label,
        source_dir: day_dir.to_path_buf(),
        mode,
        primary_zip,
        secondary_world_zips,
        non_world_zips,
        fallback_world_dir,
        renders: pngs,
        other_files,
        total_source_bytes,
        already_in_repo,
        selected,
        notes,
    }
}

fn item_from_single_zip(zip_path: &Path, existing_day_tags: &HashSet<String>) -> ArchiveQueueItem {
    let stem = zip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("world")
        .to_string();
    let size = fs::metadata(zip_path).map(|m| m.len()).unwrap_or(0);
    let mut notes = Vec::new();
    let is_world = match inspect_zip_is_world(zip_path) {
        Ok(b) => b,
        Err(err) => {
            notes.push(err);
            false
        }
    };
    let (mode, primary_zip, non_world_zips) = if is_world {
        (
            ArchiveItemMode::Standard,
            Some(zip_path.to_path_buf()),
            Vec::new(),
        )
    } else {
        notes.push("zip does not contain level.dat or region/".to_string());
        (
            ArchiveItemMode::RendersOrExtrasOnly,
            None,
            vec![zip_path.to_path_buf()],
        )
    };
    let already_in_repo = existing_day_tags.contains(&stem);
    let selected = !already_in_repo && is_world;

    ArchiveQueueItem {
        id: Uuid::new_v4().to_string(),
        label: stem,
        source_dir: zip_path.parent().unwrap_or(zip_path).to_path_buf(),
        mode,
        primary_zip,
        secondary_world_zips: Vec::new(),
        non_world_zips,
        fallback_world_dir: None,
        renders: Vec::new(),
        other_files: Vec::new(),
        total_source_bytes: size,
        already_in_repo,
        selected,
        notes,
    }
}

/// Scan any mix of dropped `.zip` files and/or folders (such as a `worlds/` directory of `Day_*`
/// folders, a single `Day_*` folder, or a folder of loose world zips) without modifying anything.
pub fn scan_dropped_paths(
    paths: &[PathBuf],
    existing_day_tags: &HashSet<String>,
) -> Vec<ArchiveQueueItem> {
    let mut items: Vec<ArchiveQueueItem> = Vec::new();
    let mut seen_keys: HashSet<PathBuf> = HashSet::new();

    for path in paths {
        if path.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ext == "zip" && seen_keys.insert(path.clone()) {
                items.push(item_from_single_zip(path, existing_day_tags));
            }
            continue;
        }
        if !path.is_dir() {
            continue;
        }

        let mut day_subdirs: Vec<PathBuf> = Vec::new();
        let mut top_zips: Vec<PathBuf> = Vec::new();
        let mut has_direct_world = path.join("level.dat").exists() || path.join("region").is_dir();

        if let Ok(rd) = fs::read_dir(path) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if parse_day_number(name).is_some() {
                        day_subdirs.push(p);
                    } else if p.join("level.dat").exists() || p.join("region").is_dir() {
                        has_direct_world = true;
                    }
                } else if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                {
                    top_zips.push(p);
                }
            }
        }

        if !day_subdirs.is_empty() {
            day_subdirs.sort_by(|a, b| {
                let na = a.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let nb = b.file_name().and_then(|n| n.to_str()).unwrap_or("");
                compare_day_labels(na, nb)
            });
            for sd in day_subdirs {
                if seen_keys.insert(sd.clone()) {
                    items.push(classify_day_dir(&sd, existing_day_tags));
                }
            }
        } else {
            let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let is_single_day_dir = parse_day_number(dir_name).is_some();

            if is_single_day_dir
                || (top_zips.len() <= 1 && (has_direct_world || !top_zips.is_empty()))
            {
                if seen_keys.insert(path.clone()) {
                    items.push(classify_day_dir(path, existing_day_tags));
                }
            } else if !top_zips.is_empty() {
                top_zips.sort();
                for zp in top_zips {
                    if seen_keys.insert(zp.clone()) {
                        items.push(item_from_single_zip(&zp, existing_day_tags));
                    }
                }
            } else if seen_keys.insert(path.clone()) {
                items.push(classify_day_dir(path, existing_day_tags));
            }
        }
    }

    items.sort_by(|a, b| compare_day_labels(&a.label, &b.label));
    items
}
