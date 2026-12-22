pub mod handlers;
pub mod protocol;
pub mod tools;

use anyhow::Result;
use mub_archive::ArchiveRepoStore;
use mub_core::{
    AccountStore, AppPaths, BotCollectionStore, InstanceManager, LauncherSettings, ProfileStore,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use self::handlers::call_tool;
use self::protocol::{
    JsonRpcError, JsonRpcRequest, JsonRpcResponse, PROTOCOL_VERSION, write_json_line,
};
use self::tools::tool_definitions;

pub struct McpState {
    pub paths: AppPaths,
    pub manager: InstanceManager,
}

impl McpState {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            manager: InstanceManager::new(),
        }
    }

    pub fn load_settings(&self) -> Result<LauncherSettings> {
        Ok(LauncherSettings::load(&self.paths.settings_file())?)
    }

    pub fn load_accounts(&self) -> Result<AccountStore> {
        Ok(AccountStore::load(&self.paths.accounts_file())?)
    }

    pub fn update_accounts<T>(&self, change: impl FnOnce(&mut AccountStore) -> T) -> Result<T> {
        Ok(AccountStore::update(&self.paths.accounts_file(), change)?.1)
    }

    pub fn load_profiles(&self) -> Result<ProfileStore> {
        Ok(ProfileStore::load(&self.paths.profiles_file())?)
    }

    pub fn save_profiles(&self, store: &ProfileStore) -> Result<()> {
        Ok(store.save(&self.paths.profiles_file())?)
    }

    pub fn load_collections(&self) -> Result<BotCollectionStore> {
        Ok(BotCollectionStore::load(&self.paths.collections_file())?)
    }

    pub fn save_collections(&self, store: &BotCollectionStore) -> Result<()> {
        Ok(store.save(&self.paths.collections_file())?)
    }

    pub fn load_archives(&self) -> Result<ArchiveRepoStore> {
        Ok(ArchiveRepoStore::load(&self.paths.archives_file())?)
    }
}

pub async fn run_mcp_server() -> Result<()> {
    let paths = AppPaths::default_root()?;
    paths.ensure_dirs()?;
    let state = McpState::new(paths);
    let _ = state.manager.adopt_running(&state.paths).await;

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                let err_resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("Parse error: {e}"),
                    }),
                };
                write_json_line(&mut stdout, &err_resp).await?;
                continue;
            }
        };

        if let Some(resp) = handle_request(&state, req).await {
            write_json_line(&mut stdout, &resp).await?;
        }
    }

    Ok(())
}

pub async fn handle_request(state: &McpState, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
    // Notifications have no id and expect no response.
    let id = req.id?;

    match req.method.as_str() {
        "initialize" => Some(JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "modsundbots-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            error: None,
        }),
        "ping" => Some(JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({})),
            error: None,
        }),
        "tools/list" => Some(JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({ "tools": tool_definitions() })),
            error: None,
        }),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            let call_res = call_tool(state, name, args).await;
            let result = match call_res {
                Ok(val) => {
                    let text = if let Some(s) = val.as_str() {
                        s.to_string()
                    } else {
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
                    };
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "isError": false
                    })
                }
                Err(e) => json!({
                    "content": [{ "type": "text", "text": format!("Error: {e:#}") }],
                    "isError": true
                }),
            };

            Some(JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            })
        }
        other => Some(JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("Method not found: {other}"),
            }),
        }),
    }
}
