use std::collections::HashSet;

use crate::curseforge::compute_murmur2_fingerprint;
use crate::error::{MubError, Result};
use crate::fs_util;
use crate::paths::AppPaths;
use crate::profile::ModLoader;

use super::CatalogClient;
use super::manifest::{base_filename, load_content_manifest, upsert_content_meta};
use super::search::modrinth_version_to_catalog;
use super::types::{
    CatalogFile, CatalogVersion, ContentKind, ContentSource, DownloadProgress, InstalledContentMeta,
};

impl CatalogClient {
    #[allow(clippy::too_many_arguments)]
    pub async fn install_with_dependencies(
        &self,
        paths: &AppPaths,
        profile_ids: &[String],
        kind: ContentKind,
        root_version: &CatalogVersion,
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
    ) -> Result<Vec<String>> {
        self.install_with_dependencies_progress(
            paths,
            profile_ids,
            kind,
            root_version,
            mc_version,
            loader,
            |_| {},
        )
        .await
    }

    /// Same as [`install_with_dependencies`] but invokes `on_progress` with streaming
    /// byte-level download progress and install/cleanup stage updates.
    #[allow(clippy::too_many_arguments)]
    pub async fn install_with_dependencies_progress<F>(
        &self,
        paths: &AppPaths,
        profile_ids: &[String],
        kind: ContentKind,
        root_version: &CatalogVersion,
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
        mut on_progress: F,
    ) -> Result<Vec<String>>
    where
        F: FnMut(DownloadProgress),
    {
        let mut installed_files = Vec::new();
        let mut visited: HashSet<(ContentSource, String)> = HashSet::new();
        let mut queue = vec![root_version.clone()];

        while let Some(ver) = queue.pop() {
            if !visited.insert((ver.source, ver.project_id.to_ascii_lowercase())) {
                continue;
            }
            let fname = self
                .install_single_version_progress(paths, profile_ids, kind, &ver, &mut on_progress)
                .await?;
            installed_files.push(fname);

            for dep in &ver.dependencies {
                if !dep.required {
                    continue;
                }
                match dep.source {
                    ContentSource::Modrinth => {
                        if let Some(dep_vid) = &dep.version_id {
                            if let Ok(mr_ver) = self.modrinth.get_version(dep_vid).await
                                && !visited.contains(&(
                                    ContentSource::Modrinth,
                                    mr_ver.project_id.to_ascii_lowercase(),
                                ))
                            {
                                queue.push(modrinth_version_to_catalog(mr_ver));
                            }
                        } else if let Some(dep_pid) = &dep.project_id
                            && !visited
                                .contains(&(ContentSource::Modrinth, dep_pid.to_ascii_lowercase()))
                            && let Ok(vers) = self
                                .list_versions(
                                    ContentSource::Modrinth,
                                    dep_pid,
                                    kind,
                                    mc_version,
                                    loader,
                                )
                                .await
                            && let Some(latest) = vers.into_iter().next()
                        {
                            queue.push(latest);
                        }
                    }
                    ContentSource::CurseForge => {
                        if let Some(dep_pid) = &dep.project_id
                            && !visited.contains(&(
                                ContentSource::CurseForge,
                                dep_pid.to_ascii_lowercase(),
                            ))
                            && let Ok(vers) = self
                                .list_versions(
                                    ContentSource::CurseForge,
                                    dep_pid,
                                    kind,
                                    mc_version,
                                    loader,
                                )
                                .await
                            && let Some(latest) = vers.into_iter().next()
                        {
                            queue.push(latest);
                        }
                    }
                    ContentSource::GitHub => {}
                }
            }
        }

        Ok(installed_files)
    }

    pub(crate) async fn download_version_primary_bytes<F>(
        &self,
        version: &CatalogVersion,
        mut on_progress: F,
    ) -> Result<(CatalogFile, String, Vec<u8>)>
    where
        F: FnMut(DownloadProgress),
    {
        let file = version
            .files
            .iter()
            .find(|f| f.primary)
            .or_else(|| version.files.first())
            .ok_or_else(|| {
                MubError::Download(format!(
                    "Version '{}' has no downloadable files",
                    version.version_number
                ))
            })?
            .clone();

        let safe_name = fs_util::sanitize_filename(&file.filename)?;
        let fallback_size = (file.size > 0).then_some(file.size);
        on_progress(DownloadProgress {
            filename: safe_name.clone(),
            downloaded_bytes: 0,
            total_bytes: fallback_size,
            stage: format!("Connecting to {}...", version.source),
        });

        let download_url = self.resolve_file_download_url(version, &file).await?;
        let mut emit_dl = |downloaded: u64, total: Option<u64>| {
            on_progress(DownloadProgress {
                filename: safe_name.clone(),
                downloaded_bytes: downloaded,
                total_bytes: total.or(fallback_size),
                stage: format!("Downloading {safe_name}..."),
            });
        };
        let bytes = match version.source {
            ContentSource::Modrinth => {
                self.modrinth
                    .download_bytes_with_progress(&download_url, &mut emit_dl)
                    .await?
            }
            ContentSource::CurseForge => {
                let cf = self.curseforge.as_ref().ok_or_else(|| {
                    MubError::CurseForgeAuth("CurseForge API key is not configured".into())
                })?;
                cf.download_bytes_with_progress(&download_url, &mut emit_dl)
                    .await?
            }
            ContentSource::GitHub => {
                self.github
                    .download_bytes_with_progress(&download_url, &mut emit_dl)
                    .await?
            }
        };

        verify_downloaded_bytes(&bytes, &file)?;
        Ok((
            CatalogFile {
                filename: safe_name,
                ..file
            },
            download_url,
            bytes,
        ))
    }

    async fn install_single_version_progress<F>(
        &self,
        paths: &AppPaths,
        profile_ids: &[String],
        kind: ContentKind,
        version: &CatalogVersion,
        on_progress: &mut F,
    ) -> Result<String>
    where
        F: FnMut(DownloadProgress),
    {
        let (file, download_url, bytes) = self
            .download_version_primary_bytes(version, &mut *on_progress)
            .await?;

        let byte_len = bytes.len() as u64;
        let filename_for_prog = file.filename.clone();
        on_progress(DownloadProgress {
            filename: filename_for_prog.clone(),
            downloaded_bytes: byte_len,
            total_bytes: Some(byte_len),
            stage: format!("Verifying & installing {filename_for_prog}..."),
        });

        let actual_sha1 = fs_util::sha1_hex(&bytes);
        let actual_murmur2 = compute_murmur2_fingerprint(&bytes);

        let paths_owned = paths.clone();
        let pids_owned = profile_ids.to_vec();
        let version_owned = version.clone();
        let fname_owned = file.filename.clone();

        tokio::task::spawn_blocking(move || -> Result<()> {
            for pid in &pids_owned {
                install_bytes_to_profile(
                    &paths_owned,
                    pid,
                    kind,
                    &version_owned,
                    &fname_owned,
                    &bytes,
                    &actual_sha1,
                    actual_murmur2,
                    Some(&download_url),
                )?;
            }
            Ok(())
        })
        .await
        .map_err(|e| MubError::Download(format!("Install task failed: {e}")))??;

        Ok(file.filename)
    }

    /// Install a datapack version directly into a specific saved world's `datapacks/` folder.
    pub async fn install_datapack_to_world(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        world_folder: &str,
        version: &CatalogVersion,
    ) -> Result<String> {
        let (file, _, bytes) = self.download_version_primary_bytes(version, |_| {}).await?;
        let dp_dir = paths
            .saves_dir(profile_id)
            .join(world_folder)
            .join("datapacks");
        let dest = dp_dir.join(&file.filename);
        tokio::task::spawn_blocking(move || fs_util::atomic_write_bytes(&dest, &bytes))
            .await
            .map_err(|e| MubError::Download(format!("Datapack write task failed: {e}")))??;
        Ok(file.filename)
    }

    pub(crate) async fn resolve_file_download_url(
        &self,
        version: &CatalogVersion,
        file: &CatalogFile,
    ) -> Result<String> {
        if let Some(url) = &file.url
            && !url.trim().is_empty()
        {
            return Ok(url.clone());
        }
        if version.source == ContentSource::CurseForge
            && let Some(cf) = &self.curseforge
            && let Ok(mod_id) = version.project_id.parse::<u64>()
            && let Ok(file_id) = version.id.parse::<u64>()
            && let Some(url) = cf.get_download_url(mod_id, file_id).await?
        {
            return Ok(url);
        }

        let website_url = version
            .website_url
            .clone()
            .unwrap_or_else(|| match version.source {
                ContentSource::CurseForge => {
                    format!("https://www.curseforge.com/projects/{}", version.project_id)
                }
                ContentSource::Modrinth => {
                    format!("https://modrinth.com/project/{}", version.project_id)
                }
                ContentSource::GitHub => {
                    format!("https://github.com/{}/releases", version.project_id)
                }
            });
        Err(MubError::CurseForgeDistributionRestricted {
            filename: file.filename.clone(),
            website_url,
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn install_bytes_to_profile(
    paths: &AppPaths,
    profile_id: &str,
    kind: ContentKind,
    version: &CatalogVersion,
    safe_filename: &str,
    bytes: &[u8],
    actual_sha1: &str,
    actual_murmur2: u32,
    download_url: Option<&str>,
) -> Result<()> {
    let target_dir = kind.dir_for_profile(paths, profile_id);
    std::fs::create_dir_all(&target_dir)?;

    let prev_files: Vec<String> = load_content_manifest(paths, profile_id)
        .items
        .into_iter()
        .filter(|existing| {
            existing.kind == kind
                && existing.source == version.source
                && existing
                    .project_id
                    .eq_ignore_ascii_case(&version.project_id)
                && !base_filename(&existing.filename).eq_ignore_ascii_case(safe_filename)
        })
        .map(|m| m.filename)
        .collect();

    fs_util::atomic_write_bytes(&target_dir.join(safe_filename), bytes)?;

    let meta = InstalledContentMeta {
        source: version.source,
        kind,
        project_id: version.project_id.clone(),
        version_id: version.id.clone(),
        version_number: version.version_number.clone(),
        filename: safe_filename.to_string(),
        sha1: Some(actual_sha1.to_string()),
        murmur2: Some(actual_murmur2),
        download_url: download_url.map(str::to_string),
        title: Some(version.name.clone()),
        icon_url: None,
    };
    upsert_content_meta(paths, profile_id, meta)?;

    for old_fname in prev_files {
        remove_old_file_variants(&target_dir, &old_fname, safe_filename);
    }

    Ok(())
}

pub(crate) fn remove_old_file_variants(
    target_dir: &std::path::Path,
    old_fname: &str,
    keep_fname: &str,
) {
    let old_base = base_filename(old_fname);
    if old_base.eq_ignore_ascii_case(base_filename(keep_fname)) {
        return;
    }
    for candidate in [
        target_dir.join(old_fname),
        target_dir.join(format!("{old_base}.disabled")),
        target_dir.join(old_base),
    ] {
        if candidate.exists() {
            let _ = std::fs::remove_file(&candidate);
        }
    }
}

pub(crate) fn verify_downloaded_bytes(bytes: &[u8], file: &CatalogFile) -> Result<()> {
    if let Some(expected_sha1) = &file.sha1 {
        let actual = fs_util::sha1_hex(bytes);
        if !actual.eq_ignore_ascii_case(expected_sha1) {
            return Err(MubError::Download(format!(
                "SHA-1 mismatch for '{}': expected {expected_sha1}, got {actual}",
                file.filename
            )));
        }
    }
    if let Some(expected_mm) = file.murmur2 {
        let actual = compute_murmur2_fingerprint(bytes);
        if actual != expected_mm {
            return Err(MubError::Download(format!(
                "Murmur2 fingerprint mismatch for '{}': expected {expected_mm}, got {actual}",
                file.filename
            )));
        }
    }
    Ok(())
}
