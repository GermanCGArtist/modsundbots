use std::io::Write;

use anyhow::Result;
use clap::Subcommand;
use mub_core::{
    Account, AccountStore, AppPaths, LauncherSettings, MsaAuthClient, import_fleet_bots,
};

use super::resolve_account_or_err;
use crate::CliRole;

#[derive(Subcommand)]
pub enum AccountAction {
    List,
    /// Add a Microsoft account via OAuth2 (Live browser or Device Code flow)
    AddMsa {
        #[arg(long, value_enum, default_value_t = CliRole::Player)]
        role: CliRole,
    },
    /// Add an offline/local bot account
    AddOffline {
        username: String,
        #[arg(long, value_enum, default_value_t = CliRole::Bot)]
        role: CliRole,
    },
    /// Import the bots a server admits without Minecraft accounts (`/fleet bots add` writes the file)
    ImportFleetBots {
        /// manhattan-fleet-bots-pairing.json, copied from the server's config folder
        pairing_file: std::path::PathBuf,
        /// Address of that server, host[:port]; the bots can only join there
        #[arg(long)]
        server: String,
    },
    Refresh {
        username_or_id: String,
    },
    Remove {
        username_or_id: String,
    },
}

pub async fn handle_account(
    action: AccountAction,
    paths: &AppPaths,
    settings: &LauncherSettings,
) -> Result<()> {
    let store = AccountStore::load(&paths.accounts_file())?;
    match action {
        AccountAction::List => {
            if store.accounts.is_empty() {
                println!("No accounts configured.");
            } else {
                for a in &store.accounts {
                    let kind = a.kind_label();
                    let valid = if a.is_msa() {
                        if a.is_token_valid() {
                            "valid"
                        } else {
                            "needs refresh"
                        }
                    } else {
                        "n/a"
                    };
                    println!(
                        "{} | {} | {} | {} | {}",
                        a.id, a.username, a.role, kind, valid
                    );
                }
            }
        }
        AccountAction::AddMsa { role } => {
            let client = MsaAuthClient::new(&settings.msa_client_id);
            let acc = if client.uses_live_flow() {
                println!(
                    "Open this URL in your browser and sign in:\n{}",
                    MsaAuthClient::live_authorize_url()
                );
                print!("Paste the final redirect URL (or ?code=...) here: ");
                std::io::stdout().flush()?;
                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;
                client.exchange_live_code(&input, role.into()).await?
            } else {
                let dev = client.request_device_code().await?;
                println!(
                    "Open {} and enter code: {}",
                    dev.verification_uri, dev.user_code
                );
                client.poll_device_code(&dev, role.into()).await?
            };
            println!("Signed in as {} ({})", acc.username, acc.mc_uuid);
            AccountStore::update(&paths.accounts_file(), |s| s.upsert(acc))?;
        }
        AccountAction::AddOffline { username, role } => {
            let acc = Account::new_offline(username, role.into());
            let added = format!("Added offline account {} ({})", acc.username, acc.id);
            AccountStore::update(&paths.accounts_file(), |s| s.upsert(acc))?;
            println!("{added}");
        }
        AccountAction::ImportFleetBots {
            pairing_file,
            server,
        } => {
            let result = import_fleet_bots(&paths.accounts_file(), &pairing_file, &server)?;
            println!("{result}");
        }
        AccountAction::Refresh { username_or_id } => {
            let acc = resolve_account_or_err(&store, &username_or_id)?.clone();
            let client = MsaAuthClient::new(&settings.msa_client_id);
            let refreshed = client.refresh_account(&acc).await?;
            AccountStore::save_refreshed(&paths.accounts_file(), &refreshed)?;
            println!("Refreshed token for {}", refreshed.username);
        }
        AccountAction::Remove { username_or_id } => {
            let id = resolve_account_or_err(&store, &username_or_id)?.id.clone();
            AccountStore::update(&paths.accounts_file(), |s| s.remove(&id))?;
            println!("Removed account {id}");
        }
    }
    Ok(())
}
