use anyhow::Result;
use mub_core::{Account, AccountRole, MsaAuthClient};
use serde_json::{Value, json};

use super::{parse_role, req_str, resolve_account};
use crate::mcp::McpState;

pub fn list_accounts(state: &McpState, args: Value) -> Result<Value> {
    let role_filter = args
        .get("role")
        .and_then(|v| v.as_str())
        .map(parse_role)
        .transpose()?;
    let store = state.load_accounts()?;
    let list: Vec<Value> = store
        .accounts
        .iter()
        .filter(|a| role_filter.is_none_or(|r| a.role == r))
        .map(|a| {
            json!({
                "id": a.id,
                "username": a.username,
                "mc_uuid": a.mc_uuid,
                "role": a.role,
                "type": if a.is_msa() { "msa" } else { "offline" },
                "token_valid": a.is_token_valid(),
            })
        })
        .collect();
    Ok(json!({ "accounts": list }))
}

pub fn add_offline_account(state: &McpState, args: Value) -> Result<Value> {
    let username = req_str(&args, "username")?;
    let role = args
        .get("role")
        .and_then(|v| v.as_str())
        .map(parse_role)
        .transpose()?
        .unwrap_or(AccountRole::Bot);
    let mut store = state.load_accounts()?;
    let acc = Account::new_offline(&username, role);
    let id = acc.id.clone();
    store.upsert(acc);
    state.save_accounts(&store)?;
    Ok(json!({ "id": id, "username": username, "role": role, "type": "offline" }))
}

pub fn remove_account(state: &McpState, args: Value) -> Result<Value> {
    let target = req_str(&args, "account")?;
    let mut store = state.load_accounts()?;
    let id = resolve_account(&store, &target)?.id.clone();
    let removed = store.remove(&id);
    state.save_accounts(&store)?;
    Ok(json!({ "removed": removed.map(|a| json!({ "id": a.id, "username": a.username })) }))
}

pub async fn start_msa_device_login(state: &McpState) -> Result<Value> {
    let settings = state.load_settings()?;
    let client = MsaAuthClient::new(&settings.msa_client_id);
    let dc = client.request_device_code().await?;
    Ok(json!({
        "verification_uri": dc.verification_uri,
        "user_code": dc.user_code,
        "device_code": dc.device_code,
        "expires_in": dc.expires_in,
        "interval": dc.interval,
        "message": dc.message
    }))
}

pub async fn complete_msa_device_login(state: &McpState, args: Value) -> Result<Value> {
    let device_code = req_str(&args, "device_code")?;
    let interval = args.get("interval").and_then(|v| v.as_u64()).unwrap_or(5);
    let expires_in = args
        .get("expires_in")
        .and_then(|v| v.as_u64())
        .unwrap_or(900);
    let role = args
        .get("role")
        .and_then(|v| v.as_str())
        .map(parse_role)
        .transpose()?
        .unwrap_or(AccountRole::Bot);
    let settings = state.load_settings()?;
    let client = MsaAuthClient::new(&settings.msa_client_id);
    let dev = mub_core::DeviceCodeResponse {
        device_code,
        user_code: String::new(),
        verification_uri: String::new(),
        expires_in,
        interval,
        message: None,
    };
    let acc = client.poll_device_code(&dev, role).await?;
    let mut store = state.load_accounts()?;
    let summary = json!({
        "id": acc.id,
        "username": acc.username,
        "mc_uuid": acc.mc_uuid,
        "role": acc.role
    });
    store.upsert(acc);
    state.save_accounts(&store)?;
    Ok(summary)
}
