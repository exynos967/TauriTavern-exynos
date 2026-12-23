use serde::{Deserialize, Serialize};

use crate::observability::PromptProvenanceDto;
use crate::prompt_template::CommittedScopeUpdateDto;
use serde_json::{Map, Value};
use tt_domain::models::settings::revision::SettingsRevisionTransition;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompilationMode {
    #[default]
    Standard,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledContextSummaryDto {
    pub mode: CompilationMode,
    pub static_prefix_end_index: usize,
    pub history_end_index: usize,
    pub message_count: usize,
    pub cache_scope: String,
    pub provenance: PromptProvenanceDto,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionPromptDto {
    pub identifier: String,
    pub value: String,
    pub position: i32,
    #[serde(default)]
    pub depth: usize,
    #[serde(default)]
    pub role: u8,
    #[serde(default)]
    pub scan: bool,
}

fn deserialize_string_or_number<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::String(text) => Ok(text),
        Value::Number(num) => Ok(num.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "expected string or number uid, got {other}"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForcedWorldInfoEntryDto {
    pub world: String,
    #[serde(deserialize_with = "deserialize_string_or_number")]
    pub uid: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMetadataOverridesDto {
    #[serde(default, alias = "system_prompt")]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub scenario: Option<String>,
    #[serde(default, alias = "mes_example")]
    pub mes_example: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileChatContextResultDto {
    pub messages: Vec<Value>,
    pub cache_scope: String,
    pub static_prefix_end_index: usize,
    pub history_end_index: usize,
    pub provenance: PromptProvenanceDto,
    pub world_info_activation: Vec<Value>,
    pub effective_state_id: Option<String>,
    pub state_changed: bool,
    pub next_variables: Map<String, Value>,
    pub next_global_variables: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_revision_transition: Option<SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_revision: Option<i64>,
    pub next_scene_working_set: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_scopes: Vec<CommittedScopeUpdateDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preset_tool_definitions: Vec<Value>,
}
