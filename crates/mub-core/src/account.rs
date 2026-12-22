use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{MubError, Result};
use crate::store_file::FileLock;

/// Default Azure AD public client ID placeholder (users can override in settings).
pub const DEFAULT_MSA_CLIENT_ID: &str = "00000000402b5328";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountRole {
    Player,
    Bot,
}

impl std::fmt::Display for AccountRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AccountRole::Player => write!(f, "Player"),
            AccountRole::Bot => write!(f, "Bot"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub username: String,
    pub mc_uuid: String,
    pub role: AccountRole,
    #[serde(default)]
    pub tags: Vec<String>,
    pub msa_refresh_token: Option<String>,
    pub mc_access_token: Option<String>,
    pub mc_token_expires_at: Option<DateTime<Utc>>,
    pub added_at: DateTime<Utc>,
    /// `host:port` of the one server that admits this account as a Fleet bot, without Microsoft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_server: Option<String>,
}

impl Account {
    pub fn new_offline(username: impl Into<String>, role: AccountRole) -> Self {
        let username = username.into();
        let id = Uuid::new_v4().to_string();
        let mc_uuid = Uuid::new_v4().simple().to_string();
        Self {
            id,
            username,
            mc_uuid,
            role,
            tags: Vec::new(),
            msa_refresh_token: None,
            mc_access_token: None,
            mc_token_expires_at: None,
            added_at: Utc::now(),
            fleet_server: None,
        }
    }

    pub fn is_token_valid(&self) -> bool {
        match (&self.mc_access_token, self.mc_token_expires_at) {
            (Some(_), Some(exp)) => exp > Utc::now() + chrono::Duration::minutes(5),
            _ => false,
        }
    }

    pub fn needs_proactive_refresh(&self, min_remaining: chrono::Duration) -> bool {
        if !self.is_msa() {
            return false;
        }
        match (&self.mc_access_token, self.mc_token_expires_at) {
            (Some(_), Some(exp)) => exp <= Utc::now() + min_remaining,
            _ => true,
        }
    }

    pub fn is_msa(&self) -> bool {
        self.msa_refresh_token.is_some()
    }

    pub fn is_fleet_bot(&self) -> bool {
        self.fleet_server.is_some()
    }

    pub fn kind_label(&self) -> &'static str {
        if self.is_msa() {
            "MSA"
        } else if self.is_fleet_bot() {
            "Fleet"
        } else {
            "Offline"
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AccountStore {
    pub accounts: Vec<Account>,
}

impl AccountStore {
    pub fn load(path: &Path) -> Result<Self> {
        crate::store_file::load(path)
    }

    /// Whole-file write, only for use inside [`AccountStore::update`]: several programs and tasks
    /// change this file, so writing a copy loaded earlier would undo their changes.
    pub(crate) fn save(&self, path: &Path) -> Result<()> {
        crate::store_file::save(path, self)
    }

    /// Change the accounts file: lock it, load the current contents, apply `change`, save.
    /// Nothing is written if the file cannot be read. Returns the saved store and `change`'s result.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut Self) -> T) -> Result<(Self, T)> {
        let _lock = FileLock::acquire(path)?;
        let mut store = Self::load(path)?;
        let out = change(&mut store);
        store.save(path)?;
        Ok((store, out))
    }

    /// Store the new login of an account after a token refresh, leaving everything else as it is
    /// in the file. An account that was removed in the meantime is not added back.
    pub fn save_refreshed(path: &Path, refreshed: &Account) -> Result<Self> {
        let (store, ()) = Self::update(path, |store| {
            if let Some(acc) = store.get_mut(&refreshed.id) {
                acc.username = refreshed.username.clone();
                acc.mc_uuid = refreshed.mc_uuid.clone();
                acc.msa_refresh_token = refreshed.msa_refresh_token.clone();
                acc.mc_access_token = refreshed.mc_access_token.clone();
                acc.mc_token_expires_at = refreshed.mc_token_expires_at;
            }
        })?;
        Ok(store)
    }

    pub fn get(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.id == id)
    }

    pub fn find_by_username(&self, username: &str) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|a| a.username.eq_ignore_ascii_case(username))
    }

    pub fn resolve(&self, id_or_name: &str) -> Option<&Account> {
        self.get(id_or_name)
            .or_else(|| self.find_by_username(id_or_name))
    }

    pub fn resolve_mut(&mut self, id_or_name: &str) -> Option<&mut Account> {
        if let Some(idx) = self
            .accounts
            .iter()
            .position(|a| a.id == id_or_name || a.username.eq_ignore_ascii_case(id_or_name))
        {
            Some(&mut self.accounts[idx])
        } else {
            None
        }
    }

    /// Ensure an account's Minecraft token is valid (or within `proactive_hours` of expiry
    /// when `Some`), refreshing via MSA if needed and returning `(account, was_refreshed)`.
    pub async fn ensure_fresh_account(
        &mut self,
        account_id: &str,
        msa_client_id: &str,
        proactive_hours: Option<i64>,
    ) -> Result<(Account, bool)> {
        let acc = self
            .get(account_id)
            .cloned()
            .ok_or_else(|| MubError::AccountNotFound(account_id.to_string()))?;

        if !acc.is_msa() {
            return Ok((acc, false));
        }

        let needs_refresh = if !acc.is_token_valid() {
            true
        } else if let Some(hours) = proactive_hours {
            acc.needs_proactive_refresh(chrono::Duration::hours(hours))
        } else {
            false
        };

        if !needs_refresh {
            return Ok((acc, false));
        }

        let client = MsaAuthClient::new(msa_client_id);
        let refreshed = client.refresh_account(&acc).await?;
        self.upsert(refreshed.clone());
        Ok((refreshed, true))
    }

    pub fn upsert(&mut self, account: Account) {
        if let Some(existing) = self
            .accounts
            .iter_mut()
            .find(|a| a.mc_uuid == account.mc_uuid || a.id == account.id)
        {
            *existing = account;
        } else {
            self.accounts.push(account);
        }
    }

    pub fn remove(&mut self, id: &str) -> Option<Account> {
        if let Some(idx) = self.accounts.iter().position(|a| a.id == id) {
            Some(self.accounts.remove(idx))
        } else {
            None
        }
    }
}

/// Response from Microsoft's OAuth2 device code endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MsaTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MsaErrorResponse {
    error: String,
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct XblResponse {
    #[serde(rename = "Token")]
    token: String,
    #[serde(rename = "DisplayClaims")]
    display_claims: XblDisplayClaims,
}

#[derive(Debug, Deserialize)]
struct XblDisplayClaims {
    xui: Vec<XblXui>,
}

#[derive(Debug, Deserialize)]
struct XblXui {
    uhs: String,
}

#[derive(Debug, Deserialize)]
struct McAuthResponse {
    access_token: String,
    expires_in: i64,
}

#[derive(Debug, Deserialize)]
struct McProfileResponse {
    id: String,
    name: String,
}

/// Handles Microsoft -> Xbox Live -> XSTS -> Minecraft Services authentication.
pub struct MsaAuthClient {
    http: Client,
    client_id: String,
}

const LIVE_REDIRECT_URI: &str = "https://login.live.com/oauth20_desktop.srf";
const LIVE_SCOPE: &str = "XboxLive.signin offline_access";

impl MsaAuthClient {
    pub fn new(client_id: impl Into<String>) -> Self {
        Self {
            http: crate::http::api_client().unwrap_or_else(|_| Client::new()),
            client_id: client_id.into(),
        }
    }

    pub fn uses_live_flow(&self) -> bool {
        self.client_id == DEFAULT_MSA_CLIENT_ID
    }

    /// Browser authorization URL for the default Minecraft client ID (`login.live.com`).
    pub fn live_authorize_url() -> String {
        format!(
            "https://login.live.com/oauth20_authorize.srf?client_id={DEFAULT_MSA_CLIENT_ID}&response_type=code&redirect_uri=https%3A%2F%2Flogin.live.com%2Foauth20_desktop.srf&scope=XboxLive.signin%20offline_access"
        )
    }

    /// Exchange a pasted redirect URL (`https://login.live.com/oauth20_desktop.srf?code=...`)
    /// or raw authorization code for a Minecraft account.
    pub async fn exchange_live_code(
        &self,
        code_or_url: &str,
        role: AccountRole,
    ) -> Result<Account> {
        let code = extract_auth_code(code_or_url).ok_or_else(|| {
            MubError::Auth("Could not find '?code=...' in the pasted URL or code string.".into())
        })?;

        let resp = self
            .http
            .post("https://login.live.com/oauth20_token.srf")
            .form(&[
                ("client_id", DEFAULT_MSA_CLIENT_ID),
                ("code", code.as_str()),
                ("grant_type", "authorization_code"),
                ("redirect_uri", LIVE_REDIRECT_URI),
            ])
            .send()
            .await?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MubError::Auth(format!(
                "Live token exchange failed: {text}"
            )));
        }

        let msa: MsaTokenResponse = resp.json().await?;
        self.complete_mc_auth(&msa.access_token, msa.refresh_token, role, None)
            .await
    }

    /// Step 1: Request a device code for the user to sign in via browser.
    pub async fn request_device_code(&self) -> Result<DeviceCodeResponse> {
        let resp = self
            .http
            .post("https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode")
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("scope", "XboxLive.signin offline_access"),
            ])
            .send()
            .await?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MubError::Auth(format!(
                "Device code request failed: {text}"
            )));
        }

        Ok(resp.json().await?)
    }

    /// Step 2: Poll until the user completes authentication in their browser.
    pub async fn poll_device_code(
        &self,
        device: &DeviceCodeResponse,
        role: AccountRole,
    ) -> Result<Account> {
        let deadline = std::time::Instant::now() + Duration::from_secs(device.expires_in);
        let interval = Duration::from_secs(device.interval.max(2));

        loop {
            if std::time::Instant::now() >= deadline {
                return Err(MubError::Auth(
                    "Device code expired before sign-in completed".into(),
                ));
            }

            tokio::time::sleep(interval).await;

            let resp = self
                .http
                .post("https://login.microsoftonline.com/consumers/oauth2/v2.0/token")
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", self.client_id.as_str()),
                    ("device_code", device.device_code.as_str()),
                ])
                .send()
                .await?;

            if resp.status().is_success() {
                let msa: MsaTokenResponse = resp.json().await?;
                return self
                    .complete_mc_auth(&msa.access_token, msa.refresh_token, role, None)
                    .await;
            }

            let err: MsaErrorResponse = resp.json().await?;
            match err.error.as_str() {
                "authorization_pending" | "slow_down" => continue,
                _ => {
                    return Err(MubError::Auth(format!(
                        "MSA token polling failed ({}): {}",
                        err.error,
                        err.error_description.unwrap_or_default()
                    )));
                }
            }
        }
    }

    /// Refresh an existing MSA account's Minecraft access token using its refresh token.
    pub async fn refresh_account(&self, account: &Account) -> Result<Account> {
        let refresh_token = account
            .msa_refresh_token
            .as_deref()
            .ok_or_else(|| MubError::Auth("Account has no MSA refresh token".into()))?;

        let (token_url, form) = if self.uses_live_flow() {
            (
                "https://login.live.com/oauth20_token.srf",
                vec![
                    ("client_id", DEFAULT_MSA_CLIENT_ID),
                    ("refresh_token", refresh_token),
                    ("grant_type", "refresh_token"),
                    ("redirect_uri", LIVE_REDIRECT_URI),
                    ("scope", LIVE_SCOPE),
                ],
            )
        } else {
            (
                "https://login.microsoftonline.com/consumers/oauth2/v2.0/token",
                vec![
                    ("grant_type", "refresh_token"),
                    ("client_id", self.client_id.as_str()),
                    ("refresh_token", refresh_token),
                    ("scope", "XboxLive.signin offline_access"),
                ],
            )
        };

        let resp = self.http.post(token_url).form(&form).send().await?;

        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MubError::Auth(format!("MSA refresh failed: {text}")));
        }

        let msa: MsaTokenResponse = resp.json().await?;
        let next_refresh = msa
            .refresh_token
            .or_else(|| account.msa_refresh_token.clone());

        self.complete_mc_auth(&msa.access_token, next_refresh, account.role, Some(account))
            .await
    }

    async fn complete_mc_auth(
        &self,
        msa_access_token: &str,
        msa_refresh_token: Option<String>,
        role: AccountRole,
        existing: Option<&Account>,
    ) -> Result<Account> {
        let rps_ticket = format!("d={msa_access_token}");
        // 1. Xbox Live
        let xbl_resp = self
            .http
            .post("https://user.auth.xboxlive.com/user/authenticate")
            .json(&serde_json::json!({
                "Properties": {
                    "AuthMethod": "RPS",
                    "SiteName": "user.auth.xboxlive.com",
                    "RpsTicket": rps_ticket
                },
                "RelyingParty": "http://auth.xboxlive.com",
                "TokenType": "JWT"
            }))
            .send()
            .await?;

        if !xbl_resp.status().is_success() {
            let text = xbl_resp.text().await.unwrap_or_default();
            return Err(MubError::Auth(format!("Xbox Live auth failed: {text}")));
        }
        let xbl: XblResponse = xbl_resp.json().await?;
        let uhs = xbl
            .display_claims
            .xui
            .first()
            .map(|x| x.uhs.clone())
            .ok_or_else(|| MubError::Auth("Missing Xbox user hash (uhs)".into()))?;

        // 2. XSTS
        let xsts_resp = self
            .http
            .post("https://xsts.auth.xboxlive.com/xsts/authorize")
            .json(&serde_json::json!({
                "Properties": {
                    "SandboxId": "RETAIL",
                    "UserTokens": [xbl.token]
                },
                "RelyingParty": "rp://api.minecraftservices.com/",
                "TokenType": "JWT"
            }))
            .send()
            .await?;

        if !xsts_resp.status().is_success() {
            let text = xsts_resp.text().await.unwrap_or_default();
            return Err(MubError::Auth(format!("XSTS auth failed: {text}")));
        }
        let xsts: XblResponse = xsts_resp.json().await?;

        // 3. Minecraft Services login_with_xbox
        let mc_resp = self
            .http
            .post("https://api.minecraftservices.com/authentication/login_with_xbox")
            .json(&serde_json::json!({
                "identityToken": format!("XBL3.0 x={uhs};{}", xsts.token)
            }))
            .send()
            .await?;

        if !mc_resp.status().is_success() {
            let text = mc_resp.text().await.unwrap_or_default();
            return Err(MubError::Auth(format!(
                "Minecraft login_with_xbox failed: {text}"
            )));
        }
        let mc_auth: McAuthResponse = mc_resp.json().await?;

        // 4. Fetch Minecraft Profile (UUID + Username)
        let profile_resp = self
            .http
            .get("https://api.minecraftservices.com/minecraft/profile")
            .bearer_auth(&mc_auth.access_token)
            .send()
            .await?;

        if !profile_resp.status().is_success() {
            let text = profile_resp.text().await.unwrap_or_default();
            return Err(MubError::Auth(format!(
                "Failed to fetch Minecraft profile (does this account own Minecraft?): {text}"
            )));
        }
        let profile: McProfileResponse = profile_resp.json().await?;

        Ok(Account {
            id: existing
                .map(|a| a.id.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            username: profile.name,
            mc_uuid: profile.id,
            role,
            tags: existing.map(|a| a.tags.clone()).unwrap_or_default(),
            msa_refresh_token,
            mc_access_token: Some(mc_auth.access_token),
            mc_token_expires_at: Some(Utc::now() + chrono::Duration::seconds(mc_auth.expires_in)),
            added_at: existing.map(|a| a.added_at).unwrap_or_else(Utc::now),
            fleet_server: None,
        })
    }
}

fn extract_auth_code(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = if let Some(idx) = trimmed.find("code=") {
        let rest = &trimmed[idx + 5..];
        rest.split(['&', '#']).next().unwrap_or(rest).trim()
    } else if !trimmed.contains("://") {
        trimmed
    } else {
        return None;
    };
    if raw.is_empty() {
        return None;
    }
    Some(percent_decode(raw))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod store_tests {
    use super::*;

    fn temp_file() -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!("mub-accounts-{}", Uuid::new_v4()))
            .join("accounts.json")
    }

    fn msa(name: &str) -> Account {
        let mut acc = Account::new_offline(name, AccountRole::Bot);
        acc.msa_refresh_token = Some("old".into());
        acc
    }

    #[test]
    fn simultaneous_refreshes_keep_every_new_token() {
        let file = temp_file();
        let accounts: Vec<Account> = (0..16).map(|i| msa(&format!("Bot{i}"))).collect();
        AccountStore::update(&file, |s| s.accounts = accounts.clone()).unwrap();

        std::thread::scope(|scope| {
            for acc in &accounts {
                let file = &file;
                scope.spawn(move || {
                    let mut fresh = acc.clone();
                    fresh.msa_refresh_token = Some(format!("new-{}", acc.username));
                    AccountStore::save_refreshed(file, &fresh).unwrap();
                });
            }
        });

        let stored = AccountStore::load(&file).unwrap();
        assert_eq!(stored.accounts.len(), accounts.len());
        for acc in &stored.accounts {
            assert_eq!(
                acc.msa_refresh_token,
                Some(format!("new-{}", acc.username)),
                "token of {} was overwritten",
                acc.username
            );
        }
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn a_damaged_accounts_file_is_never_overwritten() {
        let file = temp_file();
        let (a, b) = (msa("A"), msa("B"));
        AccountStore::update(&file, |s| s.accounts = vec![a.clone(), b]).unwrap();
        let mut damaged = std::fs::read_to_string(&file).unwrap();
        damaged.truncate(damaged.len() - 5);
        std::fs::write(&file, &damaged).unwrap();

        assert!(AccountStore::save_refreshed(&file, &a).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), damaged);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn saving_a_refresh_keeps_edits_and_removals_made_meanwhile() {
        let file = temp_file();
        let (a, b) = (msa("A"), msa("B"));
        AccountStore::update(&file, |s| s.accounts = vec![a.clone(), b.clone()]).unwrap();
        // While both refreshes are under way, A gets a tag and B is removed.
        AccountStore::update(&file, |s| {
            s.get_mut(&a.id).unwrap().tags.push("farm".into());
            s.remove(&b.id);
        })
        .unwrap();

        let fresh = |acc: &Account| Account {
            msa_refresh_token: Some("new".into()),
            ..acc.clone()
        };
        AccountStore::save_refreshed(&file, &fresh(&a)).unwrap();
        let stored = AccountStore::save_refreshed(&file, &fresh(&b)).unwrap();
        assert_eq!(stored.accounts.len(), 1);
        assert_eq!(stored.accounts[0].tags, ["farm"]);
        assert_eq!(stored.accounts[0].msa_refresh_token.as_deref(), Some("new"));
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }
}
