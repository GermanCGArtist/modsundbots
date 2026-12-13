use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::curseforge::{
    CLASS_DATAPACKS, CLASS_MODPACKS, CLASS_MODS, CLASS_RESOURCEPACKS, CLASS_SHADERS,
};
use crate::modrinth::ModrinthSort;
use crate::paths::AppPaths;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentSource {
    Modrinth,
    CurseForge,
    GitHub,
}

impl std::fmt::Display for ContentSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContentSource::Modrinth => write!(f, "Modrinth"),
            ContentSource::CurseForge => write!(f, "CurseForge"),
            ContentSource::GitHub => write!(f, "GitHub"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceFilter {
    All,
    Modrinth,
    CurseForge,
    GitHub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    Mod,
    Modpack,
    ResourcePack,
    Shader,
    DataPack,
}

impl ContentKind {
    pub fn modrinth_project_type(&self) -> &'static str {
        match self {
            ContentKind::Mod => "mod",
            ContentKind::Modpack => "modpack",
            ContentKind::ResourcePack => "resourcepack",
            ContentKind::Shader => "shader",
            ContentKind::DataPack => "datapack",
        }
    }

    pub fn curseforge_class_id(&self) -> u32 {
        match self {
            ContentKind::Mod => CLASS_MODS,
            ContentKind::Modpack => CLASS_MODPACKS,
            ContentKind::ResourcePack => CLASS_RESOURCEPACKS,
            ContentKind::Shader => CLASS_SHADERS,
            ContentKind::DataPack => CLASS_DATAPACKS,
        }
    }

    pub fn dir_for_profile(&self, paths: &AppPaths, profile_id: &str) -> PathBuf {
        match self {
            ContentKind::Mod => paths.mods_dir(profile_id),
            ContentKind::ResourcePack => paths.resourcepacks_dir(profile_id),
            ContentKind::Shader => paths.shaderpacks_dir(profile_id),
            ContentKind::DataPack => paths.datapacks_dir(profile_id),
            ContentKind::Modpack => paths.instance_dir(profile_id),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ContentKind::Mod => "Mods",
            ContentKind::Modpack => "Modpacks",
            ContentKind::ResourcePack => "Resource Packs",
            ContentKind::Shader => "Shaders",
            ContentKind::DataPack => "Data Packs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSort {
    Downloads,
    Relevance,
    Updated,
    Newest,
}

impl CatalogSort {
    pub(crate) fn to_modrinth(self) -> ModrinthSort {
        match self {
            CatalogSort::Downloads => ModrinthSort::Downloads,
            CatalogSort::Relevance => ModrinthSort::Relevance,
            CatalogSort::Updated => ModrinthSort::Updated,
            CatalogSort::Newest => ModrinthSort::Newest,
        }
    }

    pub(crate) fn to_curseforge_field(self) -> u32 {
        match self {
            CatalogSort::Downloads => 6,
            CatalogSort::Relevance => 2,
            CatalogSort::Updated => 3,
            CatalogSort::Newest => 11,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogHit {
    pub modrinth_id: Option<String>,
    pub curseforge_id: Option<u64>,
    #[serde(default)]
    pub github_repo: Option<String>,
    pub sources: Vec<ContentSource>,
    pub kind: ContentKind,
    pub title: String,
    pub slug: String,
    pub author: String,
    pub description: String,
    pub downloads: u64,
    pub follows: u64,
    pub icon_url: Option<String>,
    pub categories: Vec<String>,
    pub website_url: Option<String>,
    /// For GitHub hits: `Some(true)` if classified as a Minecraft mod/content repo, `Some(false)` otherwise.
    #[serde(default)]
    pub is_minecraft_mod: Option<bool>,
    /// Latest release tag (e.g. `v2.35.1`) when available (populated for GitHub hits).
    #[serde(default)]
    pub latest_version: Option<String>,
    /// Primary repository language (e.g. `Java`, `Rust`) for GitHub hits.
    #[serde(default)]
    pub repo_language: Option<String>,
    /// Whether the GitHub repository is archived.
    #[serde(default)]
    pub is_archived: bool,
    /// Whether the latest GitHub release contains a relevant downloadable asset for `kind`.
    #[serde(default)]
    pub has_release_asset: bool,
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub filename: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub stage: String,
}

impl DownloadProgress {
    pub fn fraction(&self) -> Option<f32> {
        self.total_bytes
            .filter(|&t| t > 0)
            .map(|t| (self.downloaded_bytes as f64 / t as f64).clamp(0.0, 1.0) as f32)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogSearchResponse {
    pub hits: Vec<CatalogHit>,
    pub total_hits: u64,
    pub offset: u32,
    pub limit: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogGalleryItem {
    pub url: String,
    pub title: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogDetail {
    pub modrinth_id: Option<String>,
    pub curseforge_id: Option<u64>,
    #[serde(default)]
    pub github_repo: Option<String>,
    pub sources: Vec<ContentSource>,
    pub kind: ContentKind,
    pub title: String,
    pub slug: String,
    pub author: String,
    pub description: String,
    pub body: String,
    pub downloads: u64,
    pub follows: u64,
    pub icon_url: Option<String>,
    pub categories: Vec<String>,
    pub gallery: Vec<CatalogGalleryItem>,
    pub source_url: Option<String>,
    pub wiki_url: Option<String>,
    pub issues_url: Option<String>,
    pub discord_url: Option<String>,
    pub website_url: Option<String>,
    pub license: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogVersion {
    pub id: String,
    pub project_id: String,
    pub source: ContentSource,
    pub name: String,
    pub version_number: String,
    pub version_type: String,
    pub date_published: String,
    pub downloads: u64,
    pub changelog: Option<String>,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub dependencies: Vec<CatalogDependency>,
    pub files: Vec<CatalogFile>,
    pub website_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogDependency {
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub required: bool,
    pub source: ContentSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogFile {
    pub url: Option<String>,
    pub filename: String,
    pub primary: bool,
    pub size: u64,
    pub sha1: Option<String>,
    pub murmur2: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledContentMeta {
    pub source: ContentSource,
    pub kind: ContentKind,
    pub project_id: String,
    pub version_id: String,
    pub version_number: String,
    pub filename: String,
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub murmur2: Option<u32>,
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledContentItem {
    pub filename: String,
    pub kind: ContentKind,
    pub enabled: bool,
    pub size_bytes: u64,
    pub path: PathBuf,
    pub meta: Option<InstalledContentMeta>,
    pub sha1: Option<String>,
    pub murmur2: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentUpdateInfo {
    pub filename: String,
    pub kind: ContentKind,
    pub current_version: String,
    pub latest_version: CatalogVersion,
    pub source: ContentSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorldInfo {
    pub folder_name: String,
    pub path: PathBuf,
    pub datapacks_dir: PathBuf,
    pub datapack_count: usize,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct ContentManifest {
    #[serde(default)]
    pub items: Vec<InstalledContentMeta>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub(crate) struct LegacyModManifest {
    #[serde(default)]
    pub mods: HashMap<String, crate::modrinth::InstalledModEntry>,
}
