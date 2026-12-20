use anyhow::{Context, Result, bail};
use mub_core::{
    PowerSignal, ProviderKind, PterodactylClient, ServerProvider, ServerProviderConfig,
    ServerProviderStore,
};
use serde_json::{Value, json};

use super::req_str;
use crate::mcp::McpState;

fn resolve_client(
    state: &McpState,
    args: &Value,
) -> Result<(ServerProviderConfig, PterodactylClient)> {
    let provider_q = req_str(args, "provider")?;
    let store = ServerProviderStore::load(&state.paths.server_providers_file())?;
    let cfg = store
        .resolve(&provider_q)
        .cloned()
        .with_context(|| format!("Server provider '{provider_q}' not found"))?;
    if !cfg.kind.supports_api() {
        bail!(
            "Provider '{}' is a browser bookmark without API access.",
            cfg.name
        );
    }
    let override_key = args.get("api_key").and_then(Value::as_str);
    let key = cfg.resolve_api_key(override_key).with_context(|| {
        format!(
            "No API key configured for '{}'. Supply api_key or save one in the provider config.",
            cfg.name
        )
    })?;
    let client = PterodactylClient::new(&cfg.panel_url, key)?;
    Ok((cfg, client))
}

pub fn list_server_providers(state: &McpState) -> Result<Value> {
    let store = ServerProviderStore::load(&state.paths.server_providers_file())?;
    Ok(json!({ "providers": store.summaries() }))
}

pub fn add_server_provider(state: &McpState, args: Value) -> Result<Value> {
    let name = req_str(&args, "name")?;
    let url = req_str(&args, "panel_url")?;
    let kind = match args
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("pterodactyl")
        .to_ascii_lowercase()
        .as_str()
    {
        "pterodactyl" => ProviderKind::Pterodactyl,
        "bookmark" => ProviderKind::Bookmark,
        other => bail!("Invalid kind '{other}'. Expected 'pterodactyl' or 'bookmark'."),
    };
    let remember = args
        .get("remember_api_key")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let api_key = args
        .get("api_key")
        .and_then(Value::as_str)
        .map(String::from);
    let notes = args.get("notes").and_then(Value::as_str).map(String::from);

    let mut store = ServerProviderStore::load(&state.paths.server_providers_file())?;
    let cfg = ServerProviderConfig::new(name, kind, url, remember, api_key, notes)?;
    let summary = cfg.summary();
    store.upsert(cfg);
    store.save(&state.paths.server_providers_file())?;
    Ok(json!({ "provider": summary }))
}

pub fn remove_server_provider(state: &McpState, args: Value) -> Result<Value> {
    let query = req_str(&args, "provider")?;
    let mut store = ServerProviderStore::load(&state.paths.server_providers_file())?;
    let removed = store
        .remove(&query)
        .with_context(|| format!("Server provider '{query}' not found"))?;
    store.save(&state.paths.server_providers_file())?;
    Ok(json!({ "removed": removed.summary() }))
}

pub async fn list_remote_servers(state: &McpState, args: Value) -> Result<Value> {
    let (cfg, client) = resolve_client(state, &args)?;
    let servers = client.list_servers().await?;
    Ok(json!({ "provider": cfg.name, "servers": servers }))
}

pub async fn get_remote_server_status(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let resources = client.get_resources(&server).await?;
    Ok(json!({ "server": server, "resources": resources }))
}

pub async fn send_remote_server_power(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let sig_str = req_str(&args, "signal")?;
    let signal = match sig_str.to_ascii_lowercase().as_str() {
        "start" => PowerSignal::Start,
        "stop" => PowerSignal::Stop,
        "restart" => PowerSignal::Restart,
        "kill" => PowerSignal::Kill,
        other => bail!("Invalid signal '{other}'. Expected start, stop, restart, or kill."),
    };
    client.send_power(&server, signal).await?;
    Ok(json!({ "ok": true, "server": server, "signal": signal.as_str() }))
}

pub async fn send_remote_server_command(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let command = req_str(&args, "command")?;
    client.send_command(&server, &command).await?;
    Ok(json!({ "ok": true, "server": server, "command": command }))
}

pub async fn list_remote_files(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let directory = args.get("directory").and_then(Value::as_str).unwrap_or("/");
    let files = client.list_files(&server, directory).await?;
    Ok(json!({ "server": server, "directory": directory, "files": files }))
}

pub async fn read_remote_file(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let file = req_str(&args, "file")?;
    let content = client.read_file(&server, &file).await?;
    Ok(json!({ "server": server, "file": file, "content": content }))
}

pub async fn write_remote_file(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let file = req_str(&args, "file")?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .context("Missing required string parameter 'content'")?;
    client.write_file(&server, &file, content).await?;
    Ok(json!({ "ok": true, "server": server, "file": file }))
}

pub async fn delete_remote_file(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let root = args.get("root").and_then(Value::as_str).unwrap_or("/");
    let files: Vec<String> = args
        .get("files")
        .and_then(Value::as_array)
        .context("Missing required array parameter 'files'")?
        .iter()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    if files.is_empty() {
        bail!("'files' array must not be empty");
    }
    client.delete_files(&server, root, &files).await?;
    Ok(json!({ "ok": true, "server": server, "root": root, "deleted": files }))
}

pub async fn list_remote_backups(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let backups = client.list_backups(&server).await?;
    Ok(json!({ "server": server, "backups": backups }))
}

pub async fn create_remote_backup(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let name = args.get("name").and_then(Value::as_str);
    let is_locked = args
        .get("is_locked")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let backup = client.create_backup(&server, name, is_locked).await?;
    Ok(json!({ "server": server, "backup": backup }))
}

pub async fn restore_remote_backup(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let backup_uuid = req_str(&args, "backup_uuid")?;
    let truncate = args
        .get("truncate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    client
        .restore_backup(&server, &backup_uuid, truncate)
        .await?;
    Ok(json!({ "ok": true, "server": server, "backup_uuid": backup_uuid }))
}

pub async fn delete_remote_backup(state: &McpState, args: Value) -> Result<Value> {
    let (_cfg, client) = resolve_client(state, &args)?;
    let server = req_str(&args, "server")?;
    let backup_uuid = req_str(&args, "backup_uuid")?;
    client.delete_backup(&server, &backup_uuid).await?;
    Ok(json!({ "ok": true, "server": server, "backup_uuid": backup_uuid }))
}
