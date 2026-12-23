//! The small file Manhattan keeps next to a recording that is still running. Telemetry and replays both read it.

use serde::{Deserialize, Deserializer, Serialize};

pub const INPROGRESS_SIDECAR_SUFFIX: &str = ".inprogress.manhattan-clip.json";

pub fn default_schema_version() -> u32 {
    1
}

pub fn default_slot_id() -> String {
    "main".to_string()
}

pub fn de_null_string<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InProgressSidecar {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default, deserialize_with = "de_null_string")]
    pub job_id: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub project_name: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub session_id: String,
    #[serde(default = "default_slot_id", deserialize_with = "de_null_string")]
    pub slot_id: String,
    #[serde(default)]
    pub segment_seq: u32,
    #[serde(default, deserialize_with = "de_null_string")]
    pub bot_name: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub bot_uuid: String,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub world: Option<String>,
    #[serde(default, deserialize_with = "de_null_string")]
    pub dimension: String,
    #[serde(default, deserialize_with = "de_null_string")]
    pub mc_version: String,
    #[serde(default)]
    pub start_utc_ms: i64,
    #[serde(default, deserialize_with = "de_null_string")]
    pub start_reason: String,
    #[serde(default)]
    pub pid: u64,
    #[serde(default)]
    pub flashback_temp_dir: Option<String>,
}
