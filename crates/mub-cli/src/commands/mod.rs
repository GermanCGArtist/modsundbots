pub mod account;
pub mod archive;
pub mod collection;
pub mod launch;
pub mod manhattan;
pub mod mods;
pub mod pack;
pub mod profile;
pub mod replay;
pub mod server;
pub mod update;
pub mod windows;

use anyhow::{Context, Result, bail};
use mub_core::{
    Account, AccountStore, AppPaths, CatalogClient, LauncherSettings, ModLoader, Profile,
    ProfileStore, VersionManager,
};

pub fn catalog_client_from(settings: &LauncherSettings) -> CatalogClient {
    CatalogClient::with_github(
        settings.effective_curseforge_api_key(),
        settings.effective_github_update_token(),
        settings.github_mod_repos.clone(),
    )
}

pub fn resolve_profile_or_err<'a>(store: &'a ProfileStore, query: &str) -> Result<&'a Profile> {
    store
        .resolve(query)
        .with_context(|| format!("Profile '{query}' not found"))
}

pub fn resolve_profile_mut_or_err<'a>(
    store: &'a mut ProfileStore,
    query: &str,
) -> Result<&'a mut Profile> {
    store
        .resolve_mut(query)
        .with_context(|| format!("Profile '{query}' not found"))
}

pub fn resolve_account_or_err<'a>(store: &'a AccountStore, query: &str) -> Result<&'a Account> {
    store
        .resolve(query)
        .with_context(|| format!("Account '{query}' not found"))
}

pub async fn resolve_account_for_launch(
    profile: &Profile,
    acc_store: &mut AccountStore,
    settings: &LauncherSettings,
    paths: &AppPaths,
) -> Result<Account> {
    let acc_id = profile
        .account_id
        .as_deref()
        .with_context(|| format!("Profile '{}' has no assigned account", profile.name))?;

    let proactive = profile.auto_restart.then_some(6);
    let (acc, refreshed) = acc_store
        .ensure_fresh_account(acc_id, &settings.msa_client_id, proactive)
        .await?;
    if refreshed {
        println!("Refreshed MSA token for {}...", acc.username);
        AccountStore::save_refreshed(&paths.accounts_file(), &acc)?;
    }
    Ok(acc)
}

pub fn parse_resolution_str(raw: &str) -> Result<Option<(u32, u32)>> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    let sep = if t.contains('x') {
        'x'
    } else if t.contains('X') {
        'X'
    } else if t.contains(',') {
        ','
    } else {
        bail!("Invalid resolution '{raw}': expected WxH (e.g. 1280x720) or 'none'");
    };
    let (w_str, h_str) = t
        .split_once(sep)
        .with_context(|| format!("Invalid resolution '{raw}'"))?;
    let w: u32 = w_str
        .trim()
        .parse()
        .with_context(|| format!("Invalid resolution width in '{raw}'"))?;
    let h: u32 = h_str
        .trim()
        .parse()
        .with_context(|| format!("Invalid resolution height in '{raw}'"))?;
    if w == 0 || h == 0 {
        bail!("Resolution width and height must be positive");
    }
    Ok(Some((w, h)))
}

pub async fn resolve_mod_loader(
    loader: &str,
    mc_version: &str,
    loader_version: Option<&str>,
) -> Result<ModLoader> {
    let vm = VersionManager::new();
    match loader.to_ascii_lowercase().as_str() {
        "vanilla" => Ok(ModLoader::Vanilla),
        "fabric" => {
            let ver = match loader_version {
                Some(v) if !v.trim().is_empty() => v.to_string(),
                _ => vm
                    .fetch_fabric_loader_versions(mc_version)
                    .await?
                    .into_iter()
                    .find(|v| v.stable)
                    .map(|v| v.version)
                    .with_context(|| format!("No Fabric loader found for {mc_version}"))?,
            };
            Ok(ModLoader::Fabric {
                loader_version: ver,
            })
        }
        "quilt" => {
            let ver = match loader_version {
                Some(v) if !v.trim().is_empty() => v.to_string(),
                _ => vm
                    .fetch_quilt_loaders(mc_version)
                    .await?
                    .into_iter()
                    .next()
                    .map(|v| v.version)
                    .with_context(|| format!("No Quilt loader found for {mc_version}"))?,
            };
            Ok(ModLoader::Quilt {
                loader_version: ver,
            })
        }
        "neoforge" => {
            let ver = match loader_version {
                Some(v) if !v.trim().is_empty() => v.to_string(),
                _ => vm
                    .fetch_neoforge_versions(mc_version)
                    .await?
                    .into_iter()
                    .next()
                    .map(|v| v.version)
                    .with_context(|| format!("No NeoForge loader found for {mc_version}"))?,
            };
            Ok(ModLoader::NeoForge {
                loader_version: ver,
            })
        }
        "forge" => {
            let ver = loader_version
                .filter(|v| !v.trim().is_empty())
                .context("--loader-version is required for Forge")?;
            Ok(ModLoader::Forge {
                loader_version: ver.to_string(),
            })
        }
        other => bail!(
            "Unknown mod loader '{other}' (expected vanilla, fabric, quilt, neoforge, or forge)"
        ),
    }
}
