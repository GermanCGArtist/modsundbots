use std::collections::{HashMap, HashSet};

use crate::curseforge::compute_murmur2_fingerprint;
use crate::error::Result;
use crate::fs_util;
use crate::github::{FEATURED_GITHUB_REPOS, GhRelease, parse_repo_spec};
use crate::paths::AppPaths;
use crate::profile::ModLoader;

use super::CatalogClient;
use super::manifest::{base_filename, list_installed_content, toggle_installed_content};
use super::search::{
    cf_file_to_catalog_version, filter_versions_compat, gh_release_to_catalog_version,
    modrinth_loaders_for_kind, modrinth_version_to_catalog, select_latest_cf_file,
};
use super::types::{
    CatalogVersion, ContentKind, ContentSource, ContentUpdateInfo, DownloadProgress,
    InstalledContentItem,
};

impl CatalogClient {
    /// Identify installed content files via Modrinth SHA-1, CurseForge Murmur2, and GitHub
    /// releases, and check for available updates matching `mc_version` + `loader`.
    pub async fn identify_and_check_updates(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        kind: ContentKind,
        mc_version: &str,
        loader: &ModLoader,
    ) -> Result<Vec<ContentUpdateInfo>> {
        self.identify_and_check_updates_with_options(
            paths,
            profile_id,
            kind,
            mc_version,
            loader,
            &[],
            None,
        )
        .await
    }

    /// Check for available updates for a profile while respecting disabled GitHub repositories.
    pub async fn check_updates_with_disabled_repos(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        kind: ContentKind,
        mc_version: &str,
        loader: &ModLoader,
        disabled_github_repos: &[String],
    ) -> Result<Vec<ContentUpdateInfo>> {
        self.identify_and_check_updates_with_options(
            paths,
            profile_id,
            kind,
            mc_version,
            loader,
            disabled_github_repos,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn identify_and_check_updates_with_options(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        kind: ContentKind,
        mc_version: &str,
        loader: &ModLoader,
        disabled_github_repos: &[String],
        prefetched_gh_releases: Option<&HashMap<String, Vec<GhRelease>>>,
    ) -> Result<Vec<ContentUpdateInfo>> {
        let paths_owned = paths.clone();
        let pid_owned = profile_id.to_string();
        type HashedContentItem = (usize, String, u32);
        let (items, hashed) = tokio::task::spawn_blocking(
            move || -> Result<(Vec<InstalledContentItem>, Vec<HashedContentItem>)> {
                let items = list_installed_content(&paths_owned, &pid_owned, kind)?;
                let mut hashed = Vec::new();
                for (idx, item) in items.iter().enumerate() {
                    if !item.path.is_file() {
                        continue;
                    }
                    if let Ok(bytes) = std::fs::read(&item.path) {
                        hashed.push((
                            idx,
                            fs_util::sha1_hex(&bytes),
                            compute_murmur2_fingerprint(&bytes),
                        ));
                    }
                }
                Ok((items, hashed))
            },
        )
        .await
        .map_err(|e| crate::error::MubError::Download(format!("Hash scan task failed: {e}")))??;

        if items.is_empty() {
            return Ok(Vec::new());
        }

        let mut sha1_to_item: HashMap<String, &InstalledContentItem> = HashMap::new();
        let mut murmur_to_item: HashMap<u32, &InstalledContentItem> = HashMap::new();
        let mut all_sha1s = Vec::new();
        let mut all_murmurs = Vec::new();

        for (idx, s1, mm) in hashed {
            let item = &items[idx];
            all_sha1s.push(s1.clone());
            all_murmurs.push(mm);
            sha1_to_item.insert(s1, item);
            murmur_to_item.insert(mm, item);
        }

        let mut updates = Vec::new();
        let mut matched_filenames: HashSet<String> = HashSet::new();

        // 1. Modrinth SHA-1 identification + update check
        if !all_sha1s.is_empty() {
            let mr_loaders = modrinth_loaders_for_kind(kind, loader);
            let current_map = self
                .modrinth
                .get_versions_from_hashes(&all_sha1s)
                .await
                .unwrap_or_default();
            let update_map = self
                .modrinth
                .get_updates_from_hashes(&all_sha1s, mc_version, &mr_loaders)
                .await
                .unwrap_or_default();

            for (hash, latest_mr) in update_map {
                let Some(item) = sha1_to_item.get(&hash) else {
                    continue;
                };
                matched_filenames.insert(item.filename.clone());
                let cur_ver = current_map.get(&hash);
                let cur_id = cur_ver
                    .map(|v| v.id.as_str())
                    .or_else(|| item.meta.as_ref().map(|m| m.version_id.as_str()));
                let cur_num = cur_ver
                    .map(|v| v.version_number.clone())
                    .or_else(|| item.meta.as_ref().map(|m| m.version_number.clone()))
                    .unwrap_or_else(|| "unknown".to_string());

                if cur_id != Some(latest_mr.id.as_str()) {
                    updates.push(ContentUpdateInfo {
                        filename: item.filename.clone(),
                        kind,
                        current_version: cur_num,
                        latest_version: modrinth_version_to_catalog(latest_mr),
                        source: ContentSource::Modrinth,
                    });
                }
            }
        }

        // 2. CurseForge Murmur2 identification + update check for remaining items
        if let Some(cf) = &self.curseforge {
            let remaining_murmurs: Vec<u32> = murmur_to_item
                .iter()
                .filter(|(_, item)| !matched_filenames.contains(&item.filename))
                .map(|(&mm, _)| mm)
                .collect();

            if !remaining_murmurs.is_empty()
                && let Ok(fp_res) = cf.match_fingerprints(&remaining_murmurs).await
            {
                let loader_id = match kind {
                    ContentKind::Mod => loader.curseforge_loader_id(),
                    _ => None,
                };
                for m in fp_res.exact_matches {
                    let mm = m.file.file_fingerprint as u32;
                    let Some(item) = murmur_to_item.get(&mm) else {
                        continue;
                    };
                    if matched_filenames.contains(&item.filename) {
                        continue;
                    }
                    let candidate =
                        select_latest_cf_file(&m.latest_files, mc_version, loader_id).cloned();
                    if let Some(latest) = candidate
                        && latest.id != m.file.id
                    {
                        matched_filenames.insert(item.filename.clone());
                        updates.push(ContentUpdateInfo {
                            filename: item.filename.clone(),
                            kind,
                            current_version: m.file.display_name.clone(),
                            latest_version: cf_file_to_catalog_version(latest, None),
                            source: ContentSource::CurseForge,
                        });
                    }
                }
            }
        }

        // 3. GitHub release check:
        //    (a) Items with ContentSource::GitHub in `.mub-content.json`
        //    (b) Unmatched mods whose JAR stem matches `<repo_name>[-_]` of an enabled GitHub repo
        let enabled_repos = self.enabled_github_repo_specs(disabled_github_repos);
        for item in &items {
            if matched_filenames.contains(&item.filename) {
                continue;
            }
            if let Some(meta) = &item.meta
                && meta.source == ContentSource::GitHub
            {
                let is_disabled = disabled_github_repos
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&meta.project_id));
                if is_disabled {
                    continue;
                }
                if let Some(latest) = self
                    .latest_gh_version_for_repo(
                        &meta.project_id,
                        kind,
                        mc_version,
                        loader,
                        prefetched_gh_releases,
                    )
                    .await
                    && latest.id != meta.version_id
                    && latest.version_number != meta.version_number
                {
                    matched_filenames.insert(item.filename.clone());
                    updates.push(ContentUpdateInfo {
                        filename: item.filename.clone(),
                        kind,
                        current_version: meta.version_number.clone(),
                        latest_version: latest,
                        source: ContentSource::GitHub,
                    });
                }
                continue;
            }

            // Heuristic fallback for manually-dropped or untracked GitHub JARs (Mods only)
            if item.meta.is_none()
                && kind == ContentKind::Mod
                && let Some((repo_spec, latest)) = self
                    .match_untracked_gh_jar(
                        &item.filename,
                        &enabled_repos,
                        mc_version,
                        loader,
                        prefetched_gh_releases,
                    )
                    .await
            {
                let primary_name = latest
                    .files
                    .iter()
                    .find(|f| f.primary)
                    .or_else(|| latest.files.first())
                    .map(|f| f.filename.as_str())
                    .unwrap_or("");
                if !primary_name.is_empty()
                    && !base_filename(&item.filename).eq_ignore_ascii_case(primary_name)
                {
                    matched_filenames.insert(item.filename.clone());
                    updates.push(ContentUpdateInfo {
                        filename: item.filename.clone(),
                        kind,
                        current_version: format!("untracked ({repo_spec})"),
                        latest_version: latest,
                        source: ContentSource::GitHub,
                    });
                }
            }
        }

        Ok(updates)
    }

    pub(crate) fn enabled_github_repo_specs(&self, disabled_repos: &[String]) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for spec in FEATURED_GITHUB_REPOS
            .iter()
            .copied()
            .chain(self.github.custom_repos().iter().map(String::as_str))
        {
            if let Some((owner, repo)) = parse_repo_spec(spec) {
                let full = format!("{owner}/{repo}");
                let lower = full.to_ascii_lowercase();
                if disabled_repos
                    .iter()
                    .any(|d| d.trim().eq_ignore_ascii_case(&full))
                {
                    continue;
                }
                if seen.insert(lower) {
                    out.push(full);
                }
            }
        }
        out
    }

    async fn latest_gh_version_for_repo(
        &self,
        repo_spec: &str,
        kind: ContentKind,
        mc_version: &str,
        loader: &ModLoader,
        prefetched: Option<&HashMap<String, Vec<GhRelease>>>,
    ) -> Option<CatalogVersion> {
        if let Some(cache) = prefetched
            && let Some(releases) = cache.get(&repo_spec.to_ascii_lowercase())
        {
            let all_vers: Vec<CatalogVersion> = releases
                .iter()
                .cloned()
                .filter_map(|rel| {
                    gh_release_to_catalog_version(
                        &self.github,
                        repo_spec,
                        rel,
                        kind,
                        Some(mc_version),
                        Some(loader),
                    )
                })
                .collect();
            return filter_versions_compat(all_vers, kind, Some(mc_version), Some(loader))
                .into_iter()
                .next();
        }

        self.list_versions(
            ContentSource::GitHub,
            repo_spec,
            kind,
            Some(mc_version),
            Some(loader),
        )
        .await
        .ok()
        .and_then(|v| v.into_iter().next())
    }

    async fn match_untracked_gh_jar(
        &self,
        filename: &str,
        enabled_repos: &[String],
        mc_version: &str,
        loader: &ModLoader,
        prefetched: Option<&HashMap<String, Vec<GhRelease>>>,
    ) -> Option<(String, CatalogVersion)> {
        let base = base_filename(filename).to_ascii_lowercase();
        let stem = base.strip_suffix(".jar")?;

        for repo_spec in enabled_repos {
            let Some((_, repo_name)) = repo_spec.split_once('/') else {
                continue;
            };
            let repo_lower = repo_name.to_ascii_lowercase();
            let matches_stem = stem == repo_lower
                || stem.starts_with(&format!("{repo_lower}-"))
                || stem.starts_with(&format!("{repo_lower}_"));
            if !matches_stem {
                continue;
            }
            if let Some(latest) = self
                .latest_gh_version_for_repo(
                    repo_spec,
                    ContentKind::Mod,
                    mc_version,
                    loader,
                    prefetched,
                )
                .await
            {
                return Some((repo_spec.clone(), latest));
            }
        }
        None
    }

    pub async fn update_content_item(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        update: &ContentUpdateInfo,
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
    ) -> Result<String> {
        self.update_content_item_progress(paths, profile_id, update, mc_version, loader, |_| {})
            .await
    }

    /// Safely update a single installed content item: downloads and installs the new version
    /// FIRST, and only removes the previous file once the new version is verified and written.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_content_item_progress<F>(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        update: &ContentUpdateInfo,
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
        mut on_progress: F,
    ) -> Result<String>
    where
        F: FnMut(DownloadProgress),
    {
        let was_disabled = update.filename.ends_with(".disabled");
        let old_base = base_filename(&update.filename).to_string();

        let installed = self
            .install_with_dependencies_progress(
                paths,
                &[profile_id.to_string()],
                update.kind,
                &update.latest_version,
                mc_version,
                loader,
                &mut on_progress,
            )
            .await?;
        let new_name = installed
            .into_iter()
            .next()
            .unwrap_or_else(|| update.filename.clone());

        if !old_base.eq_ignore_ascii_case(base_filename(&new_name)) {
            let dir = update.kind.dir_for_profile(paths, profile_id);
            let old_path = dir.join(&update.filename);
            if old_path.exists() {
                let _ = std::fs::remove_file(&old_path);
            }
        }

        if was_disabled {
            toggle_installed_content(paths, profile_id, update.kind, &new_name)?;
            return Ok(format!("{new_name}.disabled"));
        }
        Ok(new_name)
    }

    pub async fn update_all_content(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        updates: &[ContentUpdateInfo],
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
    ) -> Result<Vec<String>> {
        self.update_all_content_progress(
            paths,
            profile_id,
            updates,
            mc_version,
            loader,
            |_, _, _| {},
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_all_content_progress<F>(
        &self,
        paths: &AppPaths,
        profile_id: &str,
        updates: &[ContentUpdateInfo],
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
        mut on_progress: F,
    ) -> Result<Vec<String>>
    where
        F: FnMut(usize, usize, DownloadProgress),
    {
        let total = updates.len();
        let mut updated = Vec::with_capacity(total);
        for (idx, u) in updates.iter().enumerate() {
            let fname = self
                .update_content_item_progress(paths, profile_id, u, mc_version, loader, |p| {
                    on_progress(idx, total, p);
                })
                .await?;
            updated.push(fname);
        }
        Ok(updated)
    }
}
