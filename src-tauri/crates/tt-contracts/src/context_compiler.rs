use serde::{Deserialize, Serialize};

use crate::observability::PromptProvenanceDto;
use serde_json::{Map, Value};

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
    pub next_scene_working_set: Value,
}
