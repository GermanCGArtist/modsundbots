pub mod fleet;
pub mod install;
pub mod manifest;
pub mod search;
pub mod types;
pub mod updates;

pub use fleet::{FleetUpdateOptions, FleetUpdateProgress, FleetUpdateReport, ProfileUpdateSummary};
pub use manifest::{
    content_manifest_path, list_installed_content, list_saved_worlds, remove_installed_content,
    sync_content_to_profiles, toggle_installed_content, upsert_content_meta,
};
pub use types::{
    CatalogDependency, CatalogDetail, CatalogFile, CatalogGalleryItem, CatalogHit,
    CatalogSearchResponse, CatalogSort, CatalogVersion, ContentKind, ContentSource,
    ContentUpdateInfo, DownloadProgress, InstalledContentItem, InstalledContentMeta, SourceFilter,
    WorldInfo,
};

use crate::curseforge::CurseForgeClient;
use crate::github::GitHubClient;
use crate::modrinth::ModrinthClient;

#[derive(Clone)]
pub struct CatalogClient {
    pub(crate) modrinth: ModrinthClient,
    pub(crate) curseforge: Option<CurseForgeClient>,
    pub(crate) github: GitHubClient,
}

impl CatalogClient {
    pub fn new(curseforge_api_key: Option<String>) -> Self {
        let gh_token = std::env::var("MUB_GITHUB_TOKEN")
            .ok()
            .or_else(|| std::env::var("GITHUB_TOKEN").ok());
        Self::with_github(curseforge_api_key, gh_token, Vec::new())
    }

    pub fn with_github(
        curseforge_api_key: Option<String>,
        github_token: Option<String>,
        github_mod_repos: Vec<String>,
    ) -> Self {
        let curseforge = curseforge_api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .map(CurseForgeClient::new);
        Self {
            modrinth: ModrinthClient::new(),
            curseforge,
            github: GitHubClient::new(github_token, github_mod_repos),
        }
    }

    pub fn has_curseforge(&self) -> bool {
        self.curseforge.is_some()
    }

    pub fn modrinth(&self) -> &ModrinthClient {
        &self.modrinth
    }

    pub fn curseforge(&self) -> Option<&CurseForgeClient> {
        self.curseforge.as_ref()
    }

    pub fn github(&self) -> &GitHubClient {
        &self.github
    }
}
