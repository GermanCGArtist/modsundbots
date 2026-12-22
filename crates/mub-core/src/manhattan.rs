use std::path::Path;

use anyhow::{Context, Result};
use manhattan_engine::crypto::parse_mc_uuid;
use manhattan_engine::{
    BotIdentity, BotRunConfig, EngineMode, ManhattanManager, parse_server_addr,
};
use serde::{Deserialize, Serialize};

use crate::account::{Account, AccountStore};
use crate::fs_util::atomic_write_json;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ManhattanSettings {
    pub view_radius: u8,
    pub view_fps: u16,
    pub view_background: u16,
    pub server_addr: String,
    pub mode: EngineMode,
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

pub fn account_to_bot_identity(account: &Account) -> Result<BotIdentity> {
    if account.is_msa() {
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
    let identity = account_to_bot_identity(&fresh)?;
    let cfg = BotRunConfig {
        host,
        port,
        identity,
        mode: launch.mode,
        tags: launch.tags,
    };
    manager.start_bot(&fresh.id, cfg, rt)?;
    Ok(fresh)
}
