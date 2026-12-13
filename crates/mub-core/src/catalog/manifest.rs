use std::path::PathBuf;

use crate::error::Result;
use crate::fs_util;
use crate::paths::AppPaths;

use super::types::{
    ContentKind, ContentManifest, ContentSource, InstalledContentItem, InstalledContentMeta,
    LegacyModManifest, WorldInfo,
};

const CONTENT_MANIFEST_FILE: &str = ".mub-content.json";

pub fn content_manifest_path(paths: &AppPaths, profile_id: &str) -> PathBuf {
    paths.instance_dir(profile_id).join(CONTENT_MANIFEST_FILE)
}

pub(crate) fn load_content_manifest(paths: &AppPaths, profile_id: &str) -> ContentManifest {
    let path = content_manifest_path(paths, profile_id);
    match std::fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<ContentManifest>(&raw) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "Corrupt .mub-content.json");
                ContentManifest::default()
            }
        },
        Err(_) => ContentManifest::default(),
    }
}

pub(crate) fn save_content_manifest(
    paths: &AppPaths,
    profile_id: &str,
    manifest: &ContentManifest,
) -> Result<()> {
    let path = content_manifest_path(paths, profile_id);
    fs_util::atomic_write_json(&path, manifest)
}

pub(crate) fn merge_meta_into_manifest(manifest: &mut ContentManifest, meta: InstalledContentMeta) {
    let base_new = base_filename(&meta.filename);
    manifest.items.retain(|existing| {
        !(existing.kind == meta.kind
            && (base_filename(&existing.filename).eq_ignore_ascii_case(base_new)
                || (existing.source == meta.source
                    && existing.project_id.eq_ignore_ascii_case(&meta.project_id))))
    });
    manifest.items.push(meta);
}

pub fn upsert_content_meta(
    paths: &AppPaths,
    profile_id: &str,
    meta: InstalledContentMeta,
) -> Result<()> {
    let mut manifest = load_content_manifest(paths, profile_id);
    merge_meta_into_manifest(&mut manifest, meta);
    save_content_manifest(paths, profile_id, &manifest)
}

fn load_legacy_mod_metas(paths: &AppPaths, profile_id: &str) -> Vec<InstalledContentMeta> {
    let legacy_path = paths.mods_dir(profile_id).join(".mub-mods.json");
    let Ok(raw) = std::fs::read_to_string(&legacy_path) else {
        return Vec::new();
    };
    let Ok(legacy) = serde_json::from_str::<LegacyModManifest>(&raw) else {
        return Vec::new();
    };
    legacy
        .mods
        .into_values()
        .map(|entry| InstalledContentMeta {
            source: ContentSource::Modrinth,
            kind: ContentKind::Mod,
            project_id: entry.project_id,
            version_id: entry.version_id,
            version_number: entry.version_number,
            filename: entry.filename,
            sha1: None,
            murmur2: None,
            download_url: None,
            title: None,
            icon_url: None,
        })
        .collect()
}

pub fn list_installed_content(
    paths: &AppPaths,
    profile_id: &str,
    kind: ContentKind,
) -> Result<Vec<InstalledContentItem>> {
    let dir = kind.dir_for_profile(paths, profile_id);
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let manifest = load_content_manifest(paths, profile_id);
    let mut metas: Vec<InstalledContentMeta> = manifest
        .items
        .into_iter()
        .filter(|m| m.kind == kind)
        .collect();

    if kind == ContentKind::Mod {
        for legacy in load_legacy_mod_metas(paths, profile_id) {
            let base = base_filename(&legacy.filename);
            if !metas
                .iter()
                .any(|m| base_filename(&m.filename).eq_ignore_ascii_case(base))
            {
                metas.push(legacy);
            }
        }
    }

    let mut items = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if filename.starts_with('.') {
            continue;
        }
        let lower = filename.to_lowercase();
        let enabled = match kind {
            ContentKind::Mod => {
                if lower.ends_with(".jar") {
                    true
                } else if lower.ends_with(".jar.disabled") {
                    false
                } else {
                    continue;
                }
            }
            ContentKind::ResourcePack | ContentKind::Shader | ContentKind::DataPack => {
                if lower.ends_with(".zip") {
                    true
                } else if lower.ends_with(".zip.disabled") {
                    false
                } else {
                    continue;
                }
            }
            ContentKind::Modpack => continue,
        };

        let size_bytes = entry.metadata()?.len();
        let base = base_filename(filename);
        let meta = metas
            .iter()
            .find(|m| base_filename(&m.filename).eq_ignore_ascii_case(base))
            .cloned();

        items.push(InstalledContentItem {
            filename: filename.to_string(),
            kind,
            enabled,
            size_bytes,
            path,
            sha1: meta.as_ref().and_then(|m| m.sha1.clone()),
            murmur2: meta.as_ref().and_then(|m| m.murmur2),
            meta,
        });
    }

    items.sort_by_key(|a| a.filename.to_lowercase());
    Ok(items)
}

pub fn toggle_installed_content(
    paths: &AppPaths,
    profile_id: &str,
    kind: ContentKind,
    filename: &str,
) -> Result<()> {
    let dir = kind.dir_for_profile(paths, profile_id);
    let src = dir.join(filename);
    if !src.exists() {
        return Ok(());
    }
    let new_name = if let Some(stripped) = filename.strip_suffix(".disabled") {
        stripped.to_string()
    } else {
        format!("{filename}.disabled")
    };
    std::fs::rename(&src, dir.join(&new_name))?;

    let mut manifest = load_content_manifest(paths, profile_id);
    let base = base_filename(filename);
    let mut changed = false;
    for item in &mut manifest.items {
        if item.kind == kind && base_filename(&item.filename).eq_ignore_ascii_case(base) {
            item.filename = new_name.clone();
            changed = true;
        }
    }
    if changed {
        save_content_manifest(paths, profile_id, &manifest)?;
    }
    Ok(())
}

pub fn remove_installed_content(
    paths: &AppPaths,
    profile_id: &str,
    kind: ContentKind,
    filename: &str,
) -> Result<()> {
    let dir = kind.dir_for_profile(paths, profile_id);
    let target = dir.join(filename);
    if target.exists() {
        std::fs::remove_file(&target)?;
    }

    let mut manifest = load_content_manifest(paths, profile_id);
    let before = manifest.items.len();
    let base = base_filename(filename);
    manifest
        .items
        .retain(|m| !(m.kind == kind && base_filename(&m.filename).eq_ignore_ascii_case(base)));
    if manifest.items.len() != before {
        save_content_manifest(paths, profile_id, &manifest)?;
    }
    Ok(())
}

pub fn list_saved_worlds(paths: &AppPaths, profile_id: &str) -> Result<Vec<WorldInfo>> {
    let saves_dir = paths.saves_dir(profile_id);
    if !saves_dir.exists() {
        return Ok(Vec::new());
    }
    let mut worlds = Vec::new();
    for entry in std::fs::read_dir(&saves_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(folder_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if folder_name.starts_with('.') {
            continue;
        }
        let datapacks_dir = path.join("datapacks");
        let datapack_count = if datapacks_dir.exists() {
            std::fs::read_dir(&datapacks_dir)?
                .flatten()
                .filter(|e| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|x| x.eq_ignore_ascii_case("zip"))
                })
                .count()
        } else {
            0
        };
        worlds.push(WorldInfo {
            folder_name: folder_name.to_string(),
            path,
            datapacks_dir,
            datapack_count,
        });
    }
    worlds.sort_by_key(|a| a.folder_name.to_lowercase());
    Ok(worlds)
}

/// Copy all content files of `kind` and their manifest entries from `source_profile_id`
/// into each `target_profile_ids` (writes each target's `.mub-content.json` once).
pub fn sync_content_to_profiles(
    paths: &AppPaths,
    source_profile_id: &str,
    target_profile_ids: &[String],
    kind: ContentKind,
) -> Result<usize> {
    let items = list_installed_content(paths, source_profile_id, kind)?;
    let mut copied = 0usize;

    for target_pid in target_profile_ids {
        if target_pid == source_profile_id {
            continue;
        }
        let dest_dir = kind.dir_for_profile(paths, target_pid);
        std::fs::create_dir_all(&dest_dir)?;
        let mut manifest = load_content_manifest(paths, target_pid);
        let mut manifest_dirty = false;
        for item in &items {
            std::fs::copy(&item.path, dest_dir.join(&item.filename))?;
            if let Some(meta) = &item.meta {
                merge_meta_into_manifest(&mut manifest, meta.clone());
                manifest_dirty = true;
            }
            copied += 1;
        }
        if manifest_dirty {
            save_content_manifest(paths, target_pid, &manifest)?;
        }
    }
    Ok(copied)
}

pub(crate) fn list_all_tracked_meta(
    paths: &AppPaths,
    profile_id: &str,
) -> Vec<InstalledContentMeta> {
    let mut items = load_content_manifest(paths, profile_id).items;
    for legacy in load_legacy_mod_metas(paths, profile_id) {
        let base = base_filename(&legacy.filename);
        if !items.iter().any(|m| {
            m.kind == ContentKind::Mod && base_filename(&m.filename).eq_ignore_ascii_case(base)
        }) {
            items.push(legacy);
        }
    }
    items
}

pub(crate) fn base_filename(filename: &str) -> &str {
    filename.strip_suffix(".disabled").unwrap_or(filename)
}
