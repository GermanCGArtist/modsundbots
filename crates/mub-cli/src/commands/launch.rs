use anyhow::{Result, bail};
use mub_core::{
    Account, AccountStore, AppPaths, InstanceManager, InstanceState, LauncherSettings, Profile,
    ProfileKind, ProfileStore, RunningStore,
};

use super::{resolve_account_for_launch, resolve_profile_or_err};

pub async fn handle_launch(
    profiles: Vec<String>,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut acc_store = AccountStore::load(&paths.accounts_file())?;
    let prof_store = ProfileStore::load(&paths.profiles_file())?;
    let mut to_launch = Vec::new();
    for query in profiles {
        let p = resolve_profile_or_err(&prof_store, &query)?.clone();
        let acc = resolve_account_for_launch(&p, &mut acc_store, settings, paths).await?;
        to_launch.push((p, acc));
    }
    run_and_wait(paths, settings, to_launch).await
}

pub async fn handle_launch_all(
    kind: ProfileKind,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut acc_store = AccountStore::load(&paths.accounts_file())?;
    let prof_store = ProfileStore::load(&paths.profiles_file())?;
    let mut to_launch = Vec::new();
    for p in prof_store.profiles.iter().filter(|p| p.kind == kind) {
        let acc = resolve_account_for_launch(p, &mut acc_store, settings, paths).await?;
        to_launch.push((p.clone(), acc));
    }
    if to_launch.is_empty() {
        println!("No {kind} profiles found.");
        return Ok(());
    }
    run_and_wait(paths, settings, to_launch).await
}

pub async fn handle_stop(profiles: Vec<String>, all: bool, paths: &AppPaths) -> Result<()> {
    let manager = InstanceManager::new();
    manager.adopt_running(paths).await;

    if all {
        let count = RunningStore::alive(&paths.running_file()).len();
        manager.stop_all().await?;
        println!("Stopped all running instances ({count} tracked).");
        return Ok(());
    }

    let prof_store = ProfileStore::load(&paths.profiles_file())?;
    for query in profiles {
        let p = resolve_profile_or_err(&prof_store, &query)?;
        manager.stop_profile(&p.id).await?;
        println!("Stopped '{}'.", p.name);
    }
    Ok(())
}

pub fn handle_logs(profile: String, tail: usize, paths: &AppPaths) -> Result<()> {
    let prof_store = ProfileStore::load(&paths.profiles_file())?;
    let p = resolve_profile_or_err(&prof_store, &profile)?;
    let log_path = paths.logs_dir(&p.id).join("latest.log");
    if !log_path.is_file() {
        bail!(
            "No latest.log found for '{}' at {}",
            p.name,
            log_path.display()
        );
    }
    let content = std::fs::read_to_string(&log_path)?;
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(tail);
    for line in &lines[start..] {
        println!("{line}");
    }
    Ok(())
}

pub async fn run_and_wait(
    paths: &AppPaths,
    settings: &LauncherSettings,
    items: Vec<(Profile, Account)>,
) -> Result<()> {
    let manager = InstanceManager::new();
    println!("Launching {} instance(s)...", items.len());
    let results = manager.launch_batch(paths, settings, items).await;
    for (id, res) in results {
        if let Err(e) = res {
            eprintln!("Failed to launch {id}: {e}");
        }
    }

    loop {
        let statuses = manager.list_statuses().await;
        let any_active = statuses.iter().any(|s| s.state.is_active());
        if !any_active {
            for s in &statuses {
                let failed = match &s.state {
                    InstanceState::Failed { error } => {
                        eprintln!("{}: failed: {error}", s.profile_name);
                        true
                    }
                    InstanceState::Stopped { exit_code } => {
                        println!("{}: exited with code {exit_code:?}", s.profile_name);
                        !matches!(exit_code, Some(0) | None)
                    }
                    _ => false,
                };
                if failed {
                    let tail: Vec<&String> = s.logs.iter().rev().take(15).collect();
                    for line in tail.into_iter().rev() {
                        eprintln!("  | {line}");
                    }
                }
            }
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    println!("All instances exited.");
    Ok(())
}
