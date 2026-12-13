use anyhow::{Context, Result, bail};
use clap::Subcommand;
use mub_core::{
    AppPaths, BotCollection, BotCollectionStore, LauncherSettings, ProfileStore,
    ensure_java_for_mc, prepare_profile_version,
};

use super::launch::run_and_wait;
use super::{resolve_account_for_launch, resolve_profile_or_err};

#[derive(Subcommand)]
pub enum CollectionAction {
    /// List all bot collections
    List,
    /// Create a new bot collection
    Create {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long)]
        stagger_ms: Option<u64>,
        /// Profile IDs or names to add initially
        #[arg(long)]
        profiles: Vec<String>,
    },
    /// Add profiles to a bot collection
    Add {
        collection: String,
        #[arg(required = true)]
        profiles: Vec<String>,
    },
    /// Remove profiles from a bot collection
    Remove {
        collection: String,
        #[arg(required = true)]
        profiles: Vec<String>,
    },
    /// Delete a bot collection
    Delete { collection: String },
    /// Prepare (download MC/loader/assets) for all profiles in a bot collection
    Prepare { collection: String },
    /// Start all profiles in a bot collection and wait until they exit
    Start { collection: String },
}

pub async fn handle_collection(
    action: CollectionAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut store = BotCollectionStore::load(&paths.collections_file())?;
    let prof_store = ProfileStore::load(&paths.profiles_file())?;

    match action {
        CollectionAction::List => {
            if store.collections.is_empty() {
                println!("No bot collections configured.");
            } else {
                for c in &store.collections {
                    println!(
                        "{} | {} | {} profile(s) | stagger={}ms",
                        c.id,
                        c.name,
                        c.profile_ids.len(),
                        c.stagger_ms.unwrap_or(settings.batch_launch_stagger_ms)
                    );
                }
            }
        }
        CollectionAction::Create {
            name,
            description,
            stagger_ms,
            profiles,
        } => {
            if store.find_by_name(&name).is_some() {
                bail!("Collection '{name}' already exists");
            }
            let mut col = BotCollection::new(&name);
            col.description = description;
            col.stagger_ms = stagger_ms;
            for q in profiles {
                let p = resolve_profile_or_err(&prof_store, &q)?;
                col.add_profile(&p.id);
            }
            println!("Created collection '{}' ({})", col.name, col.id);
            store.upsert(col);
            store.save(&paths.collections_file())?;
        }
        CollectionAction::Add {
            collection,
            profiles,
        } => {
            let mut resolved_ids = Vec::with_capacity(profiles.len());
            for q in &profiles {
                resolved_ids.push(resolve_profile_or_err(&prof_store, q)?.id.clone());
            }
            let id = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .id
                .clone();
            let col = store
                .get_mut(&id)
                .with_context(|| format!("Collection '{id}' disappeared"))?;
            for pid in resolved_ids {
                col.add_profile(&pid);
            }
            println!(
                "Updated collection '{}' ({} profiles)",
                col.name,
                col.profile_ids.len()
            );
            store.save(&paths.collections_file())?;
        }
        CollectionAction::Remove {
            collection,
            profiles,
        } => {
            let id = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .id
                .clone();
            let col = store
                .get_mut(&id)
                .with_context(|| format!("Collection '{id}' disappeared"))?;
            for q in profiles {
                if let Some(p) = prof_store.resolve(&q) {
                    col.remove_profile(&p.id);
                } else {
                    col.remove_profile(&q);
                }
            }
            println!(
                "Updated collection '{}' ({} profiles)",
                col.name,
                col.profile_ids.len()
            );
            store.save(&paths.collections_file())?;
        }
        CollectionAction::Delete { collection } => {
            let id = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .id
                .clone();
            let removed = store
                .remove(&id)
                .with_context(|| format!("Collection '{collection}' not found"))?;
            store.save(&paths.collections_file())?;
            println!("Deleted collection '{}'", removed.name);
        }
        CollectionAction::Prepare { collection } => {
            let col = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?;
            let mut join_set = tokio::task::JoinSet::new();
            for pid in &col.profile_ids {
                if let Some(p) = prof_store.get(pid).cloned() {
                    let paths = paths.clone();
                    let settings = settings.clone();
                    join_set.spawn(async move {
                        println!("Preparing '{}'...", p.name);
                        let pname_java = p.name.clone();
                        let java_bin = ensure_java_for_mc(
                            &paths,
                            p.java_path.as_deref(),
                            &settings.default_java_path,
                            &p.mc_version,
                            move |msg| println!("  [{pname_java}] {msg}"),
                        )
                        .await?;
                        let pname = p.name.clone();
                        prepare_profile_version(&paths, &settings, &p, &java_bin, move |msg| {
                            println!("  [{pname}] {msg}");
                        })
                        .await
                    });
                }
            }
            while let Some(res) = join_set.join_next().await {
                res??;
            }
            println!("Collection '{}' prepared.", col.name);
        }
        CollectionAction::Start { collection } => {
            let col = store
                .resolve(&collection)
                .with_context(|| format!("Collection '{collection}' not found"))?
                .clone();
            let mut acc_store = AccountStore::load(&paths.accounts_file())?;
            let mut to_launch = Vec::new();
            for pid in &col.profile_ids {
                if let Some(p) = prof_store.get(pid) {
                    let acc =
                        resolve_account_for_launch(p, &mut acc_store, settings, paths).await?;
                    to_launch.push((p.clone(), acc));
                }
            }
            if to_launch.is_empty() {
                println!("Collection '{}' has no profiles to launch.", col.name);
                return Ok(());
            }
            if let Some(c) = store.get_mut(&col.id) {
                c.last_started_at = Some(chrono::Utc::now());
            }
            store.save(&paths.collections_file())?;

            let effective_settings = LauncherSettings {
                batch_launch_stagger_ms: col.stagger_ms.unwrap_or(settings.batch_launch_stagger_ms),
                ..settings.clone()
            };
            run_and_wait(paths, &effective_settings, to_launch).await?;
        }
    }

    Ok(())
}

use mub_core::AccountStore;
