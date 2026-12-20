use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{MubError, Result};
use crate::fs_util;

/// Hosting provider backend type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    Pterodactyl,
    Bookmark,
}

impl ProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pterodactyl => "Pterodactyl API",
            Self::Bookmark => "Browser Bookmark",
        }
    }

    pub fn supports_api(self) -> bool {
        matches!(self, Self::Pterodactyl)
    }
}

/// Saved server provider connection profile (`server_providers.json`).
#[derive(Clone, Serialize, Deserialize)]
pub struct ServerProviderConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: ProviderKind,
    pub panel_url: String,
    #[serde(default)]
    pub remember_api_key: bool,
    #[serde(default)]
    pub saved_api_key: Option<String>,
    #[serde(default)]
    pub default_server_id: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl std::fmt::Debug for ServerProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerProviderConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("panel_url", &self.panel_url)
            .field("remember_api_key", &self.remember_api_key)
            .field(
                "saved_api_key",
                &self.saved_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("default_server_id", &self.default_server_id)
            .field("notes", &self.notes)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// Redacted view of a provider config safe for CLI / MCP output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerProviderSummary {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub panel_url: String,
    pub has_saved_api_key: bool,
    pub default_server_id: Option<String>,
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl ServerProviderConfig {
    pub fn new(
        name: String,
        kind: ProviderKind,
        panel_url: String,
        remember_api_key: bool,
        api_key: Option<String>,
        notes: Option<String>,
    ) -> Result<Self> {
        let normalized = normalize_panel_url(&panel_url)?;
        let saved_api_key = if remember_api_key && kind.supports_api() {
            api_key
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
        } else {
            None
        };
        Ok(Self {
            id: Uuid::new_v4().to_string(),
            name: name.trim().to_string(),
            kind,
            panel_url: normalized,
            remember_api_key: remember_api_key && kind.supports_api(),
            saved_api_key,
            default_server_id: None,
            notes: notes
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty()),
            created_at: Utc::now(),
        })
    }

    pub fn summary(&self) -> ServerProviderSummary {
        ServerProviderSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind,
            panel_url: self.panel_url.clone(),
            has_saved_api_key: self
                .saved_api_key
                .as_deref()
                .is_some_and(|k| !k.trim().is_empty()),
            default_server_id: self.default_server_id.clone(),
            notes: self.notes.clone(),
            created_at: self.created_at,
        }
    }

    /// Resolve the API key: explicit override -> `MUB_PROVIDER_KEY_<ID>` -> `MUB_PTERODACTYL_API_KEY` -> saved key.
    pub fn resolve_api_key(&self, explicit: Option<&str>) -> Option<String> {
        if let Some(k) = explicit.map(str::trim).filter(|k| !k.is_empty()) {
            return Some(k.to_string());
        }
        let env_suffix: String = self
            .id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        let specific_var = format!("MUB_PROVIDER_KEY_{env_suffix}");
        if let Ok(val) = std::env::var(&specific_var) {
            let t = val.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        if self.kind == ProviderKind::Pterodactyl
            && let Ok(val) = std::env::var("MUB_PTERODACTYL_API_KEY")
        {
            let t = val.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        self.saved_api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToString::to_string)
    }

    /// URL suitable for opening the provider or a specific server in the system browser.
    pub fn browser_url(&self, server_identifier: Option<&str>) -> String {
        match (self.kind, server_identifier) {
            (ProviderKind::Pterodactyl, Some(id)) if !id.trim().is_empty() => {
                format!("{}/server/{}", self.panel_url, id.trim())
            }
            _ => self.panel_url.clone(),
        }
    }
}

/// Normalize a panel URL: trims whitespace, prepends `https://` if missing,
/// strips trailing slashes, and rejects non-http(s) schemes.
pub fn normalize_panel_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MubError::ServerProvider("Panel URL cannot be empty".into()));
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let lower = with_scheme.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return Err(MubError::ServerProvider(format!(
            "Unsupported URL scheme in '{trimmed}'; expected http:// or https://"
        )));
    }
    let scheme_end = with_scheme.find("://").unwrap() + 3;
    let rest = &with_scheme[scheme_end..];
    if rest.is_empty() || rest.starts_with('/') {
        return Err(MubError::ServerProvider(format!(
            "Invalid panel URL '{trimmed}': missing host"
        )));
    }
    Ok(with_scheme.trim_end_matches('/').to_string())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerProviderStore {
    pub providers: Vec<ServerProviderConfig>,
}

impl ServerProviderStore {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = fs::read_to_string(path)?;
        let store: Self = serde_json::from_str(&content)?;
        Ok(store)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        fs_util::atomic_write_bytes(path, json.as_bytes())?;
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&ServerProviderConfig> {
        self.providers.iter().find(|p| p.id == id)
    }

    pub fn resolve(&self, query: &str) -> Option<&ServerProviderConfig> {
        let q = query.trim();
        self.providers
            .iter()
            .find(|p| p.id == q || p.name.eq_ignore_ascii_case(q))
    }

    pub fn upsert(&mut self, mut cfg: ServerProviderConfig) {
        if !cfg.remember_api_key || !cfg.kind.supports_api() {
            cfg.saved_api_key = None;
        }
        if let Some(existing) = self.providers.iter_mut().find(|p| p.id == cfg.id) {
            *existing = cfg;
        } else {
            self.providers.push(cfg);
        }
    }

    pub fn remove(&mut self, query: &str) -> Option<ServerProviderConfig> {
        let idx = self
            .providers
            .iter()
            .position(|p| p.id == query || p.name.eq_ignore_ascii_case(query))?;
        Some(self.providers.remove(idx))
    }

    pub fn summaries(&self) -> Vec<ServerProviderSummary> {
        self.providers
            .iter()
            .map(ServerProviderConfig::summary)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_url_handles_common_inputs() {
        assert_eq!(
            normalize_panel_url("panel.wisehosting.com/").unwrap(),
            "https://panel.wisehosting.com"
        );
        assert_eq!(
            normalize_panel_url("  https://panel.example.net/// ").unwrap(),
            "https://panel.example.net"
        );
        assert_eq!(
            normalize_panel_url("http://127.0.0.1:8080/").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert!(normalize_panel_url("ftp://example.com").is_err());
        assert!(normalize_panel_url("   ").is_err());
    }

    #[test]
    fn store_roundtrip_and_redaction() {
        let dir = std::env::temp_dir().join(format!("mub-srv-test-{}", Uuid::new_v4()));
        let path = dir.join("server_providers.json");

        let mut store = ServerProviderStore::default();
        let cfg = ServerProviderConfig::new(
            "WiseHosting".into(),
            ProviderKind::Pterodactyl,
            "panel.wisehosting.com/".into(),
            true,
            Some("ptlc_secret_value".into()),
            Some("Main survival".into()),
        )
        .unwrap();
        let id = cfg.id.clone();
        store.upsert(cfg);
        store.save(&path).unwrap();

        let loaded = ServerProviderStore::load(&path).unwrap();
        assert_eq!(loaded.providers.len(), 1);
        let p = loaded.resolve("wisehosting").unwrap();
        assert_eq!(p.id, id);
        assert_eq!(p.panel_url, "https://panel.wisehosting.com");
        assert_eq!(
            p.resolve_api_key(None).as_deref(),
            Some("ptlc_secret_value")
        );
        assert_eq!(
            p.resolve_api_key(Some("override_key")).as_deref(),
            Some("override_key")
        );
        assert!(format!("{p:?}").contains("<redacted>"));
        assert!(!format!("{p:?}").contains("ptlc_secret_value"));

        let summary = p.summary();
        assert!(summary.has_saved_api_key);
        assert_eq!(
            p.browser_url(Some("abc123")),
            "https://panel.wisehosting.com/server/abc123"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remember_disabled_drops_key() {
        let cfg = ServerProviderConfig::new(
            "NoSave".into(),
            ProviderKind::Pterodactyl,
            "https://panel.example.net".into(),
            false,
            Some("ptlc_should_not_save".into()),
            None,
        )
        .unwrap();
        assert!(cfg.saved_api_key.is_none());
    }
}
