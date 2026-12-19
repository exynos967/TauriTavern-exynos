use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::regex_script::{RegexScript, RegexScriptScope};

/// Branch-aware variable scope exposed to `window.TavernHelper`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TavernVariableScopeDto {
    Global,
    #[default]
    Chat,
    Message,
}

/// Chat context anchor identifying the active conversation and optional floor/swipe.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatContextDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_ref: Option<AgentChatRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernVariableOptionDto {
    #[serde(default)]
    pub scope: TavernVariableScopeDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernVariablesResultDto {
    pub scope: TavernVariableScopeDto,
    pub variables: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernCharLorebooksDto {
    pub primary: Option<String>,
    pub additional: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernLorebookEntryFilterDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uids: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_only: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatMessagesOptionsDto {
    #[serde(default)]
    pub include_swipes: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatMessageDto {
    pub message_id: usize,
    pub name: String,
    pub role: String,
    pub is_user: bool,
    pub is_system: bool,
    pub is_hidden: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernChatMessagePatchDto {
    pub message_id: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipe_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swipes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernCreateChatMessageDto {
    #[serde(default = "default_assistant_role")]
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
    #[serde(default)]
    pub is_hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_at: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

fn default_assistant_role() -> String {
    "assistant".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernScopedRegexDto {
    pub scope: RegexScriptScope,
    #[serde(flatten)]
    pub script: RegexScript,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernRegexQueryDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<RegexScriptScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernFormatRegexRequestDto {
    pub text: String,
    pub placement: u8,
    #[serde(default)]
    pub is_markdown: bool,
    #[serde(default)]
    pub is_prompt: bool,
    #[serde(default)]
    pub is_edit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateInjectDto {
    pub role: String,
    pub content: String,
    #[serde(default)]
    pub position: String,
    #[serde(default)]
    pub depth: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateConfigDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_input: Option<String>,
    #[serde(default)]
    pub should_stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chat_history: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub injects: Vec<TavernGenerateInjectDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_preset: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernRawPromptMessageDto {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateRawConfigDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_input: Option<String>,
    #[serde(default)]
    pub should_stream: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ordered_prompts: Vec<TavernRawPromptMessageDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_preset: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernGenerateResultDto {
    pub generation_id: String,
    pub streaming: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernStopGenerationResultDto {
    pub stopped_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernSlashExecuteResultDto {
    pub pipe: String,
    pub echoes: Vec<String>,
    pub mutated_chat: bool,
    pub mutated_variables: bool,
    pub mutated_world_info: bool,
    pub trigger_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_variables: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_variables: Option<Map<String, Value>>,
}

/// Read-only data snapshot backing the thin `window.SillyTavern.getContext()` proxy in sandboxed iframes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TavernContextSnapshotDto {
    pub chat: Vec<TavernChatMessageDto>,
    pub characters: Vec<Value>,
    pub character_id: Option<usize>,
    pub group_id: Option<String>,
    pub name1: String,
    pub name2: String,
    pub chat_id: Option<String>,
    pub chat_metadata: Value,
    pub variables: Map<String, Value>,
    pub global_variables: Map<String, Value>,
}
