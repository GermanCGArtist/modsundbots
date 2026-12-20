use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Method, Response, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use crate::error::{MubError, Result};
use crate::http;

use super::{
    ConsoleEvent, PowerSignal, RemoteBackup, RemoteFileEntry, RemoteServerSummary, ServerLimits,
    ServerProvider, ServerResources, ServerState,
};

/// Official Pterodactyl Client API (`ptlc_...`) client.
#[derive(Clone)]
pub struct PterodactylClient {
    base_url: String,
    api_key: String,
    client: Client,
}

impl PterodactylClient {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Result<Self> {
        let base = super::store::normalize_panel_url(&base_url.into())?;
        let key = api_key.into().trim().to_string();
        if key.is_empty() {
            return Err(MubError::ServerProvider(
                "Pterodactyl Client API key is required (generate one under Account -> API Credentials)".into(),
            ));
        }
        Ok(Self {
            base_url: base,
            api_key: key,
            client: http::api_client()?,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn endpoint(&self, path: &str) -> String {
        let path = path.trim_start_matches('/');
        format!("{}/api/client/{path}", self.base_url)
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, self.endpoint(path))
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Accept", "application/json")
    }

    async fn check_response(&self, resp: Response) -> Result<Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let body = resp.text().await.unwrap_or_default();
        let detail = extract_pterodactyl_error(&body);

        let msg = match status {
            StatusCode::UNAUTHORIZED => {
                "Unauthorized (401): check your Pterodactyl Client API key (ptlc_...)".to_string()
            }
            StatusCode::FORBIDDEN => {
                format!("Forbidden (403): API key lacks permission ({detail})")
            }
            StatusCode::NOT_FOUND => format!("Not found (404): {detail}"),
            StatusCode::TOO_MANY_REQUESTS => {
                let wait = retry_after
                    .map(|r| format!("; retry after {r}s"))
                    .unwrap_or_default();
                format!("Rate limited by panel (429){wait}")
            }
            _ => format!("Panel returned HTTP {status}: {detail}"),
        };
        Err(MubError::ServerProvider(msg))
    }

    /// Fetch the short-lived WebSocket URL and JWT token for a server's console stream.
    pub async fn get_websocket_credentials(&self, server_id: &str) -> Result<(String, String)> {
        let resp = self
            .request(Method::GET, &format!("servers/{server_id}/websocket"))
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let body: PteroDataEnvelope<PteroWebsocketCreds> = resp.json().await?;
        Ok((body.data.socket, body.data.token))
    }

    /// Fetch a signed one-time download URL for a remote file.
    pub async fn file_download_url(&self, server_id: &str, file_path: &str) -> Result<String> {
        let resp = self
            .request(Method::GET, &format!("servers/{server_id}/files/download"))
            .query(&[("file", file_path)])
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let body: PteroObjectEnvelope<PteroSignedUrl> = resp.json().await?;
        Ok(body.attributes.url)
    }

    /// Fetch a signed one-time upload URL for uploading files to a remote directory.
    pub async fn file_upload_url(&self, server_id: &str) -> Result<String> {
        let resp = self
            .request(Method::GET, &format!("servers/{server_id}/files/upload"))
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let body: PteroObjectEnvelope<PteroSignedUrl> = resp.json().await?;
        Ok(body.attributes.url)
    }

    /// Upload local bytes to a remote directory via Pterodactyl's signed upload URL.
    pub async fn upload_file_bytes(
        &self,
        server_id: &str,
        remote_dir: &str,
        filename: &str,
        bytes: Vec<u8>,
    ) -> Result<()> {
        let signed = self.file_upload_url(server_id).await?;
        let sep = if signed.contains('?') { '&' } else { '?' };
        let url = format!("{signed}{sep}directory={}", urlencoding_simple(remote_dir));

        let boundary = format!("----mub-upload-{}", uuid::Uuid::new_v4().simple());
        let mut body = Vec::with_capacity(bytes.len() + 256);
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"files\"; filename=\"{}\"\r\n",
                filename.replace('"', "_")
            )
            .as_bytes(),
        );
        body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
        body.extend_from_slice(&bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let resp = http::download_client()?
            .post(&url)
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }

    /// Connect to a server's live console WebSocket and stream events until cancelled or disconnected.
    pub async fn stream_console(
        &self,
        server_id: &str,
        tx: mpsc::UnboundedSender<ConsoleEvent>,
        mut cancel: watch::Receiver<bool>,
    ) {
        let (socket_url, token) = match self.get_websocket_credentials(server_id).await {
            Ok(creds) => creds,
            Err(e) => {
                let _ = tx.send(ConsoleEvent::Error(e.to_string()));
                let _ = tx.send(ConsoleEvent::Disconnected);
                return;
            }
        };

        let mut req = match socket_url.as_str().into_client_request() {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(ConsoleEvent::Error(format!("Invalid WebSocket URL: {e}")));
                let _ = tx.send(ConsoleEvent::Disconnected);
                return;
            }
        };
        if let Ok(origin) = HeaderValue::from_str(&self.base_url) {
            req.headers_mut().insert("Origin", origin);
        }

        let ws_stream = match connect_async(req).await {
            Ok((stream, _)) => stream,
            Err(e) => {
                let _ = tx.send(ConsoleEvent::Error(format!(
                    "WebSocket connection failed: {e}"
                )));
                let _ = tx.send(ConsoleEvent::Disconnected);
                return;
            }
        };

        let (mut write, mut read) = ws_stream.split();
        let auth_payload = json!({ "event": "auth", "args": [token] }).to_string();
        if let Err(e) = write.send(Message::Text(auth_payload.into())).await {
            let _ = tx.send(ConsoleEvent::Error(format!("WebSocket auth failed: {e}")));
            let _ = tx.send(ConsoleEvent::Disconnected);
            return;
        }
        let _ = tx.send(ConsoleEvent::Connected);
        let _ = write
            .send(Message::Text(
                json!({ "event": "send logs", "args": [null] })
                    .to_string()
                    .into(),
            ))
            .await;

        loop {
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        let _ = write.send(Message::Close(None)).await;
                        break;
                    }
                }
                msg = read.next() => {
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                                continue;
                            };
                            let event = val.get("event").and_then(Value::as_str).unwrap_or("");
                            match event {
                                "console output" => {
                                    if let Some(arr) = val.get("args").and_then(Value::as_array) {
                                        for item in arr {
                                            if let Some(line) = item.as_str() {
                                                let _ = tx.send(ConsoleEvent::Output(
                                                    strip_ansi_codes(line),
                                                ));
                                            }
                                        }
                                    }
                                }
                                "status" => {
                                    if let Some(state_str) = val
                                        .get("args")
                                        .and_then(Value::as_array)
                                        .and_then(|a| a.first())
                                        .and_then(Value::as_str)
                                    {
                                        let _ = tx.send(ConsoleEvent::Status(
                                            ServerState::from_api_str(state_str),
                                        ));
                                    }
                                }
                                "stats" => {
                                    if let Some(stats_json) = val
                                        .get("args")
                                        .and_then(Value::as_array)
                                        .and_then(|a| a.first())
                                        .and_then(Value::as_str)
                                        && let Ok(parsed) = serde_json::from_str::<PteroWsStats>(stats_json)
                                    {
                                        let _ = tx.send(ConsoleEvent::Stats(parsed.into_resources()));
                                    }
                                }
                                "token expiring" | "token expired" => {
                                    if let Ok((_, fresh_token)) = self.get_websocket_credentials(server_id).await {
                                        let payload = json!({ "event": "auth", "args": [fresh_token] }).to_string();
                                        let _ = write.send(Message::Text(payload.into())).await;
                                    }
                                }
                                "jwt error" => {
                                    let detail = val
                                        .get("args")
                                        .and_then(Value::as_array)
                                        .and_then(|a| a.first())
                                        .and_then(Value::as_str)
                                        .unwrap_or("JWT error");
                                    let _ = tx.send(ConsoleEvent::Error(format!("WebSocket auth error: {detail}")));
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(Message::Ping(p))) => {
                            let _ = write.send(Message::Pong(p)).await;
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Err(e)) => {
                            let _ = tx.send(ConsoleEvent::Error(format!("WebSocket error: {e}")));
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        let _ = tx.send(ConsoleEvent::Disconnected);
    }
}

impl ServerProvider for PterodactylClient {
    async fn list_servers(&self) -> Result<Vec<RemoteServerSummary>> {
        let resp = self.request(Method::GET, "").send().await?;
        let resp = self.check_response(resp).await?;
        let list: PteroListEnvelope<PteroServerAttr> = resp.json().await?;
        Ok(list
            .data
            .into_iter()
            .map(|item| item.attributes.into_summary())
            .collect())
    }

    async fn get_resources(&self, server_id: &str) -> Result<ServerResources> {
        let resp = self
            .request(Method::GET, &format!("servers/{server_id}/resources"))
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let env: PteroObjectEnvelope<PteroResourcesAttr> = resp.json().await?;
        Ok(env.attributes.into_resources())
    }

    async fn send_power(&self, server_id: &str, signal: PowerSignal) -> Result<()> {
        let resp = self
            .request(Method::POST, &format!("servers/{server_id}/power"))
            .json(&json!({ "signal": signal.as_str() }))
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }

    async fn send_command(&self, server_id: &str, command: &str) -> Result<()> {
        let cmd = command.trim();
        if cmd.is_empty() {
            return Err(MubError::ServerProvider("Command cannot be empty".into()));
        }
        let resp = self
            .request(Method::POST, &format!("servers/{server_id}/command"))
            .json(&json!({ "command": cmd }))
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }

    async fn list_files(&self, server_id: &str, directory: &str) -> Result<Vec<RemoteFileEntry>> {
        let resp = self
            .request(Method::GET, &format!("servers/{server_id}/files/list"))
            .query(&[("directory", directory)])
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let list: PteroListEnvelope<PteroFileAttr> = resp.json().await?;
        let mut entries: Vec<RemoteFileEntry> = list
            .data
            .into_iter()
            .map(|i| i.attributes.into_entry())
            .collect();
        entries.sort_by(|a, b| {
            a.is_file
                .cmp(&b.is_file)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    async fn read_file(&self, server_id: &str, file_path: &str) -> Result<String> {
        let resp = self
            .request(Method::GET, &format!("servers/{server_id}/files/contents"))
            .query(&[("file", file_path)])
            .header("Accept", "text/plain")
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        Ok(resp.text().await?)
    }

    async fn write_file(&self, server_id: &str, file_path: &str, contents: &str) -> Result<()> {
        let resp = self
            .request(Method::POST, &format!("servers/{server_id}/files/write"))
            .query(&[("file", file_path)])
            .header("Content-Type", "text/plain")
            .body(contents.to_string())
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }

    async fn create_folder(&self, server_id: &str, root: &str, name: &str) -> Result<()> {
        let resp = self
            .request(
                Method::POST,
                &format!("servers/{server_id}/files/create-folder"),
            )
            .json(&json!({ "root": root, "name": name }))
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }

    async fn delete_files(&self, server_id: &str, root: &str, files: &[String]) -> Result<()> {
        let resp = self
            .request(Method::POST, &format!("servers/{server_id}/files/delete"))
            .json(&json!({ "root": root, "files": files }))
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }

    async fn list_backups(&self, server_id: &str) -> Result<Vec<RemoteBackup>> {
        let resp = self
            .request(Method::GET, &format!("servers/{server_id}/backups"))
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let list: PteroListEnvelope<PteroBackupAttr> = resp.json().await?;
        Ok(list
            .data
            .into_iter()
            .map(|i| i.attributes.into_backup())
            .collect())
    }

    async fn create_backup(
        &self,
        server_id: &str,
        name: Option<&str>,
        is_locked: bool,
    ) -> Result<RemoteBackup> {
        let mut payload = serde_json::Map::new();
        if let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) {
            payload.insert("name".into(), json!(n));
        }
        payload.insert("is_locked".into(), json!(is_locked));

        let resp = self
            .request(Method::POST, &format!("servers/{server_id}/backups"))
            .json(&Value::Object(payload))
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let env: PteroObjectEnvelope<PteroBackupAttr> = resp.json().await?;
        Ok(env.attributes.into_backup())
    }

    async fn backup_download_url(&self, server_id: &str, backup_uuid: &str) -> Result<String> {
        let resp = self
            .request(
                Method::GET,
                &format!("servers/{server_id}/backups/{backup_uuid}/download"),
            )
            .send()
            .await?;
        let resp = self.check_response(resp).await?;
        let env: PteroObjectEnvelope<PteroSignedUrl> = resp.json().await?;
        Ok(env.attributes.url)
    }

    async fn restore_backup(
        &self,
        server_id: &str,
        backup_uuid: &str,
        truncate: bool,
    ) -> Result<()> {
        let resp = self
            .request(
                Method::POST,
                &format!("servers/{server_id}/backups/{backup_uuid}/restore"),
            )
            .json(&json!({ "truncate": truncate }))
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }

    async fn delete_backup(&self, server_id: &str, backup_uuid: &str) -> Result<()> {
        let resp = self
            .request(
                Method::DELETE,
                &format!("servers/{server_id}/backups/{backup_uuid}"),
            )
            .send()
            .await?;
        self.check_response(resp).await?;
        Ok(())
    }
}

/// Strip ANSI color/control escape sequences from console output lines.
pub fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn extract_pterodactyl_error(body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(errors) = val.get("errors").and_then(Value::as_array)
    {
        let msgs: Vec<&str> = errors
            .iter()
            .filter_map(|e| e.get("detail").and_then(Value::as_str))
            .collect();
        if !msgs.is_empty() {
            return msgs.join("; ");
        }
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "no details".to_string()
    } else if trimmed.len() > 240 {
        format!("{}...", &trimmed[..240])
    } else {
        trimmed.to_string()
    }
}

#[derive(Deserialize)]
struct PteroListEnvelope<T> {
    data: Vec<PteroObjectEnvelope<T>>,
}

#[derive(Deserialize)]
struct PteroObjectEnvelope<T> {
    attributes: T,
}

#[derive(Deserialize)]
struct PteroDataEnvelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct PteroWebsocketCreds {
    token: String,
    socket: String,
}

#[derive(Deserialize)]
struct PteroSignedUrl {
    url: String,
}

#[derive(Deserialize)]
struct PteroServerAttr {
    identifier: String,
    uuid: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    node: String,
    #[serde(default)]
    is_suspended: bool,
    #[serde(default)]
    limits: PteroLimits,
    #[serde(default)]
    relationships: Option<PteroServerRelationships>,
}

impl PteroServerAttr {
    fn into_summary(self) -> RemoteServerSummary {
        let address = self.relationships.and_then(|rel| {
            rel.allocations.and_then(|allocs| {
                allocs
                    .data
                    .into_iter()
                    .find(|a| a.attributes.is_default)
                    .map(|a| {
                        let host = a
                            .attributes
                            .ip_alias
                            .filter(|s| !s.is_empty())
                            .unwrap_or(a.attributes.ip);
                        format!("{host}:{}", a.attributes.port)
                    })
            })
        });
        RemoteServerSummary {
            identifier: self.identifier,
            uuid: self.uuid,
            name: self.name,
            description: self.description,
            node: self.node,
            is_suspended: self.is_suspended,
            limits: ServerLimits {
                memory_mb: self.limits.memory,
                swap_mb: self.limits.swap,
                disk_mb: self.limits.disk,
                cpu_percent: self.limits.cpu,
            },
            address,
        }
    }
}

#[derive(Default, Deserialize)]
struct PteroLimits {
    #[serde(default)]
    memory: u64,
    #[serde(default)]
    swap: i64,
    #[serde(default)]
    disk: u64,
    #[serde(default)]
    cpu: u64,
}

#[derive(Deserialize)]
struct PteroServerRelationships {
    #[serde(default)]
    allocations: Option<PteroListEnvelope<PteroAllocationAttr>>,
}

#[derive(Deserialize)]
struct PteroAllocationAttr {
    ip: String,
    #[serde(default)]
    ip_alias: Option<String>,
    port: u16,
    #[serde(default)]
    is_default: bool,
}

#[derive(Deserialize)]
struct PteroResourcesAttr {
    current_state: String,
    #[serde(default)]
    is_suspended: bool,
    resources: PteroResourceCounters,
}

impl PteroResourcesAttr {
    fn into_resources(self) -> ServerResources {
        ServerResources {
            state: ServerState::from_api_str(&self.current_state),
            is_suspended: self.is_suspended,
            uptime_ms: self.resources.uptime,
            memory_bytes: self.resources.memory_bytes,
            cpu_absolute: self.resources.cpu_absolute,
            disk_bytes: self.resources.disk_bytes,
            network_rx_bytes: self.resources.network_rx_bytes,
            network_tx_bytes: self.resources.network_tx_bytes,
        }
    }
}

#[derive(Default, Deserialize)]
struct PteroResourceCounters {
    #[serde(default)]
    memory_bytes: u64,
    #[serde(default)]
    cpu_absolute: f64,
    #[serde(default)]
    disk_bytes: u64,
    #[serde(default)]
    network_rx_bytes: u64,
    #[serde(default)]
    network_tx_bytes: u64,
    #[serde(default)]
    uptime: u64,
}

#[derive(Deserialize)]
struct PteroWsStats {
    #[serde(default)]
    state: String,
    #[serde(default)]
    memory_bytes: u64,
    #[serde(default)]
    cpu_absolute: f64,
    #[serde(default)]
    disk_bytes: u64,
    #[serde(default)]
    uptime: u64,
    #[serde(default)]
    network: PteroWsNetwork,
}

#[derive(Default, Deserialize)]
struct PteroWsNetwork {
    #[serde(default)]
    rx_bytes: u64,
    #[serde(default)]
    tx_bytes: u64,
}

impl PteroWsStats {
    fn into_resources(self) -> ServerResources {
        ServerResources {
            state: ServerState::from_api_str(&self.state),
            is_suspended: false,
            uptime_ms: self.uptime,
            memory_bytes: self.memory_bytes,
            cpu_absolute: self.cpu_absolute,
            disk_bytes: self.disk_bytes,
            network_rx_bytes: self.network.rx_bytes,
            network_tx_bytes: self.network.tx_bytes,
        }
    }
}

#[derive(Deserialize)]
struct PteroFileAttr {
    name: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    is_file: bool,
    #[serde(default)]
    is_symlink: bool,
    #[serde(default)]
    mimetype: String,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    modified_at: Option<DateTime<Utc>>,
}

impl PteroFileAttr {
    fn into_entry(self) -> RemoteFileEntry {
        RemoteFileEntry {
            name: self.name,
            mode: self.mode,
            size: self.size,
            is_file: self.is_file,
            is_symlink: self.is_symlink,
            mimetype: self.mimetype,
            created_at: self.created_at,
            modified_at: self.modified_at,
        }
    }
}

#[derive(Deserialize)]
struct PteroBackupAttr {
    uuid: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    checksum: Option<String>,
    #[serde(default)]
    bytes: u64,
    #[serde(default)]
    is_successful: bool,
    #[serde(default)]
    is_locked: bool,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    completed_at: Option<DateTime<Utc>>,
}

impl PteroBackupAttr {
    fn into_backup(self) -> RemoteBackup {
        RemoteBackup {
            uuid: self.uuid,
            name: self.name,
            checksum: self.checksum,
            bytes: self.bytes,
            is_successful: self.is_successful,
            is_locked: self.is_locked,
            created_at: self.created_at,
            completed_at: self.completed_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_sequences() {
        let raw = "\x1b[32m[INFO]\x1b[0m Server started!\r\n";
        assert_eq!(strip_ansi_codes(raw), "[INFO] Server started!\n");
    }

    #[test]
    fn parses_error_envelope() {
        let body = r#"{"errors":[{"code":"HttpException","status":"403","detail":"You do not have permission."}]}"#;
        assert_eq!(
            extract_pterodactyl_error(body),
            "You do not have permission."
        );
    }

    #[test]
    fn deserializes_server_list_and_resources() {
        let raw = r#"{
            "data": [{
                "attributes": {
                    "identifier": "a1b2c3d4",
                    "uuid": "00000000-0000-0000-0000-000000000000",
                    "name": "WiseSurvival",
                    "description": "SMP",
                    "node": "eu-1",
                    "is_suspended": false,
                    "limits": { "memory": 8192, "swap": 0, "disk": 51200, "cpu": 400 },
                    "relationships": {
                        "allocations": {
                            "data": [{
                                "attributes": {
                                    "ip": "1.2.3.4",
                                    "ip_alias": "play.example.net",
                                    "port": 25565,
                                    "is_default": true
                                }
                            }]
                        }
                    }
                }
            }]
        }"#;
        let parsed: PteroListEnvelope<PteroServerAttr> = serde_json::from_str(raw).unwrap();
        let summary = parsed
            .data
            .into_iter()
            .next()
            .unwrap()
            .attributes
            .into_summary();
        assert_eq!(summary.identifier, "a1b2c3d4");
        assert_eq!(summary.address.as_deref(), Some("play.example.net:25565"));
        assert_eq!(summary.limits.memory_mb, 8192);

        let res_raw = r#"{
            "attributes": {
                "current_state": "running",
                "is_suspended": false,
                "resources": {
                    "memory_bytes": 4294967296,
                    "cpu_absolute": 27.5,
                    "disk_bytes": 1073741824,
                    "network_rx_bytes": 1000,
                    "network_tx_bytes": 2000,
                    "uptime": 60000
                }
            }
        }"#;
        let res: PteroObjectEnvelope<PteroResourcesAttr> = serde_json::from_str(res_raw).unwrap();
        let resources = res.attributes.into_resources();
        assert_eq!(resources.state, ServerState::Running);
        assert_eq!(resources.memory_bytes, 4294967296);
    }

    #[tokio::test]
    async fn mock_http_power_and_error_mapping() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let url = format!("http://{addr}");

        let handle = std::thread::spawn(move || {
            let req = server.recv().unwrap();
            assert_eq!(req.url(), "/api/client/servers/abc/power");
            let resp = tiny_http::Response::from_string("").with_status_code(204);
            let _ = req.respond(resp);

            let req2 = server.recv().unwrap();
            assert_eq!(req2.url(), "/api/client/servers/bad/resources");
            let resp2 = tiny_http::Response::from_string("unauthorized").with_status_code(401);
            let _ = req2.respond(resp2);
        });

        let client = PterodactylClient::new(url, "ptlc_test").unwrap();
        client.send_power("abc", PowerSignal::Start).await.unwrap();
        let err = client.get_resources("bad").await.unwrap_err();
        assert!(err.to_string().contains("401"));

        handle.join().unwrap();
    }
}
