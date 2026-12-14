mod api;
mod download;
mod loaders;

pub use loaders::list_installed_client_jars;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::http;

pub(crate) const VERSION_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
pub(crate) const RESOURCES_BASE_URL: &str = "https://resources.download.minecraft.net";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionManifest {
    pub latest: LatestVersions,
    pub versions: Vec<VersionEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LatestVersions {
    pub release: String,
    pub snapshot: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    pub sha1: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionMeta {
    pub id: String,
    pub main_class: String,
    pub asset_index: AssetIndexInfo,
    pub downloads: VersionDownloads,
    pub libraries: Vec<Library>,
    #[serde(default)]
    pub arguments: Option<VersionArguments>,
    #[serde(default)]
    pub minecraft_arguments: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetIndexInfo {
    pub id: String,
    pub sha1: String,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionDownloads {
    pub client: DownloadArtifact,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DownloadArtifact {
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub url: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Library {
    pub name: String,
    pub downloads: Option<LibraryDownloads>,
    #[serde(default)]
    pub rules: Vec<Rule>,
    pub url: Option<String>,
    #[serde(default)]
    pub natives: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LibraryDownloads {
    pub artifact: Option<DownloadArtifact>,
    #[serde(default)]
    pub classifiers: HashMap<String, DownloadArtifact>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Rule {
    pub action: String,
    pub os: Option<OsRule>,
    #[serde(default)]
    pub features: Option<HashMap<String, bool>>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OsRule {
    pub name: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VersionArguments {
    #[serde(default)]
    pub game: Vec<serde_json::Value>,
    #[serde(default)]
    pub jvm: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AssetIndex {
    pub objects: HashMap<String, AssetObject>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AssetObject {
    pub hash: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoaderVersionInfo {
    pub version: String,
    pub stable: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FabricLoaderEntry {
    pub loader: FabricLoaderInfo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FabricLoaderInfo {
    pub version: String,
    #[serde(default = "default_true")]
    pub stable: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FabricProfileJson {
    pub main_class: String,
    pub libraries: Vec<FabricLibrary>,
    #[serde(default)]
    pub arguments: Option<VersionArguments>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FabricLibrary {
    pub name: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NeoForgeVersionJson {
    pub id: String,
    pub main_class: String,
    #[serde(default)]
    pub libraries: Vec<Library>,
    #[serde(default)]
    pub arguments: Option<VersionArguments>,
}

/// Prepared launch classpath and metadata for a Minecraft version.
#[derive(Debug, Clone)]
pub struct PreparedVersion {
    pub version_id: String,
    pub main_class: String,
    pub asset_index_id: String,
    pub classpath: Vec<PathBuf>,
    pub extra_jvm_args: Vec<String>,
    pub extra_game_args: Vec<String>,
}

#[derive(Clone)]
pub struct VersionManager {
    pub(crate) http: Client,
}

impl Default for VersionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VersionManager {
    pub fn new() -> Self {
        let http = http::download_client().unwrap_or_else(|_| Client::new());
        Self { http }
    }
}

#[derive(Clone)]
pub(crate) struct CachedVanilla {
    pub meta: VersionMeta,
    pub classpath: Vec<PathBuf>,
    pub native_jars: Vec<PathBuf>,
    pub client_jar: PathBuf,
    pub verified_at: std::time::Instant,
}

const VANILLA_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

fn vanilla_cache() -> &'static std::sync::Mutex<HashMap<(PathBuf, String), CachedVanilla>> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<(PathBuf, String), CachedVanilla>>> =
        OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub(crate) fn get_cached_vanilla(key: &(PathBuf, String)) -> Option<CachedVanilla> {
    let map = vanilla_cache().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.get(key)?;
    if entry.verified_at.elapsed() <= VANILLA_CACHE_TTL {
        Some(entry.clone())
    } else {
        None
    }
}

pub(crate) fn put_cached_vanilla(key: (PathBuf, String), value: CachedVanilla) {
    let mut map = vanilla_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(key, value);
}

pub(crate) fn shared_prep_lock(root: &std::path::Path, key: &str) -> Arc<tokio::sync::Mutex<()>> {
    type PrepLockMap = std::sync::Mutex<HashMap<(PathBuf, String), Arc<tokio::sync::Mutex<()>>>>;
    static LOCKS: OnceLock<PrepLockMap> = OnceLock::new();
    let map = LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry((root.to_path_buf(), key.to_string()))
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::AppPaths;

    #[test]
    fn vanilla_jvm_args_preserves_critical_flags_and_filters_managed() {
        let tmp = std::env::temp_dir().join(format!("mub_mojang_test_{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::from_root(&tmp);
        let natives_dir = paths.natives_dir("prof-1");

        let jvm_json: Vec<serde_json::Value> = serde_json::from_str(
            r#"[
                "-XX:StackShadowPages=32",
                "--enable-native-access=ALL-UNNAMED",
                "--add-exports",
                "java.base/jdk.internal.misc=ALL-UNNAMED",
                "-Djava.library.path=${natives_directory}/java",
                "-Djna.tmpdir=${natives_directory}/jna",
                "-Dorg.lwjgl.system.SharedLibraryExtractPath=${natives_directory}/lwjgl",
                "-Dio.netty.native.workdir=${natives_directory}/netty",
                "-Dminecraft.launcher.brand=${launcher_name}",
                "-Dminecraft.launcher.version=${launcher_version}",
                "-cp",
                "${classpath}"
            ]"#,
        )
        .unwrap();

        let mut args = loaders::collect_vanilla_jvm_args(&jvm_json, &paths, "26.3", &natives_dir);
        loaders::ensure_isolated_native_jvm_args(&mut args, &natives_dir).unwrap();

        assert!(args.contains(&"-XX:StackShadowPages=32".to_string()));
        assert!(args.contains(&"--enable-native-access=ALL-UNNAMED".to_string()));
        assert!(args.contains(&"--add-exports".to_string()));
        assert!(args.contains(&"java.base/jdk.internal.misc=ALL-UNNAMED".to_string()));
        assert!(args.iter().any(|a| a.starts_with("-Djna.tmpdir=")));
        assert!(
            args.iter()
                .any(|a| a.starts_with("-Dorg.lwjgl.system.SharedLibraryExtractPath="))
        );
        assert!(
            args.iter()
                .any(|a| a.starts_with("-Dio.netty.native.workdir="))
        );

        assert!(!args.iter().any(|a| a == "-cp" || a == "${classpath}"));
        assert!(!args.iter().any(|a| a.starts_with("-Djava.library.path=")));
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("-Dminecraft.launcher.brand="))
        );
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("-Dminecraft.launcher.version="))
        );

        assert!(natives_dir.join("jna").is_dir());
        assert!(natives_dir.join("lwjgl").is_dir());
        assert!(natives_dir.join("netty").is_dir());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn neoforge_prefix_handles_legacy_and_year_versions() {
        assert_eq!(loaders::neoforge_mc_prefix("1.21.1"), "21.1.");
        assert_eq!(loaders::neoforge_mc_prefix("1.21"), "21.0.");
        assert_eq!(loaders::neoforge_mc_prefix("26.1.1"), "26.1.");
        assert_eq!(loaders::neoforge_mc_prefix("26.3-snapshot-1"), "26.3.");
    }

    #[test]
    fn atomic_write_overwrites_cleanly() {
        let tmp = std::env::temp_dir().join(format!("mub_atomic_{}", uuid::Uuid::new_v4()));
        let file = tmp.join("nested").join("data.bin");
        crate::fs_util::atomic_write_bytes(&file, b"first").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"first");
        crate::fs_util::atomic_write_bytes(&file, b"second-version").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second-version");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
