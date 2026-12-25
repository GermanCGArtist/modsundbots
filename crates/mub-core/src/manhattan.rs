use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use manhattan_engine::crypto::parse_mc_uuid;
use manhattan_engine::{
    BotIdentity, BotRunConfig, EngineMode, IdentityRefresh, ManhattanManager, parse_server_addr,
};
use serde::{Deserialize, Serialize};

use crate::account::{Account, AccountStore, MsaAuthClient};
use crate::fleet_bots::fleet_secret;
use crate::fs_util::atomic_write_json;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ManhattanSettings {
    pub view_radius: u8,
    pub view_fps: u16,
    pub view_background: u16,
    pub server_addr: String,
    pub mode: EngineMode,
    /// Bots dig, place and move faster than a normal client can.
    pub fast_mode: bool,
    pub tags: String,
    pub selected_accounts: Vec<String>,
    pub draft_name: String,
    pub draft_corners: [[i32; 3]; 2],
    pub draft_grid_size: i32,
    pub draft_workers: u32,
    /// `"builtin"` or `"build:<short_sha>"` for a cached upstream GitHub build.
    pub engine_source: String,
    pub gh_repo: String,
    pub gh_branch: String,
}

impl Default for ManhattanSettings {
    fn default() -> Self {
        Self {
            view_radius: 4,
            view_fps: 30,
            view_background: 10,
            server_addr: "127.0.0.1:25565".to_string(),
            mode: EngineMode::Worker,
            fast_mode: true,
            tags: "mub".to_string(),
            selected_accounts: Vec::new(),
            draft_name: "Excavation".to_string(),
            draft_corners: [[0, 64, 0], [47, 66, 47]],
            draft_grid_size: 16,
            draft_workers: 4,
            engine_source: "builtin".to_string(),
            gh_repo: crate::manhattan_source::DEFAULT_MANHATTAN_REPO.to_string(),
            gh_branch: crate::manhattan_source::DEFAULT_MANHATTAN_BRANCH.to_string(),
        }
    }
}

impl ManhattanSettings {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        Ok(atomic_write_json(path, self)?)
    }

    pub fn parsed_tags(&self) -> Vec<String> {
        self.tags
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }
}

/// Pause between two bot starts, so they don't crowd at spawn or all load the server at once.
pub const BOT_START_SPACING: std::time::Duration = std::time::Duration::from_millis(1500);

/// `accounts_path` is where the accounts are stored; Fleet bot secrets lie next to it.
pub fn account_to_bot_identity(
    account: &Account,
    server_addr: &str,
    accounts_path: &Path,
) -> Result<BotIdentity> {
    if account.is_fleet_bot() {
        Ok(BotIdentity::Fleet {
            username: account.username.clone(),
            secret: fleet_secret(account, server_addr, accounts_path)?,
        })
    } else if account.is_msa() {
        let uuid = parse_mc_uuid(&account.mc_uuid)?;
        let token = account
            .mc_access_token
            .clone()
            .filter(|t| !t.trim().is_empty())
            .with_context(|| {
                format!(
                    "MSA account '{}' has no active Minecraft access token; refresh it first",
                    account.username
                )
            })?;
        Ok(BotIdentity::Online {
            username: account.username.clone(),
            uuid,
            access_token: token,
        })
    } else {
        Ok(BotIdentity::Offline {
            username: account.username.clone(),
        })
    }
}

/// Gives a reconnecting bot a login that is still valid, refreshing the Microsoft token when it is about
/// to expire. `on_refreshed` stores the new token.
pub fn manhattan_identity_refresh(
    account: Account,
    msa_client_id: String,
    server_addr: String,
    accounts_path: PathBuf,
    on_refreshed: impl Fn(Account) + Send + Sync + 'static,
) -> IdentityRefresh {
    let last = Arc::new(Mutex::new(account));
    let on_refreshed = Arc::new(on_refreshed);
    Arc::new(move || {
        let (last, on_refreshed) = (Arc::clone(&last), Arc::clone(&on_refreshed));
        let (client_id, path) = (msa_client_id.clone(), accounts_path.clone());
        let server = server_addr.clone();
        Box::pin(async move {
            let mut acc = last.lock().unwrap().clone();
            // The launcher may have refreshed the account since; the newer token wins.
            if let Ok(store) = AccountStore::load(&path)
                && let Some(stored) = store.get(&acc.id)
                && stored.mc_token_expires_at > acc.mc_token_expires_at
            {
                acc = stored.clone();
            }
            if acc.needs_proactive_refresh(chrono::Duration::hours(1)) {
                acc = MsaAuthClient::new(&client_id).refresh_account(&acc).await?;
                on_refreshed(acc.clone());
            }
            *last.lock().unwrap() = acc.clone();
            account_to_bot_identity(&acc, &server, &path)
        })
    })
}

pub struct ManhattanBotLaunch<'a> {
    pub account_id: &'a str,
    pub msa_client_id: &'a str,
    pub server_addr: &'a str,
    pub mode: EngineMode,
    pub tags: Vec<String>,
}

pub async fn start_manhattan_bot_with_account(
    manager: &ManhattanManager,
    accounts: &mut AccountStore,
    accounts_path: &Path,
    launch: ManhattanBotLaunch<'_>,
    rt: &tokio::runtime::Handle,
) -> Result<Account> {
    let (host, port) = parse_server_addr(launch.server_addr)?;
    let (fresh, refreshed) = accounts
        .ensure_fresh_account(launch.account_id, launch.msa_client_id, Some(1))
        .await?;
    if refreshed && let Err(e) = AccountStore::save_refreshed(accounts_path, &fresh) {
        tracing::warn!(error = %e, account = %fresh.username, "Failed saving refreshed token");
    }
    let identity = account_to_bot_identity(&fresh, launch.server_addr, accounts_path)?;
    let cfg = BotRunConfig {
        host,
        port,
        identity,
        mode: launch.mode,
        tags: launch.tags,
    };
    let path = accounts_path.to_path_buf();
    let refresh = manhattan_identity_refresh(
        fresh.clone(),
        launch.msa_client_id.to_owned(),
        launch.server_addr.to_owned(),
        accounts_path.to_path_buf(),
        move |acc| {
            // Several bots can refresh at once; each must keep the others' new tokens.
            static SAVE: Mutex<()> = Mutex::new(());
            let _guard = SAVE.lock().unwrap_or_else(|e| e.into_inner());
            let saved = AccountStore::load(&path).and_then(|mut store| {
                store.upsert(acc);
                store.save(&path)
            });
            if let Err(e) = saved {
                tracing::warn!(error = %e, "Failed saving refreshed token");
            }
        },
    );
    manager.start_bot_with_refresh(&fresh.id, cfg, Some(refresh), rt)?;
    Ok(fresh)
}

#[cfg(test)]
mod tests {
    use super::ManhattanSettings;

    #[test]
    fn fast_mode_is_on_for_older_settings_and_is_kept() {
        let old: ManhattanSettings = serde_json::from_str(r#"{"tags":"mub"}"#).unwrap();
        assert!(old.fast_mode);
        let off = ManhattanSettings {
            fast_mode: false,
            ..old
        };
        let raw = serde_json::to_string(&off).unwrap();
        assert!(
            !serde_json::from_str::<ManhattanSettings>(&raw)
                .unwrap()
                .fast_mode
        );
    }
}
