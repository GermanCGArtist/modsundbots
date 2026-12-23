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
    let mut account_errors = 0usize;
    for p in prof_store.profiles.iter().filter(|p| p.kind == kind) {
        match resolve_account_for_launch(p, &mut acc_store, settings, paths).await {
            Ok(acc) => to_launch.push((p.clone(), acc)),
            Err(e) => {
                eprintln!("Skipping '{}': {e}", p.name);
                account_errors += 1;
            }
        }
    }
    if to_launch.is_empty() {
        if account_errors > 0 {
            bail!("Failed to prepare accounts for all {account_errors} {kind} profile(s).");
        }
        println!("No {kind} profiles found.");
        return Ok(());
    }
    let res = run_and_wait(paths, settings, to_launch).await;
    if account_errors > 0 {
        bail!("{account_errors} {kind} profile(s) skipped due to account errors.");
    }
    res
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

pub fn read_tail_lines(path: &std::path::Path, tail: usize) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    if tail == 0 {
        return Ok(Vec::new());
    }
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let chunk_size: u64 = 64 * 1024;
    let mut pos = len;
    let mut buf: Vec<u8> = Vec::new();
    let mut newlines = 0usize;

    while pos > 0 && newlines <= tail {
        let read_start = pos.saturating_sub(chunk_size);
        let to_read = (pos - read_start) as usize;
        let mut chunk = vec![0u8; to_read];
        file.seek(SeekFrom::Start(read_start))?;
        file.read_exact(&mut chunk)?;
        newlines += chunk.iter().filter(|&&b| b == b'\n').count();
        chunk.extend_from_slice(&buf);
        buf = chunk;
        pos = read_start;
        // Cap backward scan at 16 MiB so absurd single-line files cannot OOM.
        if len - pos >= 16 * 1024 * 1024 {
            break;
        }
    }

    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(tail);
    Ok(lines[start..].iter().map(|s| (*s).to_string()).collect())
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
    for line in read_tail_lines(&log_path, tail)? {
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
    let mut launch_failures = 0usize;
    for (id, res) in results {
        if let Err(e) = res {
            eprintln!("Failed to launch {id}: {e}");
            launch_failures += 1;
        }
    }

    let mut exit_failures = 0usize;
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
                    exit_failures += 1;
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
    if launch_failures > 0 || exit_failures > 0 {
        bail!("{launch_failures} launch failure(s), {exit_failures} non-zero exit(s).");
    }
    Ok(())
}
