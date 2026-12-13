use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::curseforge::{CfFile, CfMod};
use crate::error::{MubError, Result};
use crate::github::{
    DEFAULT_GITHUB_OWNER, FEATURED_GITHUB_REPOS, GhRelease, GhRepo, GitHubClient,
    classify_minecraft_mod_repo, extract_mc_versions_and_loaders, is_relevant_asset,
    parse_repo_spec,
};
use crate::modrinth::{ModrinthEnvironment, ModrinthVersion};
use crate::profile::ModLoader;

use super::CatalogClient;
use super::types::{
    CatalogDependency, CatalogDetail, CatalogFile, CatalogGalleryItem, CatalogHit,
    CatalogSearchResponse, CatalogSort, CatalogVersion, ContentKind, ContentSource, SourceFilter,
};

const GITHUB_RELEASE_CONCURRENCY: usize = 6;

impl CatalogClient {
    #[allow(clippy::too_many_arguments)]
    pub async fn search(
        &self,
        source_filter: SourceFilter,
        kind: ContentKind,
        query: &str,
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
        categories: &[String],
        sort: CatalogSort,
        offset: u32,
        limit: u32,
    ) -> Result<CatalogSearchResponse> {
        let effective_loader = match kind {
            ContentKind::Mod | ContentKind::Modpack => loader,
            _ => None,
        };

        match source_filter {
            SourceFilter::Modrinth => {
                let resp = self
                    .modrinth
                    .search_projects_advanced(
                        kind.modrinth_project_type(),
                        query,
                        mc_version,
                        effective_loader,
                        categories,
                        ModrinthEnvironment::Any,
                        sort.to_modrinth(),
                        offset,
                        limit,
                    )
                    .await?;
                let hits = resp
                    .hits
                    .into_iter()
                    .map(|h| modrinth_hit_to_catalog(h, kind))
                    .collect();
                Ok(CatalogSearchResponse {
                    hits,
                    total_hits: resp.total_hits,
                    offset: resp.offset,
                    limit: resp.limit,
                })
            }
            SourceFilter::CurseForge => {
                let cf = self.curseforge.as_ref().ok_or_else(|| {
                    MubError::CurseForgeAuth("CurseForge API key is not configured".into())
                })?;
                let loader_id = match kind {
                    ContentKind::Mod => effective_loader.and_then(|l| l.curseforge_loader_id()),
                    _ => None,
                };
                let resp = cf
                    .search_mods(
                        kind.curseforge_class_id(),
                        query,
                        mc_version,
                        loader_id,
                        sort.to_curseforge_field(),
                        offset,
                        limit,
                    )
                    .await?;
                let hits = resp
                    .data
                    .into_iter()
                    .map(|m| cf_mod_to_catalog_hit(m, kind))
                    .collect();
                Ok(CatalogSearchResponse {
                    hits,
                    total_hits: resp.pagination.total_count,
                    offset: resp.pagination.index,
                    limit: resp.pagination.page_size,
                })
            }
            SourceFilter::GitHub => self.search_github(kind, query, offset, limit).await,
            SourceFilter::All => {
                let gh_fut = async {
                    if query.trim().is_empty() {
                        Vec::new()
                    } else {
                        self.search_github_matching_query(kind, query).await
                    }
                };

                let Some(cf) = &self.curseforge else {
                    let mr_fut = self.modrinth.search_projects_advanced(
                        kind.modrinth_project_type(),
                        query,
                        mc_version,
                        effective_loader,
                        categories,
                        ModrinthEnvironment::Any,
                        sort.to_modrinth(),
                        offset,
                        limit,
                    );
                    let (mr_res, gh_hits) = tokio::join!(mr_fut, gh_fut);
                    let resp = mr_res?;
                    let mut hits: Vec<CatalogHit> = if offset == 0 { gh_hits } else { Vec::new() };
                    let extra = hits.len() as u64;
                    hits.extend(
                        resp.hits
                            .into_iter()
                            .map(|h| modrinth_hit_to_catalog(h, kind)),
                    );
                    return Ok(CatalogSearchResponse {
                        hits,
                        total_hits: resp.total_hits.saturating_add(extra),
                        offset: resp.offset,
                        limit: resp.limit,
                    });
                };

                let loader_id = match kind {
                    ContentKind::Mod => effective_loader.and_then(|l| l.curseforge_loader_id()),
                    _ => None,
                };

                let mr_fut = self.modrinth.search_projects_advanced(
                    kind.modrinth_project_type(),
                    query,
                    mc_version,
                    effective_loader,
                    categories,
                    ModrinthEnvironment::Any,
                    sort.to_modrinth(),
                    offset,
                    limit,
                );
                let cf_fut = cf.search_mods(
                    kind.curseforge_class_id(),
                    query,
                    mc_version,
                    loader_id,
                    sort.to_curseforge_field(),
                    offset,
                    limit,
                );

                let (mr_res, cf_res, gh_hits) = tokio::join!(mr_fut, cf_fut, gh_fut);

                let (mr_hits, mr_total) = match mr_res {
                    Ok(r) => (
                        r.hits
                            .into_iter()
                            .map(|h| modrinth_hit_to_catalog(h, kind))
                            .collect::<Vec<_>>(),
                        r.total_hits,
                    ),
                    Err(e) => {
                        tracing::warn!("Modrinth search failed during unified search: {e}");
                        (Vec::new(), 0)
                    }
                };

                let (cf_hits, cf_total) = match cf_res {
                    Ok(r) => (
                        r.data
                            .into_iter()
                            .map(|m| cf_mod_to_catalog_hit(m, kind))
                            .collect::<Vec<_>>(),
                        r.pagination.total_count,
                    ),
                    Err(e) => {
                        tracing::warn!("CurseForge search failed during unified search: {e}");
                        if mr_hits.is_empty() && gh_hits.is_empty() {
                            return Err(e);
                        }
                        (Vec::new(), 0)
                    }
                };

                let mut merged = if offset == 0 { gh_hits } else { Vec::new() };
                let extra = merged.len() as u64;
                merged.extend(merge_catalog_hits(mr_hits, cf_hits, sort));
                Ok(CatalogSearchResponse {
                    hits: merged,
                    total_hits: mr_total.saturating_add(cf_total).saturating_add(extra),
                    offset,
                    limit,
                })
            }
        }
    }

    pub async fn get_detail(&self, hit: &CatalogHit) -> Result<CatalogDetail> {
        match (&hit.modrinth_id, hit.curseforge_id, &hit.github_repo) {
            (Some(mr_id), Some(cf_id), _) => {
                let mut detail = self
                    .get_detail_by_id(ContentSource::Modrinth, mr_id, hit.kind)
                    .await?;
                detail.curseforge_id = Some(cf_id);
                if !detail.sources.contains(&ContentSource::CurseForge) {
                    detail.sources.push(ContentSource::CurseForge);
                }
                Ok(detail)
            }
            (Some(mr_id), None, _) => {
                self.get_detail_by_id(ContentSource::Modrinth, mr_id, hit.kind)
                    .await
            }
            (None, Some(cf_id), _) => {
                self.get_detail_by_id(ContentSource::CurseForge, &cf_id.to_string(), hit.kind)
                    .await
            }
            (None, None, Some(gh_repo)) => {
                self.get_detail_by_id(ContentSource::GitHub, gh_repo, hit.kind)
                    .await
            }
            (None, None, None) => Err(MubError::Download(
                "CatalogHit has no Modrinth, CurseForge, or GitHub ID".into(),
            )),
        }
    }

    pub async fn get_detail_by_id(
        &self,
        source: ContentSource,
        id: &str,
        kind: ContentKind,
    ) -> Result<CatalogDetail> {
        match source {
            ContentSource::Modrinth => {
                let proj = self.modrinth.get_project(id).await?;
                let slug = proj.slug.clone();
                let website_url = Some(modrinth_website_url(kind, &slug));
                Ok(CatalogDetail {
                    modrinth_id: Some(proj.id),
                    curseforge_id: None,
                    github_repo: None,
                    sources: vec![ContentSource::Modrinth],
                    kind,
                    title: proj.title,
                    slug,
                    author: String::new(),
                    description: proj.description,
                    body: proj.body,
                    downloads: proj.downloads,
                    follows: proj.followers,
                    icon_url: proj.icon_url,
                    categories: proj.categories,
                    gallery: proj
                        .gallery
                        .into_iter()
                        .map(|g| CatalogGalleryItem {
                            url: g.url,
                            title: g.title,
                            description: g.description,
                        })
                        .collect(),
                    source_url: proj.source_url,
                    wiki_url: proj.wiki_url,
                    issues_url: proj.issues_url,
                    discord_url: proj.discord_url,
                    website_url,
                    license: proj.license.map(|l| l.name.unwrap_or(l.id)),
                })
            }
            ContentSource::CurseForge => {
                let cf = self.curseforge.as_ref().ok_or_else(|| {
                    MubError::CurseForgeAuth("CurseForge API key is not configured".into())
                })?;
                let mod_id: u64 = id
                    .parse()
                    .map_err(|_| MubError::Download(format!("Invalid CurseForge mod ID '{id}'")))?;
                let (mod_res, desc_res) =
                    tokio::join!(cf.get_mod(mod_id), cf.get_mod_description(mod_id));
                let m = mod_res?;
                let body = desc_res.unwrap_or_default();
                let author = m
                    .authors
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let links = m.links.as_ref();
                Ok(CatalogDetail {
                    modrinth_id: None,
                    curseforge_id: Some(m.id),
                    github_repo: None,
                    sources: vec![ContentSource::CurseForge],
                    kind,
                    title: m.name,
                    slug: m.slug,
                    author,
                    description: m.summary,
                    body,
                    downloads: m.download_count,
                    follows: m.thumbs_up_count,
                    icon_url: m.logo.and_then(|l| l.thumbnail_url.or(l.url)),
                    categories: m.categories.into_iter().map(|c| c.name).collect(),
                    gallery: m
                        .screenshots
                        .into_iter()
                        .filter_map(|s| {
                            s.url.or(s.thumbnail_url).map(|url| CatalogGalleryItem {
                                url,
                                title: s.title,
                                description: s.description,
                            })
                        })
                        .collect(),
                    source_url: links.and_then(|l| l.source_url.clone()),
                    wiki_url: links.and_then(|l| l.wiki_url.clone()),
                    issues_url: links.and_then(|l| l.issues_url.clone()),
                    discord_url: None,
                    website_url: links
                        .and_then(|l| l.website_url.clone())
                        .or_else(|| Some(format!("https://www.curseforge.com/projects/{mod_id}"))),
                    license: None,
                })
            }
            ContentSource::GitHub => {
                let (owner, repo) = parse_repo_spec(id).ok_or_else(|| {
                    MubError::Download(format!(
                        "Invalid GitHub repository '{id}' (expected owner/repo)"
                    ))
                })?;
                let (repo_res, readme_res) = tokio::join!(
                    self.github.get_repo(&owner, &repo),
                    self.github.get_readme(&owner, &repo)
                );
                let gh = repo_res?;
                let readme = readme_res.ok().flatten();
                let desc = gh.description.clone().unwrap_or_default();
                let body = readme.unwrap_or_else(|| desc.clone());
                let issues_url = Some(format!("{}/issues", gh.html_url));
                Ok(CatalogDetail {
                    modrinth_id: None,
                    curseforge_id: None,
                    github_repo: Some(gh.full_name.clone()),
                    sources: vec![ContentSource::GitHub],
                    kind,
                    title: gh.name,
                    slug: gh.full_name,
                    author: gh.owner.login,
                    description: desc,
                    body,
                    downloads: 0,
                    follows: gh.stargazers_count,
                    icon_url: gh.owner.avatar_url,
                    categories: gh.topics,
                    gallery: Vec::new(),
                    source_url: Some(gh.html_url.clone()),
                    wiki_url: None,
                    issues_url,
                    discord_url: None,
                    website_url: Some(gh.html_url),
                    license: gh.license.and_then(|l| l.name.or(l.spdx_id)),
                })
            }
        }
    }

    pub async fn list_versions(
        &self,
        source: ContentSource,
        project_id: &str,
        kind: ContentKind,
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
    ) -> Result<Vec<CatalogVersion>> {
        match source {
            ContentSource::Modrinth => {
                let effective_loader = match kind {
                    ContentKind::Mod | ContentKind::Modpack => loader,
                    _ => None,
                };
                let versions = self
                    .modrinth
                    .list_project_versions(project_id, mc_version, effective_loader)
                    .await?;
                Ok(versions
                    .into_iter()
                    .map(modrinth_version_to_catalog)
                    .collect())
            }
            ContentSource::CurseForge => {
                let cf = self.curseforge.as_ref().ok_or_else(|| {
                    MubError::CurseForgeAuth("CurseForge API key is not configured".into())
                })?;
                let mod_id: u64 = project_id.parse().map_err(|_| {
                    MubError::Download(format!("Invalid CurseForge mod ID '{project_id}'"))
                })?;
                let loader_id = match kind {
                    ContentKind::Mod => loader.and_then(|l| l.curseforge_loader_id()),
                    _ => None,
                };
                let files = cf
                    .get_mod_files(mod_id, mc_version, loader_id, 0, 50)
                    .await?;
                Ok(files
                    .into_iter()
                    .map(|f| cf_file_to_catalog_version(f, None))
                    .collect())
            }
            ContentSource::GitHub => {
                let (owner, repo) = parse_repo_spec(project_id).ok_or_else(|| {
                    MubError::Download(format!(
                        "Invalid GitHub repository '{project_id}' (expected owner/repo)"
                    ))
                })?;
                let full_name = format!("{owner}/{repo}");
                let releases = self.github.list_releases(&owner, &repo, 30).await?;
                let all_versions: Vec<CatalogVersion> = releases
                    .into_iter()
                    .filter_map(|rel| {
                        gh_release_to_catalog_version(
                            &self.github,
                            &full_name,
                            rel,
                            kind,
                            mc_version,
                            loader,
                        )
                    })
                    .collect();

                Ok(filter_versions_compat(
                    all_versions,
                    kind,
                    mc_version,
                    loader,
                ))
            }
        }
    }

    /// Unified project & latest-compatible-version resolution shared by CLI and MCP.
    /// Supports Modrinth slugs/IDs, CurseForge numeric IDs or slugs, GitHub `owner/repo` specs,
    /// and Modrinth -> CurseForge fallback when `source_filter == SourceFilter::All`.
    pub async fn resolve_install_version(
        &self,
        source_filter: SourceFilter,
        project: &str,
        kind: ContentKind,
        mc_version: Option<&str>,
        loader: Option<&ModLoader>,
        explicit_version: Option<&str>,
    ) -> Result<(ContentSource, CatalogVersion)> {
        if let Some(ver_id) = explicit_version {
            let source = match source_filter {
                SourceFilter::CurseForge => ContentSource::CurseForge,
                SourceFilter::GitHub => ContentSource::GitHub,
                SourceFilter::Modrinth | SourceFilter::All => ContentSource::Modrinth,
            };
            let list = self
                .list_versions(source, project, kind, mc_version, loader)
                .await?;
            let found = list
                .into_iter()
                .find(|v| v.id == ver_id || v.version_number == ver_id)
                .ok_or_else(|| {
                    MubError::Download(format!(
                        "Version '{ver_id}' not found for '{project}' on {source}"
                    ))
                })?;
            return Ok((source, found));
        }

        match source_filter {
            SourceFilter::GitHub => {
                let vers = self
                    .list_versions(ContentSource::GitHub, project, kind, mc_version, loader)
                    .await?;
                let ver = vers.into_iter().next().ok_or_else(|| {
                    MubError::Download(format!("No GitHub release found for '{project}'"))
                })?;
                Ok((ContentSource::GitHub, ver))
            }
            SourceFilter::Modrinth => {
                let vers = self
                    .list_versions(ContentSource::Modrinth, project, kind, mc_version, loader)
                    .await?;
                let ver = vers.into_iter().next().ok_or_else(|| {
                    MubError::Download(format!("No compatible Modrinth version for '{project}'"))
                })?;
                Ok((ContentSource::Modrinth, ver))
            }
            SourceFilter::CurseForge => {
                let cf_id = self.resolve_curseforge_project_id(project, kind).await?;
                let vers = self
                    .list_versions(ContentSource::CurseForge, &cf_id, kind, mc_version, loader)
                    .await?;
                let ver = vers.into_iter().next().ok_or_else(|| {
                    MubError::Download(format!(
                        "No compatible CurseForge file for '{project}' (id {cf_id})"
                    ))
                })?;
                Ok((ContentSource::CurseForge, ver))
            }
            SourceFilter::All => {
                if parse_repo_spec(project).is_some()
                    && project.contains('/')
                    && let Ok(vers) = self
                        .list_versions(ContentSource::GitHub, project, kind, mc_version, loader)
                        .await
                    && let Some(ver) = vers.into_iter().next()
                {
                    return Ok((ContentSource::GitHub, ver));
                }

                if let Ok(vers) = self
                    .list_versions(ContentSource::Modrinth, project, kind, mc_version, loader)
                    .await
                    && let Some(ver) = vers.into_iter().next()
                {
                    return Ok((ContentSource::Modrinth, ver));
                }

                if self.has_curseforge()
                    && let Ok(cf_id) = self.resolve_curseforge_project_id(project, kind).await
                    && let Ok(vers) = self
                        .list_versions(ContentSource::CurseForge, &cf_id, kind, mc_version, loader)
                        .await
                    && let Some(ver) = vers.into_iter().next()
                {
                    return Ok((ContentSource::CurseForge, ver));
                }

                Err(MubError::Download(format!(
                    "No compatible version found for '{project}' across configured sources"
                )))
            }
        }
    }

    async fn resolve_curseforge_project_id(
        &self,
        query: &str,
        kind: ContentKind,
    ) -> Result<String> {
        if query.trim().chars().all(|c| c.is_ascii_digit()) && !query.trim().is_empty() {
            return Ok(query.trim().to_string());
        }
        let resp = self
            .search(
                SourceFilter::CurseForge,
                kind,
                query,
                None,
                None,
                &[],
                CatalogSort::Relevance,
                0,
                5,
            )
            .await?;
        let hit = resp
            .hits
            .iter()
            .find(|h| h.slug.eq_ignore_ascii_case(query))
            .or_else(|| resp.hits.first())
            .and_then(|h| h.curseforge_id)
            .ok_or_else(|| {
                MubError::Download(format!("No CurseForge project found matching '{query}'"))
            })?;
        Ok(hit.to_string())
    }

    async fn search_github(
        &self,
        kind: ContentKind,
        query: &str,
        offset: u32,
        limit: u32,
    ) -> Result<CatalogSearchResponse> {
        let q_trim = query.trim();
        let q_lower = q_trim.to_ascii_lowercase();

        let mut seen: HashSet<String> = HashSet::new();
        let mut ordered_specs: Vec<(String, String)> = Vec::new();

        if let Some((owner, repo)) = parse_repo_spec(q_trim) {
            let key = format!("{owner}/{repo}").to_ascii_lowercase();
            if seen.insert(key) {
                ordered_specs.push((owner, repo));
            }
        }

        for &spec in FEATURED_GITHUB_REPOS {
            if let Some((owner, repo)) = spec.split_once('/') {
                let key = spec.to_ascii_lowercase();
                if seen.insert(key) {
                    ordered_specs.push((owner.to_string(), repo.to_string()));
                }
            }
        }

        for spec in self.github.custom_repos() {
            if let Some((owner, repo)) = parse_repo_spec(spec) {
                let key = format!("{owner}/{repo}").to_ascii_lowercase();
                if seen.insert(key) {
                    ordered_specs.push((owner, repo));
                }
            }
        }

        let repo_futs = ordered_specs
            .iter()
            .map(|(owner, repo)| self.github.get_repo(owner, repo));
        let owner_repos_fut = self.github.list_owner_repos(DEFAULT_GITHUB_OWNER, 50);

        let (direct_results, owner_repos_res) =
            tokio::join!(futures_util::future::join_all(repo_futs), owner_repos_fut);

        let mut repos: Vec<GhRepo> = Vec::new();
        let mut added_full: HashSet<String> = HashSet::new();
        let mut last_err: Option<MubError> = None;

        for res in direct_results {
            match res {
                Ok(r) => {
                    let key = r.full_name.to_ascii_lowercase();
                    if added_full.insert(key) {
                        repos.push(r);
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }

        match owner_repos_res {
            Ok(list) => {
                for r in list {
                    if r.name.eq_ignore_ascii_case("modsundbots") {
                        continue;
                    }
                    let key = r.full_name.to_ascii_lowercase();
                    if added_full.insert(key) {
                        repos.push(r);
                    }
                }
            }
            Err(e) => {
                if repos.is_empty() {
                    return Err(last_err.unwrap_or(e));
                }
            }
        }

        if repos.is_empty()
            && let Some(err) = last_err
        {
            return Err(err);
        }

        let direct_spec_lower =
            parse_repo_spec(q_trim).map(|(o, r)| format!("{o}/{r}").to_ascii_lowercase());

        let filtered_repos: Vec<GhRepo> = repos
            .into_iter()
            .filter(|r| {
                if q_lower.is_empty() {
                    return true;
                }
                if direct_spec_lower
                    .as_deref()
                    .is_some_and(|ds| r.full_name.eq_ignore_ascii_case(ds))
                {
                    return true;
                }
                let desc_match = r
                    .description
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(&q_lower));
                let topic_match = r
                    .topics
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(&q_lower));
                r.full_name.to_ascii_lowercase().contains(&q_lower)
                    || r.name.to_ascii_lowercase().contains(&q_lower)
                    || desc_match
                    || topic_match
            })
            .collect();

        let sem = Arc::new(Semaphore::new(GITHUB_RELEASE_CONCURRENCY));
        let release_futs = filtered_repos.iter().map(|r| {
            let owner = r.owner.login.clone();
            let name = r.name.clone();
            let skip = r.archived
                && !FEATURED_GITHUB_REPOS
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(&r.full_name));
            let sem = Arc::clone(&sem);
            async move {
                if skip {
                    return None;
                }
                let _permit = sem.acquire().await.ok()?;
                self.github
                    .list_releases(&owner, &name, 1)
                    .await
                    .ok()
                    .and_then(|mut list| {
                        if list.is_empty() {
                            None
                        } else {
                            Some(list.remove(0))
                        }
                    })
            }
        });
        let latest_releases = futures_util::future::join_all(release_futs).await;

        let mut hits: Vec<CatalogHit> = filtered_repos
            .into_iter()
            .zip(latest_releases)
            .map(|(r, latest_rel)| gh_repo_to_catalog_hit(r, latest_rel.as_ref(), kind))
            .collect();

        hits.sort_by_key(|h| {
            let repo_name = h.github_repo.as_deref().unwrap_or(&h.slug);
            let featured_rank = FEATURED_GITHUB_REPOS
                .iter()
                .position(|f| f.eq_ignore_ascii_case(repo_name))
                .unwrap_or(usize::MAX);
            let is_mod = h.is_minecraft_mod.unwrap_or(false);
            (
                featured_rank == usize::MAX,
                featured_rank,
                !is_mod,
                !h.has_release_asset,
                h.is_archived,
                h.title.to_ascii_lowercase(),
            )
        });

        let total_hits = hits.len() as u64;
        let start = (offset as usize).min(hits.len());
        let end = start.saturating_add(limit as usize).min(hits.len());
        hits = hits.drain(start..end).collect();

        Ok(CatalogSearchResponse {
            hits,
            total_hits,
            offset,
            limit,
        })
    }

    async fn search_github_matching_query(
        &self,
        kind: ContentKind,
        query: &str,
    ) -> Vec<CatalogHit> {
        let q_trim = query.trim();
        let q_lower = q_trim.to_ascii_lowercase();
        if q_lower.is_empty() {
            return Vec::new();
        }

        let mut specs: Vec<(String, String)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        if let Some((owner, repo)) = parse_repo_spec(q_trim) {
            let key = format!("{owner}/{repo}").to_ascii_lowercase();
            if seen.insert(key) {
                specs.push((owner, repo));
            }
        }

        for spec in FEATURED_GITHUB_REPOS
            .iter()
            .copied()
            .chain(self.github.custom_repos().iter().map(String::as_str))
        {
            if let Some((owner, repo)) = parse_repo_spec(spec)
                && (repo.to_ascii_lowercase().contains(&q_lower)
                    || spec.to_ascii_lowercase().contains(&q_lower))
            {
                let key = format!("{owner}/{repo}").to_ascii_lowercase();
                if seen.insert(key) {
                    specs.push((owner, repo));
                }
            }
        }

        if specs.is_empty() {
            return Vec::new();
        }

        let sem = Arc::new(Semaphore::new(GITHUB_RELEASE_CONCURRENCY));
        let futs = specs
            .iter()
            .map(|(owner, repo)| self.github.get_repo(owner, repo));
        let repos: Vec<GhRepo> = futures_util::future::join_all(futs)
            .await
            .into_iter()
            .filter_map(|res| res.ok())
            .collect();
        let rel_futs = repos.iter().map(|r| {
            let owner = r.owner.login.clone();
            let name = r.name.clone();
            let sem = Arc::clone(&sem);
            async move {
                let _permit = sem.acquire().await.ok()?;
                self.github
                    .list_releases(&owner, &name, 1)
                    .await
                    .ok()
                    .and_then(|mut list| {
                        if list.is_empty() {
                            None
                        } else {
                            Some(list.remove(0))
                        }
                    })
            }
        });
        let rels = futures_util::future::join_all(rel_futs).await;
        repos
            .into_iter()
            .zip(rels)
            .map(|(r, rel)| gh_repo_to_catalog_hit(r, rel.as_ref(), kind))
            .collect()
    }
}

pub(crate) fn filter_versions_compat(
    all_versions: Vec<CatalogVersion>,
    kind: ContentKind,
    mc_version: Option<&str>,
    loader: Option<&ModLoader>,
) -> Vec<CatalogVersion> {
    let loader_slug = match kind {
        ContentKind::Mod | ContentKind::Modpack => loader.and_then(|l| l.slug()),
        _ => None,
    };
    let filtered: Vec<CatalogVersion> = all_versions
        .iter()
        .filter(|v| {
            let mc_ok = match mc_version {
                Some(mc) if !v.game_versions.is_empty() => {
                    v.game_versions.iter().any(|gv| gv == mc)
                }
                _ => true,
            };
            let loader_ok = match loader_slug {
                Some(ls) if !v.loaders.is_empty() => {
                    v.loaders.iter().any(|l| l.eq_ignore_ascii_case(ls))
                }
                _ => true,
            };
            mc_ok && loader_ok
        })
        .cloned()
        .collect();

    if filtered.is_empty() {
        all_versions
    } else {
        filtered
    }
}

pub(crate) fn modrinth_website_url(kind: ContentKind, slug: &str) -> String {
    let seg = match kind {
        ContentKind::Mod => "mod",
        ContentKind::Modpack => "modpack",
        ContentKind::ResourcePack => "resourcepack",
        ContentKind::Shader => "shader",
        ContentKind::DataPack => "datapack",
    };
    format!("https://modrinth.com/{seg}/{slug}")
}

pub(crate) fn modrinth_hit_to_catalog(
    hit: crate::modrinth::ModrinthHit,
    kind: ContentKind,
) -> CatalogHit {
    let slug = hit.slug.clone();
    CatalogHit {
        modrinth_id: Some(hit.project_id),
        curseforge_id: None,
        github_repo: None,
        sources: vec![ContentSource::Modrinth],
        kind,
        title: hit.title,
        slug: slug.clone(),
        author: hit.author,
        description: hit.description,
        downloads: hit.downloads,
        follows: hit.follows,
        icon_url: hit.icon_url,
        categories: hit.categories,
        website_url: Some(modrinth_website_url(kind, &slug)),
        is_minecraft_mod: None,
        latest_version: None,
        repo_language: None,
        is_archived: false,
        has_release_asset: false,
    }
}

pub(crate) fn cf_mod_to_catalog_hit(m: CfMod, kind: ContentKind) -> CatalogHit {
    let author = m
        .authors
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    CatalogHit {
        modrinth_id: None,
        curseforge_id: Some(m.id),
        github_repo: None,
        sources: vec![ContentSource::CurseForge],
        kind,
        title: m.name,
        slug: m.slug,
        author,
        description: m.summary,
        downloads: m.download_count,
        follows: m.thumbs_up_count,
        icon_url: m.logo.and_then(|l| l.thumbnail_url.or(l.url)),
        categories: m.categories.into_iter().map(|c| c.name).collect(),
        website_url: m
            .links
            .and_then(|l| l.website_url)
            .or_else(|| Some(format!("https://www.curseforge.com/projects/{}", m.id))),
        is_minecraft_mod: None,
        latest_version: None,
        repo_language: None,
        is_archived: false,
        has_release_asset: false,
    }
}

pub(crate) fn gh_repo_to_catalog_hit(
    r: GhRepo,
    latest_release: Option<&GhRelease>,
    kind: ContentKind,
) -> CatalogHit {
    let mut categories = r.topics.clone();
    if r.private && !categories.iter().any(|c| c == "private") {
        categories.push("private".to_string());
    }
    let has_release_asset = latest_release
        .is_some_and(|rel| rel.assets.iter().any(|a| is_relevant_asset(&a.name, kind)));
    let is_mc_mod = classify_minecraft_mod_repo(&r, latest_release, kind);
    let latest_version = latest_release.map(|rel| rel.tag_name.clone());
    let downloads: u64 = latest_release
        .map(|rel| {
            rel.assets
                .iter()
                .filter(|a| is_relevant_asset(&a.name, kind))
                .map(|a| a.download_count)
                .sum()
        })
        .unwrap_or(0);
    let description = r.description.unwrap_or_else(|| {
        if is_mc_mod {
            "Minecraft mod on GitHub".to_string()
        } else {
            "Non-Minecraft GitHub repository".to_string()
        }
    });

    CatalogHit {
        modrinth_id: None,
        curseforge_id: None,
        github_repo: Some(r.full_name.clone()),
        sources: vec![ContentSource::GitHub],
        kind,
        title: r.name,
        slug: r.full_name,
        author: r.owner.login,
        description,
        downloads,
        follows: r.stargazers_count,
        icon_url: r.owner.avatar_url,
        categories,
        website_url: Some(r.html_url),
        is_minecraft_mod: Some(is_mc_mod),
        latest_version,
        repo_language: r.language,
        is_archived: r.archived,
        has_release_asset,
    }
}

pub(crate) fn gh_release_to_catalog_version(
    gh: &GitHubClient,
    full_name: &str,
    rel: GhRelease,
    kind: ContentKind,
    mc_version: Option<&str>,
    loader: Option<&ModLoader>,
) -> Option<CatalogVersion> {
    let relevant: Vec<_> = rel
        .assets
        .iter()
        .filter(|a| is_relevant_asset(&a.name, kind))
        .collect();
    if relevant.is_empty() {
        return None;
    }

    let loader_slug = match kind {
        ContentKind::Mod | ContentKind::Modpack => loader.and_then(|l| l.slug()),
        _ => None,
    };

    let best_idx = relevant
        .iter()
        .enumerate()
        .max_by_key(|(_, asset)| {
            let (asset_mcs, asset_loaders) = extract_mc_versions_and_loaders(&asset.name);
            let mut score = 0i32;
            if let Some(mc) = mc_version
                && asset_mcs.iter().any(|m| m == mc)
            {
                score += 2;
            }
            if let Some(ls) = loader_slug
                && asset_loaders.iter().any(|l| l.eq_ignore_ascii_case(ls))
            {
                score += 2;
            }
            score
        })
        .map(|(i, _)| i)
        .unwrap_or(0);

    let mut combined_text = format!(
        "{} {}",
        rel.tag_name,
        rel.name.as_deref().unwrap_or_default()
    );
    for a in &relevant {
        combined_text.push(' ');
        combined_text.push_str(&a.name);
    }
    let (game_versions, loaders) = extract_mc_versions_and_loaders(&combined_text);

    let total_downloads: u64 = relevant.iter().map(|a| a.download_count).sum();
    let files: Vec<CatalogFile> = relevant
        .into_iter()
        .enumerate()
        .map(|(idx, asset)| CatalogFile {
            url: Some(gh.asset_download_url(asset)),
            filename: asset.name.clone(),
            primary: idx == best_idx,
            size: asset.size,
            sha1: None,
            murmur2: None,
        })
        .collect();

    let display_name = rel
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| rel.tag_name.clone());

    Some(CatalogVersion {
        id: rel.tag_name.clone(),
        project_id: full_name.to_string(),
        source: ContentSource::GitHub,
        name: display_name,
        version_number: rel.tag_name,
        version_type: if rel.prerelease {
            "beta".to_string()
        } else {
            "release".to_string()
        },
        date_published: rel.published_at.unwrap_or_default(),
        downloads: total_downloads,
        changelog: rel.body,
        game_versions,
        loaders,
        dependencies: Vec::new(),
        files,
        website_url: Some(rel.html_url),
    })
}

pub(crate) fn modrinth_version_to_catalog(v: ModrinthVersion) -> CatalogVersion {
    CatalogVersion {
        id: v.id,
        project_id: v.project_id,
        source: ContentSource::Modrinth,
        name: v.name,
        version_number: v.version_number,
        version_type: v.version_type,
        date_published: v.date_published,
        downloads: v.downloads,
        changelog: v.changelog,
        game_versions: v.game_versions,
        loaders: v.loaders,
        dependencies: v
            .dependencies
            .into_iter()
            .map(|d| CatalogDependency {
                project_id: d.project_id,
                version_id: d.version_id,
                required: d.dependency_type == "required",
                source: ContentSource::Modrinth,
            })
            .collect(),
        files: v
            .files
            .into_iter()
            .map(|f| CatalogFile {
                url: Some(f.url),
                filename: f.filename,
                primary: f.primary,
                size: f.size,
                sha1: f.hashes.get("sha1").cloned(),
                murmur2: None,
            })
            .collect(),
        website_url: None,
    }
}

pub(crate) fn cf_file_to_catalog_version(
    f: CfFile,
    mod_website_url: Option<&str>,
) -> CatalogVersion {
    let version_type = f.release_type_str().to_string();
    let sha1 = f.sha1_hash().map(ToString::to_string);
    let murmur2 = u32::try_from(f.file_fingerprint).ok();
    let version_number = f.display_name.clone();
    let website_url = Some(match mod_website_url {
        Some(base) => format!("{}/files/{}", base.trim_end_matches('/'), f.id),
        None => format!(
            "https://www.curseforge.com/projects/{}/files/{}",
            f.mod_id, f.id
        ),
    });

    CatalogVersion {
        id: f.id.to_string(),
        project_id: f.mod_id.to_string(),
        source: ContentSource::CurseForge,
        name: f.display_name,
        version_number,
        version_type,
        date_published: f.file_date,
        downloads: f.download_count,
        changelog: None,
        game_versions: f.game_versions.clone(),
        loaders: extract_cf_loaders(&f.game_versions),
        dependencies: f
            .dependencies
            .into_iter()
            .map(|d| CatalogDependency {
                project_id: Some(d.mod_id.to_string()),
                version_id: None,
                required: d.relation_type == 3,
                source: ContentSource::CurseForge,
            })
            .collect(),
        files: vec![CatalogFile {
            url: f.download_url,
            filename: f.file_name,
            primary: true,
            size: f.file_length,
            sha1,
            murmur2,
        }],
        website_url,
    }
}

fn extract_cf_loaders(game_versions: &[String]) -> Vec<String> {
    let known = ["Fabric", "NeoForge", "Forge", "Quilt"];
    game_versions
        .iter()
        .filter(|gv| known.iter().any(|k| gv.eq_ignore_ascii_case(k)))
        .map(|gv| gv.to_lowercase())
        .collect()
}

pub(crate) fn select_latest_cf_file<'a>(
    files: &'a [CfFile],
    mc_version: &str,
    loader_id: Option<u32>,
) -> Option<&'a CfFile> {
    let loader_name = match loader_id {
        Some(1) => Some("forge"),
        Some(4) => Some("fabric"),
        Some(5) => Some("quilt"),
        Some(6) => Some("neoforge"),
        _ => None,
    };

    files
        .iter()
        .filter(|f| {
            let mc_ok = f.game_versions.iter().any(|gv| gv == mc_version);
            let loader_ok = match loader_name {
                Some(ln) => f.game_versions.iter().any(|gv| gv.eq_ignore_ascii_case(ln)),
                None => true,
            };
            mc_ok && loader_ok
        })
        .max_by_key(|f| f.id)
}

pub(crate) fn modrinth_loaders_for_kind(kind: ContentKind, loader: &ModLoader) -> Vec<String> {
    match kind {
        ContentKind::Mod | ContentKind::Modpack => loader
            .slug()
            .map(|s| vec![s.to_string()])
            .unwrap_or_else(|| vec!["minecraft".to_string()]),
        ContentKind::ResourcePack => vec!["minecraft".to_string()],
        ContentKind::Shader => vec![
            "iris".to_string(),
            "optifine".to_string(),
            "canvas".to_string(),
        ],
        ContentKind::DataPack => vec!["datapack".to_string()],
    }
}

fn normalize_title(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn merge_catalog_hits(
    mr_hits: Vec<CatalogHit>,
    cf_hits: Vec<CatalogHit>,
    sort: CatalogSort,
) -> Vec<CatalogHit> {
    let mut merged: Vec<CatalogHit> = mr_hits;
    let mut slug_idx: HashMap<String, usize> = HashMap::new();
    let mut title_idx: HashMap<String, usize> = HashMap::new();

    for (i, hit) in merged.iter().enumerate() {
        slug_idx.insert(hit.slug.to_lowercase(), i);
        let nt = normalize_title(&hit.title);
        if !nt.is_empty() {
            title_idx.insert(nt, i);
        }
    }

    let mut unmatched_cf = Vec::new();
    for cf in cf_hits {
        let cf_slug = cf.slug.to_lowercase();
        let cf_title = normalize_title(&cf.title);
        let existing = slug_idx
            .get(&cf_slug)
            .copied()
            .or_else(|| title_idx.get(&cf_title).copied());

        if let Some(idx) = existing {
            let entry = &mut merged[idx];
            if entry.curseforge_id.is_none() {
                entry.curseforge_id = cf.curseforge_id;
            }
            if !entry.sources.contains(&ContentSource::CurseForge) {
                entry.sources.push(ContentSource::CurseForge);
            }
            entry.downloads = entry.downloads.saturating_add(cf.downloads);
            if entry.icon_url.is_none() {
                entry.icon_url = cf.icon_url;
            }
        } else {
            unmatched_cf.push(cf);
        }
    }

    if sort == CatalogSort::Downloads {
        merged.extend(unmatched_cf);
        merged.sort_by_key(|a| std::cmp::Reverse(a.downloads));
        return merged;
    }

    let mut out = Vec::with_capacity(merged.len() + unmatched_cf.len());
    let mut mr_iter = merged.into_iter();
    let mut cf_iter = unmatched_cf.into_iter();
    loop {
        match (mr_iter.next(), cf_iter.next()) {
            (Some(m), Some(c)) => {
                out.push(m);
                out.push(c);
            }
            (Some(m), None) => {
                out.push(m);
                out.extend(mr_iter);
                break;
            }
            (None, Some(c)) => {
                out.push(c);
                out.extend(cf_iter);
                break;
            }
            (None, None) => break,
        }
    }
    out
}
