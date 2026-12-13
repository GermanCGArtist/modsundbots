use std::collections::HashSet;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mub_core::{
    AppPaths, BotCollectionStore, CatalogSort, ContentKind, FleetUpdateOptions, LauncherSettings,
    ModLoader, Profile, ProfileKind, ProfileStore, RunningStore, install_modpack_from_catalog,
    list_installed_content, remove_installed_content,
};

use super::{catalog_client_from, resolve_profile_or_err};
use crate::{CliContentKind, CliSource};

#[derive(Subcommand)]
pub enum ModsAction {
    /// Search Modrinth, CurseForge, or GitHub releases for content
    Search {
        query: String,
        #[arg(long)]
        mc_version: Option<String>,
        #[arg(long)]
        fabric: bool,
        #[arg(long, value_enum, default_value_t = CliSource::All)]
        source: CliSource,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
        #[arg(long, default_value_t = 10)]
        limit: u32,
    },
    /// Install content (by slug or project ID) with dependencies into a profile (or all bot profiles)
    Install {
        project: String,
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        all_bots: bool,
        #[arg(long, value_enum, default_value_t = CliSource::All)]
        source: CliSource,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
    },
    /// Check for and apply content updates across one profile, all bots, a collection, or all profiles
    Update {
        /// Optional profile name or ID (legacy positional form)
        profile: Option<String>,
        #[arg(long = "profile", short = 'p')]
        profile_flag: Option<String>,
        #[arg(long)]
        all_bots: bool,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        collection: Option<String>,
        #[arg(long, value_enum)]
        kind: Option<CliContentKind>,
        #[arg(long)]
        check_only: bool,
    },
    /// List installed content in a profile
    List {
        profile: String,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
    },
    /// Remove installed content from a profile
    Remove {
        profile: String,
        filename: String,
        #[arg(long, value_enum, default_value_t = CliContentKind::Mod)]
        kind: CliContentKind,
    },
}

pub async fn handle_mods(
    action: ModsAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut prof_store = ProfileStore::load(&paths.profiles_file())?;
    let catalog = catalog_client_from(settings);

    match action {
        ModsAction::Search {
            query,
            mc_version,
            fabric,
            source,
            kind,
            limit,
        } => {
            let loader = fabric.then(|| ModLoader::Fabric {
                loader_version: String::new(),
            });
            let resp = catalog
                .search(
                    source.into(),
                    kind.into(),
                    &query,
                    mc_version.as_deref(),
                    loader.as_ref(),
                    &[],
                    CatalogSort::Relevance,
                    0,
                    limit,
                )
                .await?;
            if resp.hits.is_empty() {
                println!("No results found.");
            } else {
                for h in resp.hits {
                    let sources_str: Vec<String> =
                        h.sources.iter().map(|s| s.to_string()).collect();
                    let ids = match (&h.modrinth_id, h.curseforge_id) {
                        (Some(mr), Some(cf)) => format!("mr:{mr}, cf:{cf}"),
                        (Some(mr), None) => format!("mr:{mr}"),
                        (None, Some(cf)) => format!("cf:{cf}"),
                        (None, None) => h.slug.clone(),
                    };
                    println!(
                        "{} ({}) [{} | {}] by {} | {} downloads\n  {}",
                        h.title,
                        h.slug,
                        sources_str.join("+"),
                        ids,
                        h.author,
                        h.downloads,
                        h.description
                    );
                }
            }
        }
        ModsAction::Install {
            project,
            profile,
            all_bots,
            source,
            kind,
        } => {
            let content_kind: ContentKind = kind.into();
            if content_kind == ContentKind::Modpack {
                let pack_kind = if all_bots {
                    ProfileKind::Bot
                } else {
                    ProfileKind::Player
                };
                let (_, latest) = catalog
                    .resolve_install_version(
                        source.into(),
                        &project,
                        content_kind,
                        None,
                        None,
                        None,
                    )
                    .await?;
                let res = install_modpack_from_catalog(
                    paths,
                    &catalog,
                    &latest,
                    profile.as_deref(),
                    pack_kind,
                    settings.max_concurrent_downloads,
                    |msg| println!("{msg}"),
                )
                .await?;
                println!(
                    "Installed modpack '{}' ({}) — {} file(s), {} override(s).",
                    res.profile.name, res.profile.id, res.downloaded_files, res.extracted_overrides
                );
                for rf in &res.restricted_files {
                    eprintln!(
                        "Warning: '{}' has third-party distribution disabled; download manually at {}",
                        rf.filename, rf.website_url
                    );
                }
                prof_store.upsert(res.profile);
                prof_store.save(&paths.profiles_file())?;
                return Ok(());
            }

            let targets: Vec<&Profile> = if all_bots {
                prof_store
                    .profiles
                    .iter()
                    .filter(|p| p.kind == ProfileKind::Bot)
                    .collect()
            } else {
                let q = profile.context("Provide --profile <name> or --all-bots")?;
                vec![resolve_profile_or_err(&prof_store, &q)?]
            };

            if targets.is_empty() {
                println!("No matching target profiles found.");
                return Ok(());
            }

            let reference = targets[0];
            let (_, latest) = catalog
                .resolve_install_version(
                    source.into(),
                    &project,
                    content_kind,
                    Some(&reference.mc_version),
                    Some(&reference.mod_loader),
                    None,
                )
                .await?;

            let ids: Vec<String> = targets.iter().map(|p| p.id.clone()).collect();
            let installed = catalog
                .install_with_dependencies(
                    paths,
                    &ids,
                    content_kind,
                    &latest,
                    Some(&reference.mc_version),
                    Some(&reference.mod_loader),
                )
                .await?;
            println!(
                "Installed {} ({}) [+{} dependencies] to {} profile(s): {}",
                installed.first().map(String::as_str).unwrap_or(&project),
                latest.version_number,
                installed.len().saturating_sub(1),
                ids.len(),
                installed.join(", ")
            );
        }
        ModsAction::Update {
            profile,
            profile_flag,
            all_bots,
            all,
            collection,
            kind,
            check_only,
        } => {
            let profile_query = profile_flag.or(profile);
            let target_ids: Vec<String> = if all {
                prof_store.profiles.iter().map(|p| p.id.clone()).collect()
            } else if all_bots {
                prof_store
                    .profiles
                    .iter()
                    .filter(|p| p.kind == ProfileKind::Bot)
                    .map(|p| p.id.clone())
                    .collect()
            } else if let Some(col_q) = collection {
                let cols = BotCollectionStore::load(&paths.collections_file())?;
                let col = cols
                    .resolve(&col_q)
                    .with_context(|| format!("Collection '{col_q}' not found"))?;
                col.profile_ids.clone()
            } else if let Some(prof_q) = profile_query {
                vec![resolve_profile_or_err(&prof_store, &prof_q)?.id.clone()]
            } else {
                bail!("Specify a profile, --all-bots, --all, or --collection <name>");
            };

            if target_ids.is_empty() {
                println!("No matching target profiles found.");
                return Ok(());
            }

            let kinds: Vec<ContentKind> = match kind {
                Some(k) => vec![k.into()],
                None => vec![
                    ContentKind::Mod,
                    ContentKind::ResourcePack,
                    ContentKind::Shader,
                    ContentKind::DataPack,
                ],
            };

            if check_only {
                let mut found = 0usize;
                for pid in &target_ids {
                    let Some(p) = prof_store.get(pid) else {
                        continue;
                    };
                    for &k in &kinds {
                        let updates = catalog
                            .check_updates_with_disabled_repos(
                                paths,
                                &p.id,
                                k,
                                &p.mc_version,
                                &p.mod_loader,
                                &settings.github_disabled_repos,
                            )
                            .await?;
                        for u in updates {
                            found += 1;
                            println!(
                                "[{}] {} | {} ({} -> {}) [{}]",
                                p.name,
                                k.label(),
                                u.filename,
                                u.current_version,
                                u.latest_version.version_number,
                                u.source
                            );
                        }
                    }
                }
                if found == 0 {
                    println!("All checked content is up to date.");
                }
                return Ok(());
            }

            let running_profile_ids: HashSet<String> = RunningStore::alive(&paths.running_file())
                .into_iter()
                .map(|r| r.profile_id)
                .collect();

            let report = catalog
                .auto_update_fleet(
                    paths,
                    &prof_store.profiles,
                    &FleetUpdateOptions {
                        target_profile_ids: target_ids,
                        running_profile_ids,
                        kinds,
                        disabled_github_repos: settings.github_disabled_repos.clone(),
                    },
                    |prog| {
                        println!(
                            "[{}] ({}/{}) {}",
                            prog.stage, prog.current, prog.total, prog.detail
                        );
                    },
                )
                .await?;

            for detail in &report.details {
                if detail.skipped_running {
                    println!("[{}] skipped (currently running)", detail.profile_name);
                } else {
                    for m in &detail.updated_mods {
                        println!("[{}] updated {m}", detail.profile_name);
                    }
                    for (m, err) in &detail.failed_mods {
                        eprintln!("[{}] failed {m}: {err}", detail.profile_name);
                    }
                }
            }
            println!(
                "Fleet update finished: {} profile(s) updated ({} mod(s), {} unique file(s)), {} up to date, {} skipped (running).",
                report.updated_profiles,
                report.total_mods_updated,
                report.downloaded_unique_files,
                report.up_to_date_profiles,
                report.skipped_running.len()
            );
        }
        ModsAction::List { profile, kind } => {
            let p = resolve_profile_or_err(&prof_store, &profile)?;
            let content_kind: ContentKind = kind.into();
            let items = list_installed_content(paths, &p.id, content_kind)?;
            if items.is_empty() {
                println!("No {} installed in '{}'.", content_kind.label(), p.name);
            } else {
                for m in items {
                    let state = if m.enabled { "enabled" } else { "disabled" };
                    println!(
                        "{} ({:.1} KB, {})",
                        m.filename,
                        m.size_bytes as f64 / 1024.0,
                        state
                    );
                }
            }
        }
        ModsAction::Remove {
            profile,
            filename,
            kind,
        } => {
            let p = resolve_profile_or_err(&prof_store, &profile)?;
            remove_installed_content(paths, &p.id, kind.into(), &filename)?;
            println!("Removed '{}' from '{}'.", filename, p.name);
        }
    }

    Ok(())
}
