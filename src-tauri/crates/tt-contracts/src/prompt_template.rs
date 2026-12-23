use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::observability::VariableMutationPreviewDto;
use tt_domain::models::settings::revision::SettingsRevisionTransition;

/// Explicit transaction mode preventing dry-run / preview evaluations from mutating persisted state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TemplateEvalMode {
    #[default]
    ReadOnlyPreview,
    Commit,
}

/// Structured `@INJECT` / `inject(...)` directive captured during EJS prompt template evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateInjectDirectiveDto {
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_inject_role")]
    pub role: String,
    #[serde(default)]
    pub static_prefix: bool,
    #[serde(default)]
    pub persistent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

fn default_inject_role() -> String {
    "system".to_string()
}

/// Read-only dry-run template preview request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplatePreviewRequestDto {
    pub template: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_world_books: Vec<String>,
}

/// Read-only dry-run preview response with captured variable mutations and `@INJECT` directives.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplatePreviewResponseDto {
    pub rendered: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub mutations: Vec<VariableMutationPreviewDto>,
    #[serde(default)]
    pub injects: Vec<TemplateInjectDirectiveDto>,
    #[serde(default)]
    pub errors: Vec<String>,
}

/// One authoritative committed variable scope emitted back to frontend/sandbox mirrors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommittedScopeUpdateDto {
    pub scope: String,
    pub scope_key: String,
    pub revision: u64,
    pub variables: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_message_id: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_swipe_id: Option<usize>,
}

/// Request to apply AI-output template side effects once per `(chat_id, msg_idx, swipe_id, sha256)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputSideEffectRequestDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_name: Option<String>,
    /// Optional speaking character storage stem (avatar stem without `.png`) for group chats or
    /// disambiguated characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_character_id: Option<String>,
    /// Optional speaking character display name for group chats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_character_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub stable_chat_id: String,
    pub message_index: usize,
    pub swipe_id: usize,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_state_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_world_books: Vec<String>,
    /// Optional in-flight message-scope variable baseline (e.g. from an earlier commit in the
    /// same Agent run before the host chat record flushes `messageVars` at `workspace_finish`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_message_vars: Option<Map<String, Value>>,
}

/// Result of single-commit idempotent AI-output side effect evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputSideEffectResultDto {
    pub applied: bool,
    pub idempotency_key: String,
    pub rendered_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
    pub duration_ms: u64,
    #[serde(default)]
    pub mutations: Vec<VariableMutationPreviewDto>,
    #[serde(default)]
    pub injects: Vec<TemplateInjectDirectiveDto>,
    #[serde(default)]
    pub next_variables: Map<String, Value>,
    #[serde(default)]
    pub next_message_vars: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_scopes: Vec<CommittedScopeUpdateDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_global_variables: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_revision_transition: Option<SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_revision: Option<i64>,
}
