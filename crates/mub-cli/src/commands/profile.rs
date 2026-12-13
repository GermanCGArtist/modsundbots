use anyhow::{Result, bail};
use clap::Subcommand;
use mub_core::{AccountStore, AppPaths, ModLoader, Profile, ProfileStore};

use super::{
    parse_resolution_str, resolve_account_or_err, resolve_mod_loader, resolve_profile_mut_or_err,
    resolve_profile_or_err,
};
use crate::CliKind;

#[derive(Subcommand)]
pub enum ProfileAction {
    List,
    Create {
        name: String,
        #[arg(long, value_enum, default_value_t = CliKind::Bot)]
        kind: CliKind,
        #[arg(long, default_value = "1.21.4")]
        mc_version: String,
        #[arg(long, group = "loader")]
        fabric: Option<String>,
        #[arg(long, group = "loader")]
        quilt: Option<String>,
        #[arg(long, group = "loader")]
        neoforge: Option<String>,
        #[arg(long, group = "loader")]
        forge: Option<String>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        server: Option<String>,
        /// Automatically restart with a fresh auth token on Invalid session errors or crashes
        #[arg(long)]
        auto_restart: bool,
    },
    /// Update fields of an existing profile (name, MC version, loader, RAM, server, account, etc.)
    Update {
        name_or_id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_enum)]
        kind: Option<CliKind>,
        #[arg(long)]
        mc_version: Option<String>,
        #[arg(long)]
        loader: Option<String>,
        #[arg(long)]
        loader_version: Option<String>,
        #[arg(long)]
        ram_min: Option<u32>,
        #[arg(long)]
        ram_max: Option<u32>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        java: Option<String>,
        #[arg(long)]
        resolution: Option<String>,
        #[arg(long, value_delimiter = ',')]
        jvm_args: Option<Vec<String>>,
        #[arg(long)]
        hide_window: Option<String>,
        #[arg(long)]
        auto_restart: Option<bool>,
    },
    /// Assign (or clear with --none) an account on a profile
    AssignAccount {
        profile: String,
        #[arg(required_unless_present = "none")]
        account: Option<String>,
        #[arg(long)]
        none: bool,
    },
    /// Clone an existing profile's configuration (and mods/configs by default) under a new name
    Clone {
        source: String,
        new_name: String,
        /// Skip copying mods, configs, resourcepacks, and shaderpacks
        #[arg(long)]
        no_content: bool,
        #[arg(long)]
        account: Option<String>,
        #[arg(long)]
        group: Option<String>,
    },
    Remove {
        name_or_id: String,
    },
}

pub async fn handle_profile(action: ProfileAction, paths: &AppPaths) -> Result<()> {
    let mut store = ProfileStore::load(&paths.profiles_file())?;
    let acc_store = AccountStore::load(&paths.accounts_file())?;

    match action {
        ProfileAction::List => {
            if store.profiles.is_empty() {
                println!("No profiles configured.");
            } else {
                for p in &store.profiles {
                    let acc_name = p
                        .account_id
                        .as_deref()
                        .and_then(|id| acc_store.get(id))
                        .map(|a| a.username.as_str())
                        .unwrap_or("<unassigned>");
                    let group_suffix = p
                        .group
                        .as_deref()
                        .map(|g| format!(" | group: {g}"))
                        .unwrap_or_default();
                    println!(
                        "{} | {} | {} | {} ({}) | account: {}{}",
                        p.id, p.name, p.kind, p.mc_version, p.mod_loader, acc_name, group_suffix
                    );
                }
            }
        }
        ProfileAction::Create {
            name,
            kind,
            mc_version,
            fabric,
            quilt,
            neoforge,
            forge,
            group,
            account,
            server,
            auto_restart,
        } => {
            let loader = if let Some(v) = fabric {
                ModLoader::Fabric { loader_version: v }
            } else if let Some(v) = quilt {
                ModLoader::Quilt { loader_version: v }
            } else if let Some(v) = neoforge {
                ModLoader::NeoForge { loader_version: v }
            } else if let Some(v) = forge {
                ModLoader::Forge { loader_version: v }
            } else {
                ModLoader::Vanilla
            };
            let mut profile = Profile::new(name, kind.into(), mc_version, loader);
            if let Some(acc_q) = account {
                let acc = resolve_account_or_err(&acc_store, &acc_q)?;
                profile.account_id = Some(acc.id.clone());
            }
            profile.group = group;
            profile.quick_connect = server;
            profile.auto_restart = auto_restart;
            println!("Created profile {} ({})", profile.name, profile.id);
            store.upsert(profile);
            store.save(&paths.profiles_file())?;
        }
        ProfileAction::Update {
            name_or_id,
            name,
            kind,
            mc_version,
            loader,
            loader_version,
            ram_min,
            ram_max,
            group,
            server,
            account,
            java,
            resolution,
            jvm_args,
            hide_window,
            auto_restart,
        } => {
            let current_mc = resolve_profile_or_err(&store, &name_or_id)?
                .mc_version
                .clone();
            let target_mc = mc_version.as_deref().unwrap_or(&current_mc).to_string();
            let resolved_loader = if let Some(ref l_name) = loader {
                Some(resolve_mod_loader(l_name, &target_mc, loader_version.as_deref()).await?)
            } else {
                None
            };

            let p = resolve_profile_mut_or_err(&mut store, &name_or_id)?;
            if let Some(n) = name {
                p.name = n;
            }
            if let Some(k) = kind {
                p.kind = k.into();
            }
            if let Some(mc) = mc_version {
                p.mc_version = mc;
            }
            if let Some(ml) = resolved_loader {
                p.mod_loader = ml;
            }
            if let Some(min) = ram_min {
                p.memory_min_mb = min;
            }
            if let Some(max) = ram_max {
                p.memory_max_mb = max;
            }
            if let Some(g) = group {
                p.group = (!g.trim().is_empty()).then_some(g);
            }
            if let Some(s) = server {
                p.quick_connect = (!s.trim().is_empty()).then_some(s);
            }
            if let Some(acc_q) = account {
                if acc_q.trim().is_empty() || acc_q.eq_ignore_ascii_case("none") {
                    p.account_id = None;
                } else {
                    p.account_id = Some(resolve_account_or_err(&acc_store, &acc_q)?.id.clone());
                }
            }
            if let Some(j) = java {
                p.java_path = (!j.trim().is_empty()).then_some(j);
            }
            if let Some(res_raw) = resolution {
                p.resolution = parse_resolution_str(&res_raw)?;
            }
            if let Some(args) = jvm_args {
                p.jvm_args = args;
            }
            if let Some(hw) = hide_window {
                p.hide_window = match hw.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => Some(true),
                    "false" | "0" | "no" => Some(false),
                    "auto" | "default" | "null" | "" => None,
                    other => {
                        bail!("Invalid --hide-window '{other}' (expected true, false, or auto)")
                    }
                };
            }
            if let Some(ar) = auto_restart {
                p.auto_restart = ar;
            }
            println!(
                "Updated profile '{}' ({}) | {} ({})",
                p.name, p.id, p.mc_version, p.mod_loader
            );
            store.save(&paths.profiles_file())?;
        }
        ProfileAction::AssignAccount {
            profile,
            account,
            none,
        } => {
            let assigned = if none {
                None
            } else {
                let acc_q = account.as_deref().unwrap_or("");
                if acc_q.trim().is_empty() || acc_q.eq_ignore_ascii_case("none") {
                    None
                } else {
                    Some(resolve_account_or_err(&acc_store, acc_q)?.clone())
                }
            };
            let p = resolve_profile_mut_or_err(&mut store, &profile)?;
            p.account_id = assigned.as_ref().map(|a| a.id.clone());
            match assigned {
                Some(acc) => println!("Assigned '{}' to profile '{}'.", acc.username, p.name),
                None => println!("Cleared assigned account on profile '{}'.", p.name),
            }
            store.save(&paths.profiles_file())?;
        }
        ProfileAction::Clone {
            source,
            new_name,
            no_content,
            account,
            group,
        } => {
            if store.find_by_name(&new_name).is_some() {
                bail!("A profile named '{new_name}' already exists");
            }
            let src = resolve_profile_or_err(&store, &source)?.clone();
            let mut cloned = Profile::clone_with_content(paths, &src, new_name, !no_content)?;
            if let Some(acc_q) = account {
                cloned.account_id = Some(resolve_account_or_err(&acc_store, &acc_q)?.id.clone());
            }
            if let Some(g) = group {
                cloned.group = (!g.trim().is_empty()).then_some(g);
            }
            println!(
                "Cloned '{}' into '{}' ({}) [content={}]",
                src.name,
                cloned.name,
                cloned.id,
                if no_content { "config-only" } else { "full" }
            );
            store.upsert(cloned);
            store.save(&paths.profiles_file())?;
        }
        ProfileAction::Remove { name_or_id } => {
            let id = resolve_profile_or_err(&store, &name_or_id)?.id.clone();
            store.remove(&id);
            store.save(&paths.profiles_file())?;
            println!("Removed profile {id}");
        }
    }
    Ok(())
}
