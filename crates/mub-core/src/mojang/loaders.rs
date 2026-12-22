use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::{MubError, Result};
use crate::fs_util;
use crate::paths::AppPaths;

use super::{
    AssetIndex, CachedVanilla, DownloadArtifact, FabricProfileJson, Library, LoaderVersionInfo,
    NeoForgeVersionJson, PreparedVersion, RESOURCES_BASE_URL, Rule, VersionManager, VersionMeta,
    get_cached_vanilla, put_cached_vanilla, shared_prep_lock,
};

struct LoaderOverlaySpec<'a> {
    url: &'a str,
    default_maven_base: &'a str,
    natives_dir: &'a Path,
    max_concurrent: usize,
}

impl VersionManager {
    /// Ensure only the vanilla version metadata and client `.jar` for `mc_version` are present.
    /// Useful for tools like Claudius map rendering without downloading all assets/libraries.
    pub async fn ensure_client_jar(&self, paths: &AppPaths, mc_version: &str) -> Result<PathBuf> {
        paths.ensure_dirs()?;
        let version_dir = paths.versions_dir().join(mc_version);
        tokio::fs::create_dir_all(&version_dir).await?;

        let lock = shared_prep_lock(paths.root(), &format!("vanilla:{mc_version}"));
        let _guard = lock.lock().await;

        let meta_path = version_dir.join(format!("{mc_version}.json"));
        let meta: VersionMeta = if meta_path.exists() {
            let raw = tokio::fs::read_to_string(&meta_path).await?;
            serde_json::from_str(&raw)?
        } else {
            let manifest = self.fetch_manifest().await?;
            let entry = manifest
                .versions
                .into_iter()
                .find(|v| v.id == mc_version)
                .ok_or_else(|| {
                    MubError::Download(format!("Minecraft version '{mc_version}' not found"))
                })?;
            let raw = self.http.get(&entry.url).send().await?.text().await?;
            let meta_path_clone = meta_path.clone();
            let raw_bytes = raw.as_bytes().to_vec();
            tokio::task::spawn_blocking(move || {
                fs_util::atomic_write_bytes(&meta_path_clone, &raw_bytes)
            })
            .await
            .map_err(|e| MubError::Download(format!("Meta write task failed: {e}")))??;
            serde_json::from_str(&raw)?
        };

        let client_jar = version_dir.join(format!("{mc_version}.jar"));
        self.download_if_missing(
            &meta.downloads.client.url,
            &client_jar,
            meta.downloads.client.sha1.as_deref(),
        )
        .await?;
        Ok(client_jar)
    }

    /// Ensure all shared assets, libraries, and client jar for `mc_version` are downloaded.
    pub async fn prepare_vanilla<F>(
        &self,
        paths: &AppPaths,
        mc_version: &str,
        natives_dir: &Path,
        max_concurrent: usize,
        on_progress: F,
    ) -> Result<PreparedVersion>
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        paths.ensure_dirs()?;
        let version_dir = paths.versions_dir().join(mc_version);
        tokio::fs::create_dir_all(&version_dir).await?;

        let (meta, mut classpath, native_jars, client_jar) = {
            let lock = shared_prep_lock(paths.root(), &format!("vanilla:{mc_version}"));
            let _guard = lock.lock().await;

            let cache_key = (paths.root.clone(), mc_version.to_string());
            if let Some(cached) = get_cached_vanilla(&cache_key)
                && cached.client_jar.exists()
            {
                on_progress(format!("Using verified files for {mc_version}..."));
                (
                    cached.meta,
                    cached.classpath,
                    cached.native_jars,
                    cached.client_jar,
                )
            } else {
                on_progress(format!("Fetching version metadata for {mc_version}..."));
                let meta_path = version_dir.join(format!("{mc_version}.json"));
                let meta: VersionMeta = if meta_path.exists() {
                    let raw = tokio::fs::read_to_string(&meta_path).await?;
                    serde_json::from_str(&raw)?
                } else {
                    let manifest = self.fetch_manifest().await?;
                    let entry = manifest
                        .versions
                        .into_iter()
                        .find(|v| v.id == mc_version)
                        .ok_or_else(|| {
                            MubError::Download(format!(
                                "Minecraft version '{mc_version}' not found"
                            ))
                        })?;
                    let raw = self.http.get(&entry.url).send().await?.text().await?;
                    let meta_path_clone = meta_path.clone();
                    let raw_bytes = raw.as_bytes().to_vec();
                    tokio::task::spawn_blocking(move || {
                        fs_util::atomic_write_bytes(&meta_path_clone, &raw_bytes)
                    })
                    .await
                    .map_err(|e| MubError::Download(format!("Meta write task failed: {e}")))??;
                    serde_json::from_str(&raw)?
                };

                on_progress(format!("Checking client jar ({mc_version}.jar)..."));
                let client_jar = version_dir.join(format!("{mc_version}.jar"));
                self.download_if_missing(
                    &meta.downloads.client.url,
                    &client_jar,
                    meta.downloads.client.sha1.as_deref(),
                )
                .await?;

                let mut classpath = Vec::new();
                let mut download_tasks: Vec<(String, PathBuf, Option<String>)> = Vec::new();
                let mut native_jars: Vec<PathBuf> = Vec::new();

                for lib in &meta.libraries {
                    if !rules_allow(&lib.rules) || is_wrong_arch_native_coord(&lib.name) {
                        continue;
                    }
                    if let Some(downloads) = &lib.downloads {
                        if let Some(artifact) = &downloads.artifact {
                            let rel = artifact
                                .path
                                .clone()
                                .unwrap_or_else(|| maven_to_path(&lib.name));
                            let dest = paths.libraries_dir().join(&rel);
                            classpath.push(dest.clone());
                            if is_current_arch_native_coord(&lib.name) {
                                native_jars.push(dest.clone());
                            }
                            download_tasks.push((
                                artifact.url.clone(),
                                dest,
                                artifact.sha1.clone(),
                            ));
                        }
                        if let Some(native_art) =
                            select_native_classifier(lib, &downloads.classifiers)
                        {
                            let rel = native_art
                                .path
                                .clone()
                                .unwrap_or_else(|| maven_to_path(&lib.name));
                            let dest = paths.libraries_dir().join(&rel);
                            native_jars.push(dest.clone());
                            download_tasks.push((
                                native_art.url.clone(),
                                dest,
                                native_art.sha1.clone(),
                            ));
                        }
                    }
                }

                on_progress(format!("Checking asset index {}...", meta.asset_index.id));
                let indexes_dir = paths.assets_dir().join("indexes");
                tokio::fs::create_dir_all(&indexes_dir).await?;
                let index_path = indexes_dir.join(format!("{}.json", meta.asset_index.id));
                self.download_if_missing(
                    &meta.asset_index.url,
                    &index_path,
                    Some(&meta.asset_index.sha1),
                )
                .await?;

                let asset_raw = tokio::fs::read_to_string(&index_path).await?;
                let asset_index: AssetIndex = serde_json::from_str(&asset_raw)?;
                let objects_dir = paths.assets_dir().join("objects");
                for obj in asset_index.objects.values() {
                    let prefix = &obj.hash[..2];
                    let dest = objects_dir.join(prefix).join(&obj.hash);
                    let url = format!("{RESOURCES_BASE_URL}/{prefix}/{}", obj.hash);
                    download_tasks.push((url, dest, Some(obj.hash.clone())));
                }

                let total = download_tasks.len();
                on_progress(format!("Verifying/downloading {total} files..."));
                self.run_download_batch(download_tasks, max_concurrent, &on_progress)
                    .await?;

                put_cached_vanilla(
                    cache_key,
                    CachedVanilla {
                        meta: meta.clone(),
                        classpath: classpath.clone(),
                        native_jars: native_jars.clone(),
                        client_jar: client_jar.clone(),
                        verified_at: std::time::Instant::now(),
                    },
                );

                (meta, classpath, native_jars, client_jar)
            }
        };

        on_progress("Extracting natives...".to_string());
        let natives_owned = natives_dir.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<()> {
            std::fs::create_dir_all(&natives_owned)?;
            for jar_path in native_jars {
                if jar_path.exists() {
                    extract_natives(&jar_path, &natives_owned)?;
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| MubError::Launch(format!("Native extraction task failed: {e}")))??;

        let mut extra_jvm_args = meta
            .arguments
            .as_ref()
            .map(|a| collect_vanilla_jvm_args(&a.jvm, paths, &meta.id, natives_dir))
            .unwrap_or_default();
        ensure_isolated_native_jvm_args(&mut extra_jvm_args, natives_dir)?;

        classpath.push(client_jar);

        Ok(PreparedVersion {
            version_id: meta.id,
            main_class: meta.main_class,
            asset_index_id: meta.asset_index.id,
            classpath,
            extra_jvm_args,
            extra_game_args: Vec::new(),
        })
    }

    /// Overlay Fabric loader libraries and main class on top of a prepared Vanilla version.
    pub async fn prepare_fabric<F>(
        &self,
        paths: &AppPaths,
        mc_version: &str,
        loader_version: &str,
        natives_dir: &Path,
        max_concurrent: usize,
        on_progress: F,
    ) -> Result<PreparedVersion>
    where
        F: Fn(String) + Send + Sync + Clone + 'static,
    {
        let mut prepared = self
            .prepare_vanilla(
                paths,
                mc_version,
                natives_dir,
                max_concurrent,
                on_progress.clone(),
            )
            .await?;

        on_progress(format!("Fetching Fabric {loader_version} profile..."));
        let url = format!(
            "https://meta.fabricmc.net/v2/versions/loader/{mc_version}/{loader_version}/profile/json"
        );
        self.apply_loader_profile_json(
            paths,
            LoaderOverlaySpec {
                url: &url,
                default_maven_base: "https://maven.fabricmc.net",
                natives_dir,
                max_concurrent,
            },
            &mut prepared,
            &on_progress,
        )
        .await?;
        Ok(prepared)
    }

    /// Overlay Quilt loader libraries and main class on top of a prepared Vanilla version.
    pub async fn prepare_quilt<F>(
        &self,
        paths: &AppPaths,
        mc_version: &str,
        loader_version: &str,
        natives_dir: &Path,
        max_concurrent: usize,
        on_progress: F,
    ) -> Result<PreparedVersion>
    where
        F: Fn(String) + Send + Sync + Clone + 'static,
    {
        let mut prepared = self
            .prepare_vanilla(
                paths,
                mc_version,
                natives_dir,
                max_concurrent,
                on_progress.clone(),
            )
            .await?;

        on_progress(format!("Fetching Quilt {loader_version} profile..."));
        let url = format!(
            "https://meta.quiltmc.org/v3/versions/loader/{mc_version}/{loader_version}/profile/json"
        );
        self.apply_loader_profile_json(
            paths,
            LoaderOverlaySpec {
                url: &url,
                default_maven_base: "https://maven.quiltmc.org/repository/release",
                natives_dir,
                max_concurrent,
            },
            &mut prepared,
            &on_progress,
        )
        .await?;
        Ok(prepared)
    }

    async fn apply_loader_profile_json<F>(
        &self,
        paths: &AppPaths,
        spec: LoaderOverlaySpec<'_>,
        prepared: &mut PreparedVersion,
        on_progress: &F,
    ) -> Result<()>
    where
        F: Fn(String) + Send + Sync,
    {
        let lock = shared_prep_lock(paths.root(), &format!("loader:{}", spec.url));
        let _guard = lock.lock().await;

        let resp = self.http.get(spec.url).send().await?;
        if !resp.status().is_success() {
            return Err(MubError::Download(format!(
                "Failed to fetch loader profile {}: {}",
                spec.url,
                resp.status()
            )));
        }
        let profile: FabricProfileJson = resp.json().await?;

        let mut tasks = Vec::new();
        let mut loader_cp = Vec::new();
        for lib in profile.libraries {
            let rel = maven_to_path(&lib.name);
            let dest = paths.libraries_dir().join(&rel);
            let base = lib
                .url
                .as_deref()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or(spec.default_maven_base)
                .trim_end_matches('/');
            let dl_url = format!("{base}/{rel}");
            loader_cp.push(dest.clone());
            tasks.push((dl_url, dest, None));
        }

        self.run_download_batch(tasks, spec.max_concurrent, on_progress)
            .await?;
        loader_cp.extend(std::mem::take(&mut prepared.classpath));
        prepared.classpath = dedup_paths(loader_cp);
        prepared.main_class = profile.main_class;

        if let Some(args) = profile.arguments {
            let version_id = prepared.version_id.clone();
            prepared.extra_jvm_args.extend(collect_allowed_args(
                &args.jvm,
                paths,
                &version_id,
                spec.natives_dir,
            ));
            prepared.extra_game_args.extend(collect_allowed_args(
                &args.game,
                paths,
                &version_id,
                spec.natives_dir,
            ));
        }

        Ok(())
    }

    /// Install (if needed) and overlay NeoForge on top of a prepared Vanilla version.
    #[allow(clippy::too_many_arguments)]
    pub async fn prepare_neoforge<F>(
        &self,
        paths: &AppPaths,
        mc_version: &str,
        loader_version: &str,
        natives_dir: &Path,
        max_concurrent: usize,
        java_bin: &str,
        on_progress: F,
    ) -> Result<PreparedVersion>
    where
        F: Fn(String) + Send + Sync + Clone + 'static,
    {
        let mut prepared = self
            .prepare_vanilla(
                paths,
                mc_version,
                natives_dir,
                max_concurrent,
                on_progress.clone(),
            )
            .await?;

        let lock = shared_prep_lock(paths.root(), &format!("neoforge:{loader_version}"));
        let _guard = lock.lock().await;

        let nf_version_id = format!("neoforge-{loader_version}");
        let nf_dir = paths.versions_dir().join(&nf_version_id);
        let nf_json_path = nf_dir.join(format!("{nf_version_id}.json"));

        if !nf_json_path.exists() {
            let launcher_profiles = paths.shared_dir().join("launcher_profiles.json");
            if !launcher_profiles.exists() {
                tokio::fs::write(
                    &launcher_profiles,
                    r#"{"profiles":{},"selectedProfile":"","clientToken":"00000000-0000-0000-0000-000000000000"}"#,
                )
                .await?;
            }

            let cache_dir = paths.shared_dir().join("cache");
            tokio::fs::create_dir_all(&cache_dir).await?;
            let installer_jar = cache_dir.join(format!("neoforge-{loader_version}-installer.jar"));
            let installer_url = format!(
                "https://maven.neoforged.net/releases/net/neoforged/neoforge/{loader_version}/neoforge-{loader_version}-installer.jar"
            );

            on_progress(format!(
                "Downloading NeoForge {loader_version} installer..."
            ));
            self.download_if_missing(&installer_url, &installer_jar, None)
                .await?;

            let resolved_java = if java_bin.trim().is_empty() || java_bin.trim() == "java" {
                let mc = mc_version.to_string();
                let jb = java_bin.to_string();
                tokio::task::spawn_blocking(move || {
                    crate::java::resolve_java_for_mc(None, &jb, &mc)
                })
                .await
                .unwrap_or_else(|_| java_bin.to_string())
            } else {
                java_bin.to_string()
            };

            on_progress(format!(
                "Running NeoForge {loader_version} installer (this may take a minute)..."
            ));
            let mut cmd = tokio::process::Command::new(&resolved_java);
            cmd.arg("-jar")
                .arg(&installer_jar)
                .arg("--installClient")
                .arg(paths.shared_dir());
            fs_util::configure_background_tokio_command(&mut cmd);
            let output = cmd.output().await.map_err(|e| {
                MubError::Launch(format!(
                    "Failed to run NeoForge installer with '{resolved_java}': {e}"
                ))
            })?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                return Err(MubError::Launch(format!(
                    "NeoForge installer exited with {}: {}\n{}",
                    output.status,
                    stderr.trim(),
                    stdout.trim()
                )));
            }
            if !nf_json_path.exists() {
                return Err(MubError::Launch(format!(
                    "NeoForge installer finished but {} was not created",
                    nf_json_path.display()
                )));
            }
        }

        on_progress(format!("Loading NeoForge {loader_version} metadata..."));
        let nf_raw = tokio::fs::read_to_string(&nf_json_path).await?;
        let nf_meta: NeoForgeVersionJson = serde_json::from_str(&nf_raw)?;

        let mut nf_cp = Vec::new();
        let mut download_tasks = Vec::new();
        for lib in &nf_meta.libraries {
            if !rules_allow(&lib.rules) || is_wrong_arch_native_coord(&lib.name) {
                continue;
            }
            if let Some(downloads) = &lib.downloads
                && let Some(artifact) = &downloads.artifact
            {
                let rel = artifact
                    .path
                    .clone()
                    .unwrap_or_else(|| maven_to_path(&lib.name));
                let dest = paths.libraries_dir().join(&rel);
                nf_cp.push(dest.clone());
                if !artifact.url.is_empty() {
                    download_tasks.push((artifact.url.clone(), dest, artifact.sha1.clone()));
                }
            } else {
                let rel = maven_to_path(&lib.name);
                let dest = paths.libraries_dir().join(&rel);
                nf_cp.push(dest.clone());
                if let Some(base) = &lib.url
                    && !base.trim().is_empty()
                {
                    let url = format!("{}/{rel}", base.trim_end_matches('/'));
                    download_tasks.push((url, dest, None));
                }
            }
        }

        if !download_tasks.is_empty() {
            self.run_download_batch(download_tasks, max_concurrent, &on_progress)
                .await?;
        }

        nf_cp.extend(std::mem::take(&mut prepared.classpath));
        prepared.classpath = dedup_paths(nf_cp);
        prepared.main_class = nf_meta.main_class;
        prepared.version_id = nf_meta.id.clone();

        if let Some(args) = nf_meta.arguments {
            prepared.extra_jvm_args.extend(collect_allowed_args(
                &args.jvm,
                paths,
                &nf_meta.id,
                natives_dir,
            ));
            prepared.extra_game_args.extend(collect_allowed_args(
                &args.game,
                paths,
                &nf_meta.id,
                natives_dir,
            ));
        }

        Ok(prepared)
    }
}

fn current_os_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

fn arch_matches(arch: &str) -> bool {
    let lower = arch.trim().to_ascii_lowercase();
    if cfg!(target_arch = "x86_64") {
        matches!(lower.as_str(), "x86_64" | "amd64" | "x64")
    } else if cfg!(target_arch = "x86") {
        matches!(lower.as_str(), "x86" | "i386" | "i686")
    } else if cfg!(target_arch = "aarch64") {
        matches!(lower.as_str(), "arm64" | "aarch64")
    } else {
        false
    }
}

fn rules_allow(rules: &[Rule]) -> bool {
    if rules.is_empty() {
        return true;
    }
    let current_os = current_os_name();

    let mut allowed = false;
    for rule in rules {
        if let Some(features) = &rule.features
            && !features.is_empty()
        {
            continue;
        }
        let os_matches = match &rule.os {
            Some(os) => {
                let name_ok = os.name.as_deref().is_none_or(|n| n == current_os);
                let arch_ok = os.arch.as_deref().is_none_or(arch_matches);
                name_ok && arch_ok
            }
            None => true,
        };
        if os_matches {
            allowed = rule.action == "allow";
        }
    }
    allowed
}

fn extract_coord_classifier(coord: &str) -> Option<&str> {
    let core = coord.split('@').next().unwrap_or(coord);
    let mut parts = core.split(':');
    let _g = parts.next()?;
    let _a = parts.next()?;
    let _v = parts.next()?;
    parts.next()
}

fn native_classifier_os_and_arch(classifier: &str) -> Option<(&'static str, Option<&'static str>)> {
    let lower = classifier.to_ascii_lowercase();
    let (os, rest) = if let Some(r) = lower.strip_prefix("natives-windows") {
        ("windows", r)
    } else if let Some(r) = lower.strip_prefix("natives-macos") {
        ("osx", r)
    } else if let Some(r) = lower.strip_prefix("natives-osx") {
        ("osx", r)
    } else {
        let r = lower.strip_prefix("natives-linux")?;
        ("linux", r)
    };

    let arch = if rest.is_empty() {
        None
    } else if matches!(rest, "-x86_64" | "-amd64" | "-x64" | "-64") {
        Some("x86_64")
    } else if matches!(rest, "-x86" | "-i386" | "-i686" | "-32") {
        Some("x86")
    } else if matches!(rest, "-arm64" | "-aarch64") {
        Some("aarch64")
    } else {
        Some("other")
    };
    Some((os, arch))
}

fn native_classifier_matches_current(classifier: &str) -> bool {
    let Some((os, arch)) = native_classifier_os_and_arch(classifier) else {
        return false;
    };
    if os != current_os_name() {
        return false;
    }
    match arch {
        Some("x86_64") => cfg!(target_arch = "x86_64"),
        Some("x86") => cfg!(target_arch = "x86"),
        Some("aarch64") => cfg!(target_arch = "aarch64"),
        Some(_) => false,
        None => !cfg!(target_arch = "aarch64") || os == "osx",
    }
}

fn is_wrong_arch_native_coord(coord: &str) -> bool {
    let Some(classifier) = extract_coord_classifier(coord) else {
        return false;
    };
    if native_classifier_os_and_arch(classifier).is_none() {
        return false;
    }
    !native_classifier_matches_current(classifier)
}

fn is_current_arch_native_coord(coord: &str) -> bool {
    extract_coord_classifier(coord).is_some_and(native_classifier_matches_current)
}

fn select_native_classifier<'a>(
    lib: &Library,
    classifiers: &'a HashMap<String, DownloadArtifact>,
) -> Option<&'a DownloadArtifact> {
    if classifiers.is_empty() {
        return None;
    }
    let arch_bits = if cfg!(target_pointer_width = "64") {
        "64"
    } else {
        "32"
    };

    if let Some(natives_map) = &lib.natives
        && let Some(tmpl) = natives_map.get(current_os_name())
    {
        let resolved = tmpl.replace("${arch}", arch_bits);
        if let Some(art) = classifiers.get(&resolved) {
            return Some(art);
        }
    }

    let candidates: &[&str] = if cfg!(target_os = "windows") {
        if cfg!(target_arch = "aarch64") {
            &["natives-windows-arm64", "natives-windows-aarch64"]
        } else if cfg!(target_arch = "x86") {
            &[
                "natives-windows-x86",
                "natives-windows-32",
                "natives-windows",
            ]
        } else {
            &[
                "natives-windows-x86_64",
                "natives-windows-64",
                "natives-windows",
            ]
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            &[
                "natives-macos-arm64",
                "natives-osx-arm64",
                "natives-macos",
                "natives-osx",
            ]
        } else {
            &[
                "natives-macos-x86_64",
                "natives-osx-x86_64",
                "natives-macos",
                "natives-osx",
            ]
        }
    } else if cfg!(target_arch = "aarch64") {
        &["natives-linux-arm64", "natives-linux-aarch64"]
    } else if cfg!(target_arch = "x86") {
        &["natives-linux-x86", "natives-linux-32", "natives-linux"]
    } else {
        &["natives-linux-x86_64", "natives-linux-64", "natives-linux"]
    };

    for key in candidates {
        if let Some(art) = classifiers.get(*key) {
            return Some(art);
        }
    }
    None
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }
    out
}

fn collect_allowed_args(
    items: &[serde_json::Value],
    paths: &AppPaths,
    version_name: &str,
    natives_dir: &Path,
) -> Vec<String> {
    let lib_dir = paths.libraries_dir().to_string_lossy().into_owned();
    let cp_sep = if cfg!(windows) { ";" } else { ":" };
    let natives_str = natives_dir.to_string_lossy().into_owned();
    let replace_vars = |s: &str| -> String {
        s.replace("${library_directory}", &lib_dir)
            .replace("${classpath_separator}", cp_sep)
            .replace("${version_name}", version_name)
            .replace("${natives_directory}", &natives_str)
            .replace("${launcher_name}", "ModsUndBots")
            .replace("${launcher_version}", env!("CARGO_PKG_VERSION"))
    };

    let mut out = Vec::new();
    for item in items {
        match item {
            serde_json::Value::String(s) => out.push(replace_vars(s)),
            serde_json::Value::Object(map) => {
                let rules_ok = map
                    .get("rules")
                    .and_then(|v| serde_json::from_value::<Vec<Rule>>(v.clone()).ok())
                    .is_none_or(|r| rules_allow(&r));
                if !rules_ok {
                    continue;
                }
                match map.get("value") {
                    Some(serde_json::Value::String(s)) => out.push(replace_vars(s)),
                    Some(serde_json::Value::Array(arr)) => {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                out.push(replace_vars(s));
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    out
}

pub(crate) fn neoforge_mc_prefix(mc_version: &str) -> String {
    let core = mc_version
        .trim()
        .split(['-', '+'])
        .next()
        .unwrap_or(mc_version);
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or("1");
    let minor = parts.next().unwrap_or("0");
    let patch = parts.next().unwrap_or("0");
    if major.parse::<u32>().is_ok_and(|m| m >= 26) {
        format!("{major}.{minor}.")
    } else {
        format!("{minor}.{patch}.")
    }
}

pub(crate) fn parse_maven_metadata_versions(xml: &str, prefix: &str) -> Vec<LoaderVersionInfo> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<version>") {
        let after = &rest[start + "<version>".len()..];
        let Some(end) = after.find("</version>") else {
            break;
        };
        let ver = after[..end].trim();
        if ver.starts_with(prefix) {
            let stable = !ver.contains("beta") && !ver.contains("alpha");
            out.push(LoaderVersionInfo {
                version: ver.to_string(),
                stable,
            });
        }
        rest = &after[end + "</version>".len()..];
    }
    out
}

pub(crate) fn compare_neoforge_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> (Vec<u64>, bool) {
        let is_beta = s.contains("beta") || s.contains("alpha");
        let core = s.split('-').next().unwrap_or(s);
        let nums = core
            .split('.')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect();
        (nums, !is_beta)
    };
    let (na, sa) = parse(a);
    let (nb, sb) = parse(b);
    na.cmp(&nb).then_with(|| sa.cmp(&sb)).then_with(|| a.cmp(b))
}

fn maven_to_path(coord: &str) -> String {
    let (base_coord, ext) = match coord.split_once('@') {
        Some((c, e)) if !e.is_empty() => (c, e),
        _ => (coord, "jar"),
    };
    let parts: Vec<&str> = base_coord.split(':').collect();
    if parts.len() < 3 {
        return coord.to_string();
    }
    let group = parts[0].replace('.', "/");
    let artifact = parts[1];
    let version = parts[2];
    if parts.len() >= 4 && !parts[3].is_empty() {
        let classifier = parts[3];
        format!("{group}/{artifact}/{version}/{artifact}-{version}-{classifier}.{ext}")
    } else {
        format!("{group}/{artifact}/{version}/{artifact}-{version}.{ext}")
    }
}

pub(crate) fn collect_vanilla_jvm_args(
    items: &[serde_json::Value],
    paths: &AppPaths,
    version_name: &str,
    natives_dir: &Path,
) -> Vec<String> {
    let raw = collect_allowed_args(items, paths, version_name, natives_dir);
    let mut out = Vec::with_capacity(raw.len());
    let mut iter = raw.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "-cp" || arg == "-classpath" {
            // Skip `-cp` and its `${classpath}` value; launcher supplies the merged classpath.
            let _ = iter.next();
            continue;
        }
        if arg.starts_with("-Djava.library.path=")
            || arg.starts_with("-Dminecraft.launcher.brand=")
            || arg.starts_with("-Dminecraft.launcher.version=")
        {
            continue;
        }
        out.push(arg);
    }
    out
}

pub(crate) fn ensure_isolated_native_jvm_args(
    extra_jvm_args: &mut Vec<String>,
    natives_dir: &Path,
) -> Result<()> {
    let jna_dir = natives_dir.join("jna");
    let lwjgl_dir = natives_dir.join("lwjgl");
    let netty_dir = natives_dir.join("netty");
    std::fs::create_dir_all(&jna_dir)?;
    std::fs::create_dir_all(&lwjgl_dir)?;
    std::fs::create_dir_all(&netty_dir)?;

    let defaults = [
        ("-Djna.tmpdir=", jna_dir),
        ("-Dorg.lwjgl.system.SharedLibraryExtractPath=", lwjgl_dir),
        ("-Dio.netty.native.workdir=", netty_dir),
    ];
    for (prefix, dir) in defaults {
        if !extra_jvm_args.iter().any(|a| a.starts_with(prefix)) {
            extra_jvm_args.push(format!("{prefix}{}", dir.display()));
        }
    }
    Ok(())
}

fn extract_natives(jar_path: &Path, natives_dir: &Path) -> Result<()> {
    let file = std::fs::File::open(jar_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name()?.into_owned();
        if entry.is_dir() || name.starts_with("META-INF") {
            continue;
        }
        let Some(file_name) = Path::new(&name).file_name() else {
            continue;
        };
        let out_path = natives_dir.join(file_name);
        if let Ok(meta) = std::fs::metadata(&out_path)
            && meta.len() == entry.size()
        {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        std::io::Read::read_to_end(&mut entry, &mut buf)?;
        fs_util::atomic_write_bytes(&out_path, &buf)?;
    }
    Ok(())
}

/// Scan `<shared>/versions/<ver>/<ver>.jar` and return `(mc_version, jar_path)` sorted newest-first.
pub fn list_installed_client_jars(paths: &AppPaths) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(paths.versions_dir()) else {
        return Vec::new();
    };
    let mut jars = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(ver) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let jar = dir.join(format!("{ver}.jar"));
        if jar.is_file() {
            jars.push((ver.to_string(), jar));
        }
    }
    jars.sort_by(|a, b| compare_mc_versions(&b.0, &a.0));
    jars
}

fn compare_mc_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> (Vec<u32>, bool) {
        let is_release =
            !s.contains('-') && !s.contains("pre") && !s.contains("rc") && !s.contains('w');
        let nums = s
            .split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse::<u32>().ok())
            .collect();
        (nums, is_release)
    };
    let (na, ra) = parse(a);
    let (nb, rb) = parse(b);
    na.cmp(&nb).then_with(|| ra.cmp(&rb)).then_with(|| a.cmp(b))
}
