use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::curseforge::compute_murmur2_fingerprint;
use crate::error::Result;
use crate::fs_util;
use crate::github::{GhRelease, parse_repo_spec};
use crate::paths::AppPaths;
use crate::profile::Profile;

use super::CatalogClient;
use super::install::{install_bytes_to_profile, remove_old_file_variants};
use super::manifest::toggle_installed_content;
use super::types::{CatalogVersion, ContentKind, ContentSource, ContentUpdateInfo};

#[derive(Debug, Clone)]
pub struct FleetUpdateOptions {
    pub target_profile_ids: Vec<String>,
    pub running_profile_ids: HashSet<String>,
    pub kinds: Vec<ContentKind>,
    pub disabled_github_repos: Vec<String>,
}

impl Default for FleetUpdateOptions {
    fn default() -> Self {
        Self {
            target_profile_ids: Vec::new(),
            running_profile_ids: HashSet::new(),
            kinds: vec![ContentKind::Mod],
            disabled_github_repos: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FleetUpdateProgress {
    pub stage: String,
    pub current: usize,
    pub total: usize,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileUpdateSummary {
    pub profile_id: String,
    pub profile_name: String,
    pub updated_mods: Vec<String>,
    pub failed_mods: Vec<(String, String)>,
    pub skipped_running: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FleetUpdateReport {
    pub updated_profiles: usize,
    pub skipped_running: Vec<String>,
    pub up_to_date_profiles: usize,
    pub downloaded_unique_files: usize,
    pub total_mods_updated: usize,
    pub details: Vec<ProfileUpdateSummary>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct ArtifactCacheKey {
    source: ContentSource,
    version_id: String,
    filename: String,
}

struct CachedArtifact {
    filename: String,
    bytes: Vec<u8>,
    sha1: String,
    murmur2: u32,
    download_url: String,
}

impl CatalogClient {
    /// Scan and auto-update installed content across multiple profiles (Modrinth + CurseForge +
    /// enabled GitHub releases), downloading each unique updated file once and skipping running profiles.
    pub async fn auto_update_fleet<F>(
        &self,
        paths: &AppPaths,
        profiles: &[Profile],
        opts: &FleetUpdateOptions,
        mut on_progress: F,
    ) -> Result<FleetUpdateReport>
    where
        F: FnMut(FleetUpdateProgress),
    {
        let mut report = FleetUpdateReport::default();

        let target_set: HashSet<&str> =
            opts.target_profile_ids.iter().map(String::as_str).collect();
        let selected_profiles: Vec<&Profile> = if target_set.is_empty() {
            profiles.iter().collect()
        } else {
            profiles
                .iter()
                .filter(|p| target_set.contains(p.id.as_str()))
                .collect()
        };

        let mut stopped_profiles: Vec<&Profile> = Vec::new();
        for p in selected_profiles {
            if opts.running_profile_ids.contains(&p.id) {
                report.skipped_running.push(p.name.clone());
                report.details.push(ProfileUpdateSummary {
                    profile_id: p.id.clone(),
                    profile_name: p.name.clone(),
                    updated_mods: Vec::new(),
                    failed_mods: Vec::new(),
                    skipped_running: true,
                });
            } else {
                stopped_profiles.push(p);
            }
        }

        if stopped_profiles.is_empty() {
            return Ok(report);
        }

        let kinds = if opts.kinds.is_empty() {
            vec![ContentKind::Mod]
        } else {
            opts.kinds.clone()
        };

        // 1. Pre-fetch enabled GitHub repo releases once per run
        on_progress(FleetUpdateProgress {
            stage: "github".to_string(),
            current: 0,
            total: stopped_profiles.len(),
            detail: "Fetching enabled GitHub release metadata...".to_string(),
        });
        let enabled_gh = self.enabled_github_repo_specs(&opts.disabled_github_repos);
        let gh_cache = self.prefetch_github_releases(&enabled_gh).await;

        // 2. Scan each stopped profile for pending updates
        let mut pending_by_profile: Vec<(&Profile, Vec<ContentUpdateInfo>)> =
            Vec::with_capacity(stopped_profiles.len());
        let total_scan = stopped_profiles.len();
        for (idx, prof) in stopped_profiles.iter().enumerate() {
            on_progress(FleetUpdateProgress {
                stage: "scan".to_string(),
                current: idx,
                total: total_scan,
                detail: format!("Checking {} ({}/{total_scan})...", prof.name, idx + 1),
            });
            let mut updates_for_prof = Vec::new();
            for &kind in &kinds {
                if let Ok(found) = self
                    .identify_and_check_updates_with_options(
                        paths,
                        &prof.id,
                        kind,
                        &prof.mc_version,
                        &prof.mod_loader,
                        &opts.disabled_github_repos,
                        Some(&gh_cache),
                    )
                    .await
                {
                    updates_for_prof.extend(found);
                }
            }
            pending_by_profile.push((prof, updates_for_prof));
        }

        // 3. Collect unique artifacts to download
        let mut unique_versions: Vec<(ArtifactCacheKey, CatalogVersion)> = Vec::new();
        let mut seen_keys: HashSet<ArtifactCacheKey> = HashSet::new();
        for (_, updates) in &pending_by_profile {
            for u in updates {
                if let Some(key) = artifact_key_for_version(&u.latest_version)
                    && seen_keys.insert(key.clone())
                {
                    unique_versions.push((key, u.latest_version.clone()));
                }
            }
        }

        let total_dl = unique_versions.len();
        let mut downloaded_cache: HashMap<ArtifactCacheKey, Result<CachedArtifact>> =
            HashMap::with_capacity(total_dl);
        for (idx, (key, ver)) in unique_versions.into_iter().enumerate() {
            on_progress(FleetUpdateProgress {
                stage: "download".to_string(),
                current: idx,
                total: total_dl.max(1),
                detail: format!("Downloading {} ({}/{total_dl})...", key.filename, idx + 1),
            });
            let res = self.download_version_primary_bytes(&ver, |_| {}).await.map(
                |(file, download_url, bytes)| {
                    let sha1 = fs_util::sha1_hex(&bytes);
                    let murmur2 = compute_murmur2_fingerprint(&bytes);
                    CachedArtifact {
                        filename: file.filename,
                        bytes,
                        sha1,
                        murmur2,
                        download_url,
                    }
                },
            );
            if res.is_ok() {
                report.downloaded_unique_files += 1;
            }
            downloaded_cache.insert(key, res);
        }

        // 4. Apply cached downloads across stopped profiles
        let total_apply = pending_by_profile.len();
        for (idx, (prof, updates)) in pending_by_profile.into_iter().enumerate() {
            if updates.is_empty() {
                report.up_to_date_profiles += 1;
                report.details.push(ProfileUpdateSummary {
                    profile_id: prof.id.clone(),
                    profile_name: prof.name.clone(),
                    updated_mods: Vec::new(),
                    failed_mods: Vec::new(),
                    skipped_running: false,
                });
                continue;
            }

            on_progress(FleetUpdateProgress {
                stage: "install".to_string(),
                current: idx,
                total: total_apply,
                detail: format!("Updating {} ({}/{total_apply})...", prof.name, idx + 1),
            });

            let mut updated_mods = Vec::new();
            let mut failed_mods = Vec::new();
            for u in updates {
                let Some(key) = artifact_key_for_version(&u.latest_version) else {
                    failed_mods.push((
                        u.filename.clone(),
                        "Latest release had no downloadable primary file".to_string(),
                    ));
                    continue;
                };
                match downloaded_cache.get(&key) {
                    Some(Ok(art)) => {
                        let was_disabled = u.filename.ends_with(".disabled");
                        let dir = u.kind.dir_for_profile(paths, &prof.id);
                        match install_bytes_to_profile(
                            paths,
                            &prof.id,
                            u.kind,
                            &u.latest_version,
                            &art.filename,
                            &art.bytes,
                            &art.sha1,
                            art.murmur2,
                            Some(&art.download_url),
                        ) {
                            Ok(()) => {
                                remove_old_file_variants(&dir, &u.filename, &art.filename);
                                let final_name = if was_disabled {
                                    let _ = toggle_installed_content(
                                        paths,
                                        &prof.id,
                                        u.kind,
                                        &art.filename,
                                    );
                                    format!("{}.disabled", art.filename)
                                } else {
                                    art.filename.clone()
                                };
                                updated_mods.push(final_name);
                            }
                            Err(e) => failed_mods.push((u.filename.clone(), e.to_string())),
                        }
                    }
                    Some(Err(e)) => failed_mods.push((u.filename.clone(), e.to_string())),
                    None => failed_mods.push((
                        u.filename.clone(),
                        "Internal error: missing cached download".to_string(),
                    )),
                }
            }

            if !updated_mods.is_empty() {
                report.updated_profiles += 1;
                report.total_mods_updated += updated_mods.len();
            } else if failed_mods.is_empty() {
                report.up_to_date_profiles += 1;
            }
            report.details.push(ProfileUpdateSummary {
                profile_id: prof.id.clone(),
                profile_name: prof.name.clone(),
                updated_mods,
                failed_mods,
                skipped_running: false,
            });
        }

        Ok(report)
    }

    async fn prefetch_github_releases(&self, specs: &[String]) -> HashMap<String, Vec<GhRelease>> {
        let sem = Arc::new(Semaphore::new(6));
        let futs = specs.iter().map(|spec| {
            let spec = spec.clone();
            let sem = Arc::clone(&sem);
            async move {
                let (owner, repo) = parse_repo_spec(&spec)?;
                let _permit = sem.acquire().await.ok()?;
                let releases = self.github.list_releases(&owner, &repo, 15).await.ok()?;
                Some((spec.to_ascii_lowercase(), releases))
            }
        });
        futures_util::future::join_all(futs)
            .await
            .into_iter()
            .flatten()
            .collect()
    }
}

fn artifact_key_for_version(ver: &CatalogVersion) -> Option<ArtifactCacheKey> {
    let file = ver
        .files
        .iter()
        .find(|f| f.primary)
        .or_else(|| ver.files.first())?;
    Some(ArtifactCacheKey {
        source: ver.source,
        version_id: ver.id.clone(),
        filename: file.filename.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{GhAsset, GhRelease};
    use crate::profile::{ModLoader, ProfileKind};

    #[tokio::test]
    async fn fleet_auto_update_skips_running_and_matches_untracked_gh_jars() {
        let dir = std::env::temp_dir().join(format!("mub-fleet-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&dir);
        paths.ensure_dirs().unwrap();

        let bot_running = Profile::new(
            "RunningBot",
            ProfileKind::Bot,
            "1.21.4",
            ModLoader::Fabric {
                loader_version: "0.16.10".into(),
            },
        );
        let bot_stopped = Profile::new(
            "StoppedBot",
            ProfileKind::Bot,
            "1.21.4",
            ModLoader::Fabric {
                loader_version: "0.16.10".into(),
            },
        );
        std::fs::create_dir_all(paths.mods_dir(&bot_running.id)).unwrap();
        std::fs::create_dir_all(paths.mods_dir(&bot_stopped.id)).unwrap();
        std::fs::write(
            paths.mods_dir(&bot_stopped.id).join("manhattan-0.1.0.jar"),
            b"old-jar",
        )
        .unwrap();

        let client = CatalogClient::new(None);
        let mut cache = HashMap::new();
        cache.insert(
            "germancgartist/manhattan".to_string(),
            vec![GhRelease {
                id: 1,
                tag_name: "v0.2.0".into(),
                name: Some("Manhattan v0.2.0".into()),
                body: None,
                html_url: "https://github.com/GermanCGArtist/manhattan/releases/tag/v0.2.0".into(),
                published_at: None,
                prerelease: false,
                draft: false,
                assets: vec![GhAsset {
                    id: 10,
                    name: "manhattan-0.2.0-mc1.21.4-fabric.jar".into(),
                    url: String::new(),
                    browser_download_url: "https://example.invalid/manhattan-0.2.0.jar".into(),
                    size: 100,
                    download_count: 5,
                }],
            }],
        );

        let updates = client
            .identify_and_check_updates_with_options(
                &paths,
                &bot_stopped.id,
                ContentKind::Mod,
                &bot_stopped.mc_version,
                &bot_stopped.mod_loader,
                &[],
                Some(&cache),
            )
            .await
            .unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].source, ContentSource::GitHub);
        assert_eq!(updates[0].latest_version.version_number, "v0.2.0");

        // Disabled GitHub repo must be skipped
        let updates_disabled = client
            .identify_and_check_updates_with_options(
                &paths,
                &bot_stopped.id,
                ContentKind::Mod,
                &bot_stopped.mc_version,
                &bot_stopped.mod_loader,
                &["GermanCGArtist/manhattan".to_string()],
                Some(&cache),
            )
            .await
            .unwrap();
        assert!(updates_disabled.is_empty());

        // Running profile is skipped cleanly
        let mut running_ids = HashSet::new();
        running_ids.insert(bot_running.id.clone());
        let opts = FleetUpdateOptions {
            target_profile_ids: vec![bot_running.id.clone()],
            running_profile_ids: running_ids,
            kinds: vec![ContentKind::Mod],
            disabled_github_repos: Vec::new(),
        };
        let report = client
            .auto_update_fleet(&paths, &[bot_running, bot_stopped], &opts, |_| {})
            .await
            .unwrap();
        assert_eq!(report.skipped_running, vec!["RunningBot".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
