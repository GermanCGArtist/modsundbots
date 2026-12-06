use futures_util::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, USER_AGENT};
use serde::{Deserialize, Serialize};

use crate::catalog::ContentKind;
use crate::error::{MubError, Result};

const GITHUB_API_BASE: &str = "https://api.github.com";
const USER_AGENT_VALUE: &str = concat!("ModsUndBots/", env!("CARGO_PKG_VERSION"));

pub const DEFAULT_GITHUB_OWNER: &str = "GermanCGArtist";

/// Priority repositories featured when browsing/searching GitHub mods.
pub const FEATURED_GITHUB_REPOS: &[&str] = &[
    "GermanCGArtist/manhattan",
    "GermanCGArtist/vitruvius",
    "GermanCGArtist/heavymatica",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhOwner {
    pub login: String,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhLicense {
    pub name: Option<String>,
    pub spdx_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhRepo {
    pub id: u64,
    pub name: String,
    pub full_name: String,
    pub owner: GhOwner,
    pub description: Option<String>,
    pub html_url: String,
    #[serde(default)]
    pub stargazers_count: u64,
    #[serde(default)]
    pub topics: Vec<String>,
    pub license: Option<GhLicense>,
    #[serde(default)]
    pub private: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub language: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhRelease {
    pub id: u64,
    pub tag_name: String,
    pub name: Option<String>,
    pub body: Option<String>,
    pub html_url: String,
    pub published_at: Option<String>,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<GhAsset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GhAsset {
    pub id: u64,
    pub name: String,
    pub url: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub download_count: u64,
}

#[derive(Clone)]
pub struct GitHubClient {
    http: reqwest::Client,
    download_http: reqwest::Client,
    token: Option<String>,
    custom_repos: Vec<String>,
}

impl GitHubClient {
    pub fn new(token: Option<String>, custom_repos: Vec<String>) -> Self {
        let token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("failed to build GitHub reqwest client");
        let download_http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("failed to build GitHub download reqwest client");
        Self {
            http,
            download_http,
            token,
            custom_repos,
        }
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    pub fn custom_repos(&self) -> &[String] {
        &self.custom_repos
    }

    fn apply_api_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut req = req
            .header(USER_AGENT, USER_AGENT_VALUE)
            .header(ACCEPT, "application/vnd.github+json");
        if let Some(tok) = &self.token {
            req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        req
    }

    pub async fn get_repo(&self, owner: &str, repo: &str) -> Result<GhRepo> {
        let url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}");
        let resp = self.apply_api_headers(self.http.get(&url)).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(MubError::Download(format!(
                "GitHub repo {owner}/{repo} failed ({status}): {body}"
            )));
        }
        Ok(resp.json::<GhRepo>().await?)
    }

    pub async fn get_readme(&self, owner: &str, repo: &str) -> Result<Option<String>> {
        let url = format!("{GITHUB_API_BASE}/repos/{owner}/{repo}/readme");
        let mut req = self
            .http
            .get(&url)
            .header(USER_AGENT, USER_AGENT_VALUE)
            .header(ACCEPT, "application/vnd.github.raw+json");
        if let Some(tok) = &self.token {
            req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = req.send().await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Ok(None);
        }
        Ok(Some(resp.text().await?))
    }

    pub async fn list_releases(
        &self,
        owner: &str,
        repo: &str,
        per_page: u32,
    ) -> Result<Vec<GhRelease>> {
        let url = format!(
            "{GITHUB_API_BASE}/repos/{owner}/{repo}/releases?per_page={}",
            per_page.clamp(1, 100)
        );
        let resp = self.apply_api_headers(self.http.get(&url)).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(MubError::Download(format!(
                "GitHub releases for {owner}/{repo} failed ({status}): {body}"
            )));
        }
        let releases = resp.json::<Vec<GhRelease>>().await?;
        Ok(releases.into_iter().filter(|r| !r.draft).collect())
    }

    /// Lists repositories for `owner`. When a token is configured, queries
    /// `/user/repos?affiliation=owner` first so private repos owned by the
    /// authenticated user are included, falling back to `/users/{owner}/repos`.
    pub async fn list_owner_repos(&self, owner: &str, per_page: u32) -> Result<Vec<GhRepo>> {
        let limit = per_page.clamp(1, 100);
        if self.token.is_some() {
            let auth_url = format!(
                "{GITHUB_API_BASE}/user/repos?affiliation=owner&sort=updated&per_page={limit}"
            );
            if let Ok(resp) = self.apply_api_headers(self.http.get(&auth_url)).send().await
                && resp.status().is_success()
                && let Ok(repos) = resp.json::<Vec<GhRepo>>().await
            {
                let filtered: Vec<GhRepo> = repos
                    .into_iter()
                    .filter(|r| r.owner.login.eq_ignore_ascii_case(owner))
                    .collect();
                if !filtered.is_empty() {
                    return Ok(filtered);
                }
            }
        }

        let url =
            format!("{GITHUB_API_BASE}/users/{owner}/repos?sort=updated&per_page={limit}");
        let resp = self.apply_api_headers(self.http.get(&url)).send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(MubError::Download(format!(
                "GitHub user repos for {owner} failed ({status}): {body}"
            )));
        }
        Ok(resp.json::<Vec<GhRepo>>().await?)
    }

    pub async fn download_bytes(&self, url: &str) -> Result<Vec<u8>> {
        self.download_bytes_with_progress(url, |_, _| {}).await
    }

    pub async fn download_bytes_with_progress<F>(
        &self,
        url: &str,
        mut on_progress: F,
    ) -> Result<Vec<u8>>
    where
        F: FnMut(u64, Option<u64>),
    {
        let mut req = self.download_http.get(url).header(USER_AGENT, USER_AGENT_VALUE);
        if url.starts_with("https://api.github.com/") {
            req = req.header(ACCEPT, "application/octet-stream");
            if let Some(tok) = &self.token {
                req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
            }
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(MubError::Download(format!(
                "GitHub asset download failed ({status}): {body}"
            )));
        }
        let total = resp.content_length();
        let mut buf = match total {
            Some(sz) if sz <= 512 * 1024 * 1024 => Vec::with_capacity(sz as usize),
            _ => Vec::new(),
        };
        on_progress(0, total);
        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buf.extend_from_slice(&chunk);
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            on_progress(downloaded, total);
        }
        Ok(buf)
    }

    pub fn asset_download_url(&self, asset: &GhAsset) -> String {
        if self.token.is_some() && !asset.url.is_empty() {
            asset.url.clone()
        } else {
            asset.browser_download_url.clone()
        }
    }
}

/// Parses `"owner/repo"`, `"https://github.com/owner/repo..."`, or a featured
/// short name like `"manhattan"` / `"vitruvius"` / `"heavymatica"` into `(owner, repo)`.
pub fn parse_repo_spec(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let path = if let Some(rest) = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("github.com/"))
    {
        rest
    } else {
        trimmed
    };

    let mut parts = path.split('/').filter(|s| !s.is_empty());
    match (parts.next(), parts.next()) {
        (Some(owner), Some(repo)) => {
            let repo = repo.strip_suffix(".git").unwrap_or(repo);
            Some((owner.to_string(), repo.to_string()))
        }
        (Some(single), None) => {
            for featured in FEATURED_GITHUB_REPOS {
                if let Some((owner, repo)) = featured.split_once('/')
                    && repo.eq_ignore_ascii_case(single)
                {
                    return Some((owner.to_string(), repo.to_string()));
                }
            }
            None
        }
        _ => None,
    }
}

pub fn is_relevant_asset(filename: &str, kind: ContentKind) -> bool {
    let lower = filename.to_ascii_lowercase();
    match kind {
        ContentKind::Mod => {
            lower.ends_with(".jar")
                && !lower.ends_with("-sources.jar")
                && !lower.ends_with("-javadoc.jar")
                && !lower.ends_with("-dev.jar")
                && !lower.ends_with("-all-dev.jar")
        }
        ContentKind::Modpack => lower.ends_with(".mrpack") || lower.ends_with(".zip"),
        ContentKind::ResourcePack | ContentKind::Shader | ContentKind::DataPack => {
            lower.ends_with(".zip")
        }
    }
}

/// Heuristic classification of whether a GitHub repository is a Minecraft mod/content project.
///
/// Signals used:
/// 1. Latest release contains a relevant asset (e.g., `.jar` for `ContentKind::Mod`).
/// 2. Repository is in `FEATURED_GITHUB_REPOS`.
/// 3. Language is Java/Kotlin (and repo has no contradictory non-mod binary releases).
/// 4. Topics or description mention Minecraft/mod-loader keywords (e.g. `minecraft`, `fabric`, `neoforge`, `forge`, `quilt`, `litematica`, `journeymap`, `modpack`).
pub fn classify_minecraft_mod_repo(
    repo: &GhRepo,
    latest_release: Option<&GhRelease>,
    kind: ContentKind,
) -> bool {
    if let Some(rel) = latest_release {
        if rel.assets.iter().any(|a| is_relevant_asset(&a.name, kind)) {
            return true;
        }
        // If there IS a release with assets (e.g., .exe, .dmg, .AppImage, .tar.gz) and NONE are
        // relevant Minecraft assets, treat it as a non-mod unless explicitly featured.
        if !rel.assets.is_empty()
            && !FEATURED_GITHUB_REPOS
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&repo.full_name))
        {
            return false;
        }
    }

    if FEATURED_GITHUB_REPOS
        .iter()
        .any(|f| f.eq_ignore_ascii_case(&repo.full_name))
    {
        return true;
    }

    let is_jvm = repo
        .language
        .as_deref()
        .is_some_and(|l| l.eq_ignore_ascii_case("java") || l.eq_ignore_ascii_case("kotlin"));
    if is_jvm && !repo.archived {
        return true;
    }

    let desc_lower = repo
        .description
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mc_keywords = [
        "minecraft",
        "fabric",
        "neoforge",
        "quilt",
        "forge",
        "litematica",
        "journeymap",
        "baritone",
        "modpack",
        "datapack",
        "resourcepack",
        "shaderpack",
    ];
    let topic_hit = repo.topics.iter().any(|t| {
        let tl = t.to_ascii_lowercase();
        mc_keywords.iter().any(|kw| tl.contains(kw))
    });
    if topic_hit {
        return true;
    }
    if mc_keywords.iter().any(|kw| desc_lower.contains(kw)) && !repo.archived {
        return true;
    }

    false
}

/// Best-effort extraction of Minecraft versions (e.g. `1.21.4`, `26.3`, `26.1.1`) and mod loaders
/// (`fabric`, `neoforge`, `forge`, `quilt`) from release tags, names, and asset filenames.
pub fn extract_mc_versions_and_loaders(text: &str) -> (Vec<String>, Vec<String>) {
    let mut mc_versions = Vec::new();
    let mut loaders = Vec::new();
    let lower = text.to_ascii_lowercase();

    for loader in ["neoforge", "fabric", "quilt", "forge"] {
        if lower.contains(loader) {
            // Avoid matching "forge" solely as a substring of "neoforge"
            if loader == "forge"
                && !lower
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|tok| tok == "forge")
            {
                continue;
            }
            if !loaders.iter().any(|l| l == loader) {
                loaders.push(loader.to_string());
            }
        }
    }

    // Scan tokens for Minecraft version patterns:
    // - Classic `1.7` .. `1.29` (e.g. `1.21.4`, `1.20.1`, `1.21`)
    // - Modern calendar-year `26.x` .. `39.x` (e.g. `26.3`, `26.1.1`, `mc26.3`)
    for token in lower.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let token = token.trim_matches('.');
        let mut segs = token.split('.');
        let Some(maj_str) = segs.next() else { continue };
        let Some(min_str) = segs.next() else { continue };
        let Ok(maj_num) = maj_str.parse::<u32>() else {
            continue;
        };
        let Ok(min_num) = min_str.parse::<u32>() else {
            continue;
        };
        let valid_pair = (maj_num == 1 && (7..=29).contains(&min_num))
            || ((26..=39).contains(&maj_num) && min_num <= 20);
        if !valid_pair {
            continue;
        }
        let ver = match segs.next() {
            Some(patch) if !patch.is_empty() && patch.chars().all(|c| c.is_ascii_digit()) => {
                if segs.next().is_some() {
                    continue;
                }
                format!("{maj_num}.{min_num}.{patch}")
            }
            Some(_) => continue,
            None => format!("{maj_num}.{min_num}"),
        };
        if !mc_versions.contains(&ver) {
            mc_versions.push(ver);
        }
    }

    (mc_versions, loaders)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repo_specs_and_featured_names() {
        assert_eq!(
            parse_repo_spec("GermanCGArtist/manhattan"),
            Some(("GermanCGArtist".into(), "manhattan".into()))
        );
        assert_eq!(
            parse_repo_spec("https://github.com/GermanCGArtist/vitruvius/releases"),
            Some(("GermanCGArtist".into(), "vitruvius".into()))
        );
        assert_eq!(
            parse_repo_spec("heavymatica"),
            Some(("GermanCGArtist".into(), "heavymatica".into()))
        );
        assert_eq!(parse_repo_spec("sodium"), None);
    }

    #[test]
    fn extracts_mc_versions_and_loaders() {
        let (vers, loaders) =
            extract_mc_versions_and_loaders("manhattan-fabric-1.21.4-v1.0.2.jar");
        assert_eq!(vers, vec!["1.21.4"]);
        assert_eq!(loaders, vec!["fabric"]);

        let (vers2, loaders2) =
            extract_mc_versions_and_loaders("vitruvius-neoforge-1.21.1-0.3.0.jar");
        assert_eq!(vers2, vec!["1.21.1"]);
        assert_eq!(loaders2, vec!["neoforge"]);

        let (vers3, loaders3) =
            extract_mc_versions_and_loaders("v2.0.0-alpha.71+mc26.3 fabric 26.1.1");
        assert_eq!(vers3, vec!["26.3", "26.1.1"]);
        assert_eq!(loaders3, vec!["fabric"]);
    }

    #[test]
    fn classifies_minecraft_mod_vs_non_mod_repos() {
        let make_repo = |name: &str, lang: Option<&str>, archived: bool, desc: Option<&str>| GhRepo {
            id: 1,
            name: name.to_string(),
            full_name: format!("GermanCGArtist/{name}"),
            owner: GhOwner {
                login: "GermanCGArtist".to_string(),
                avatar_url: None,
            },
            description: desc.map(ToString::to_string),
            html_url: format!("https://github.com/GermanCGArtist/{name}"),
            stargazers_count: 0,
            topics: Vec::new(),
            license: None,
            private: false,
            archived,
            language: lang.map(ToString::to_string),
            updated_at: None,
        };
        let jar_release = GhRelease {
            id: 10,
            tag_name: "v2.35.1".to_string(),
            name: Some("v2.35.1".to_string()),
            body: None,
            html_url: String::new(),
            published_at: None,
            prerelease: false,
            draft: false,
            assets: vec![GhAsset {
                id: 100,
                name: "manhattan-2.35.1.jar".to_string(),
                url: String::new(),
                browser_download_url: String::new(),
                size: 2_600_000,
                download_count: 1,
            }],
        };
        let rust_app_release = GhRelease {
            id: 11,
            tag_name: "v0.2.2".to_string(),
            name: Some("Stage 0.2.2".to_string()),
            body: None,
            html_url: String::new(),
            published_at: None,
            prerelease: false,
            draft: false,
            assets: vec![GhAsset {
                id: 101,
                name: "stage-macos-arm64.tar.gz".to_string(),
                url: String::new(),
                browser_download_url: String::new(),
                size: 5_000_000,
                download_count: 1,
            }],
        };

        let manhattan = make_repo("Manhattan", Some("Java"), false, None);
        assert!(classify_minecraft_mod_repo(
            &manhattan,
            Some(&jar_release),
            ContentKind::Mod
        ));

        let stage = make_repo("Stage", Some("Rust"), false, None);
        assert!(!classify_minecraft_mod_repo(
            &stage,
            Some(&rust_app_release),
            ContentKind::Mod
        ));

        let blender = make_repo("blender-batch-renderer", Some("Python"), true, None);
        assert!(!classify_minecraft_mod_repo(&blender, None, ContentKind::Mod));

        let liskov = make_repo("Liskov", Some("Java"), false, None);
        assert!(classify_minecraft_mod_repo(&liskov, None, ContentKind::Mod));
    }

    #[test]
    fn filters_relevant_mod_assets() {
        assert!(is_relevant_asset("manhattan-1.21.4.jar", ContentKind::Mod));
        assert!(!is_relevant_asset(
            "manhattan-1.21.4-sources.jar",
            ContentKind::Mod
        ));
        assert!(!is_relevant_asset(
            "manhattan-1.21.4-dev.jar",
            ContentKind::Mod
        ));
        assert!(is_relevant_asset("pack.zip", ContentKind::ResourcePack));
    }
}
