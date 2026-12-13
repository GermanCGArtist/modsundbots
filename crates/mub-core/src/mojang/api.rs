use crate::error::{MubError, Result};

use super::loaders::{
    compare_neoforge_versions, neoforge_mc_prefix, parse_maven_metadata_versions,
};
use super::{
    FabricLoaderEntry, LoaderVersionInfo, VERSION_MANIFEST_URL, VersionManager, VersionManifest,
};

impl VersionManager {
    pub async fn fetch_manifest(&self) -> Result<VersionManifest> {
        let resp = self.http.get(VERSION_MANIFEST_URL).send().await?;
        if !resp.status().is_success() {
            return Err(MubError::Download(format!(
                "Failed to fetch Mojang manifest: {}",
                resp.status()
            )));
        }
        Ok(resp.json().await?)
    }

    pub async fn fetch_fabric_loaders(&self, mc_version: &str) -> Result<Vec<FabricLoaderEntry>> {
        let url = format!("https://meta.fabricmc.net/v2/versions/loader/{mc_version}");
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(MubError::Download(format!(
                "Failed to fetch Fabric loaders for {mc_version}: {}",
                resp.status()
            )));
        }
        Ok(resp.json().await?)
    }

    pub async fn fetch_fabric_loader_versions(
        &self,
        mc_version: &str,
    ) -> Result<Vec<LoaderVersionInfo>> {
        let entries = self.fetch_fabric_loaders(mc_version).await?;
        Ok(entries
            .into_iter()
            .map(|e| LoaderVersionInfo {
                version: e.loader.version,
                stable: e.loader.stable,
            })
            .collect())
    }

    pub async fn fetch_quilt_loaders(&self, mc_version: &str) -> Result<Vec<LoaderVersionInfo>> {
        let url = format!("https://meta.quiltmc.org/v3/versions/loader/{mc_version}");
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(MubError::Download(format!(
                "Failed to fetch Quilt loaders for {mc_version}: {}",
                resp.status()
            )));
        }
        let entries: Vec<FabricLoaderEntry> = resp.json().await?;
        Ok(entries
            .into_iter()
            .map(|e| {
                let ver = e.loader.version;
                let stable = e.loader.stable
                    && !ver.contains("beta")
                    && !ver.contains("alpha")
                    && !ver.contains("pre");
                LoaderVersionInfo {
                    version: ver,
                    stable,
                }
            })
            .collect())
    }

    pub async fn fetch_neoforge_versions(
        &self,
        mc_version: &str,
    ) -> Result<Vec<LoaderVersionInfo>> {
        let prefix = neoforge_mc_prefix(mc_version);
        let url = "https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml";
        let resp = self.http.get(url).send().await?;
        if !resp.status().is_success() {
            return Err(MubError::Download(format!(
                "Failed to fetch NeoForge metadata: {}",
                resp.status()
            )));
        }
        let xml = resp.text().await?;
        let mut versions = parse_maven_metadata_versions(&xml, &prefix);
        versions.sort_by(|a, b| compare_neoforge_versions(&b.version, &a.version));
        Ok(versions)
    }
}
