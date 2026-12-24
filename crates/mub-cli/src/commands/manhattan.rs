use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::{Subcommand, ValueEnum};
use mub_core::manhattan_engine::{EngineMode, ManhattanManager};
use mub_core::{
    AccountRole, AccountStore, AppPaths, BOT_START_SPACING, LauncherSettings, ManhattanBotLaunch,
    fleet_server_key, start_manhattan_bot_with_account,
};

#[derive(Clone, Copy, ValueEnum)]
pub enum CliEngineMode {
    Worker,
    JoinOnly,
}

impl From<CliEngineMode> for EngineMode {
    fn from(m: CliEngineMode) -> Self {
        match m {
            CliEngineMode::Worker => EngineMode::Worker,
            CliEngineMode::JoinOnly => EngineMode::JoinOnly,
        }
    }
}

#[derive(Subcommand)]
pub enum ManhattanAction {
    /// List configured MUB accounts ready for the Manhattan Rust engine
    Accounts,
    /// Run one or more Manhattan Rust bots using existing MUB accounts
    Run {
        /// Server host[:port] (defaults to port 25565)
        #[arg(long, default_value = "127.0.0.1:25565")]
        server: String,
        /// Account usernames or IDs to run
        #[arg(required_unless_present = "all_bots")]
        accounts: Vec<String>,
        /// Run all accounts configured with the Bot role
        #[arg(long)]
        all_bots: bool,
        /// Engine mode: worker (join + Fleet v5) or join-only
        #[arg(long, value_enum, default_value_t = CliEngineMode::Worker)]
        mode: CliEngineMode,
        /// Comma-separated Fleet v5 worker tags
        #[arg(long, default_value = "mub")]
        tags: String,
    },
}

pub async fn handle_manhattan(
    action: ManhattanAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let mut store = AccountStore::load(&paths.accounts_file())?;
    match action {
        ManhattanAction::Accounts => {
            if store.accounts.is_empty() {
                println!("No accounts configured.");
                return Ok(());
            }
            for acc in &store.accounts {
                let kind = acc.kind_label();
                let role = match acc.role {
                    AccountRole::Bot => "bot",
                    AccountRole::Player => "player",
                };
                println!("{:<20} {:<7} {:<6} id={}", acc.username, kind, role, acc.id);
            }
        }
        ManhattanAction::Run {
            server,
            accounts,
            all_bots,
            mode,
            tags,
        } => {
            let mut target_ids: Vec<String> = Vec::new();
            if all_bots {
                let this_server = fleet_server_key(&server)?;
                for acc in &store.accounts {
                    let elsewhere = acc.fleet_server.as_ref().is_some_and(|s| *s != this_server);
                    if acc.role == AccountRole::Bot && !elsewhere {
                        target_ids.push(acc.id.clone());
                    }
                }
            }
            for query in &accounts {
                let acc = store
                    .resolve(query)
                    .ok_or_else(|| anyhow::anyhow!("Account '{query}' not found"))?;
                if !target_ids.contains(&acc.id) {
                    target_ids.push(acc.id.clone());
                }
            }
            if target_ids.is_empty() {
                bail!("No matching MUB accounts found (pass account names or --all-bots).");
            }

            let tag_list: Vec<String> = tags
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();

            let mgr = ManhattanManager::new();
            let rt = tokio::runtime::Handle::current();
            let engine_mode: EngineMode = mode.into();

            for (i, acc_id) in target_ids.iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(BOT_START_SPACING).await;
                }
                let fresh = start_manhattan_bot_with_account(
                    &mgr,
                    &mut store,
                    &paths.accounts_file(),
                    ManhattanBotLaunch {
                        account_id: acc_id,
                        msa_client_id: &settings.msa_client_id,
                        server_addr: &server,
                        mode: engine_mode,
                        tags: tag_list.clone(),
                    },
                    &rt,
                )
                .await?;
                println!(
                    "[manhattan] started {} ({}) -> {} ({})",
                    fresh.username,
                    fresh.kind_label(),
                    server,
                    match engine_mode {
                        EngineMode::Worker => "worker",
                        EngineMode::JoinOnly => "join-only",
                    }
                );
            }

            let mut printed_counts: HashMap<String, usize> = HashMap::new();
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    _ = &mut ctrl_c => {
                        println!("\n[manhattan] Ctrl+C received; stopping bots...");
                        mgr.stop_all();
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {
                        for snap in mgr.snapshots() {
                            let seen = printed_counts.entry(snap.account_id.clone()).or_insert(0);
                            if snap.logs.len() > *seen {
                                for line in &snap.logs[*seen..] {
                                    println!("[{}] {}", snap.username, line);
                                }
                                *seen = snap.logs.len();
                            }
                        }
                        if mgr.running_count() == 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
