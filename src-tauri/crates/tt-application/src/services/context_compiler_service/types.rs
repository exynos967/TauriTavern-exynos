use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::errors::ApplicationError;
use crate::services::chat_completion_service::{
    CACHE_HISTORY_END_FIELD, CACHE_SCOPE_FIELD, CACHE_STATIC_PREFIX_END_FIELD, PROVENANCE_FIELD,
};
use crate::services::world_info_engine_service::WorldInfoActivationResult;
use tt_contracts::context_compiler::{CompilationMode, ExtensionPromptDto};
use tt_contracts::llm_ir::CanonicalMessage;
use tt_contracts::observability::{PromptProvenanceDto, ProvenancePieceDto};
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::agent::profile::{AgentContextPolicy, ResolvedAgentProfile};
use tt_domain::models::agent::{
    AgentChatRef, AgentInvocationExitPolicy, AgentModelMessage, AgentModelTool,
};
use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet};
use tt_domain::models::settings::revision::GlobalVariableOp;
use tt_domain::models::world_info::WorldBookScope;

use super::messages::agent_message_to_canonical;

pub(super) const DEFAULT_CONTEXT_LIMIT: usize = 16_384;
pub(super) const DEFAULT_RESPONSE_TOKENS: usize = 1_024;
pub(super) const DEFAULT_TOKENIZER_MODEL: &str = "gpt-4o";
pub(super) const DEFAULT_WI_BUDGET_PCT: f64 = 0.25;
pub(super) const DEFAULT_WI_HARD_TOKEN_CAP: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextLimits {
    pub context: usize,
    pub response: usize,
    pub tokenizer_model: String,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            context: DEFAULT_CONTEXT_LIMIT,
            response: DEFAULT_RESPONSE_TOKENS,
            tokenizer_model: DEFAULT_TOKENIZER_MODEL.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompileChatContextRequest {
    pub chat_ref: AgentChatRef,
    pub stable_chat_id: String,
    pub generation_type: String,
    pub preset_name: Option<String>,
    pub inline_preset: Option<Value>,
    pub connection_ref: Option<String>,
    pub model_id: Option<String>,
    pub user_name: Option<String>,
    pub persona_description: Option<String>,
    pub extra_world_books: Vec<(WorldBookScope, String)>,
    pub compilation_mode: CompilationMode,
    pub read_only_preview: bool,
    pub agent_system_prompt: Option<String>,
    pub agent_task_prompt: Option<String>,
    pub cache_scope_suffix: Option<String>,
    pub up_to_message_count: Option<usize>,
    pub world_info_budget_pct: Option<f64>,
    pub world_info_hard_token_cap: Option<usize>,
    pub include_world_info: bool,
    pub evaluate_ejs: bool,
    pub extension_prompts: Vec<ExtensionPromptDto>,
    /// Optional speaking character name for group chats so group turns resolve that speaker's
    /// persona/description/worldbook/regexes through the unified native compiler.
    pub active_character_name: Option<String>,
    /// Optional group member display names exposed to `{{group}}` / `{{groupNotMuted}}`.
    pub group_member_names: Vec<String>,
    /// Optional prompt appended for `generation_type == "quiet"`.
    pub quiet_prompt: Option<String>,
    /// Optional image data URL / URL attached to `generation_type == "quiet"` multimodal prompts.
    pub quiet_image: Option<String>,
    /// Optional guidance prompt appended for `generation_type == "impersonate"`.
    pub impersonate_prompt: Option<String>,
    /// Explicit continuation mode flag (`generation_type == "continue"`).
    pub continue_mode: bool,
    /// Optional stable character storage stem (preferred over display name when resolving cards).
    pub character_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompileAgentInvocationRequest {
    pub profile: ResolvedAgentProfile,
    pub chat_ref: Option<AgentChatRef>,
    pub stable_chat_id: String,
    pub invocation_id: String,
    pub generation_type: String,
    pub visible_tools: Vec<AgentModelTool>,
    pub exit_policy: AgentInvocationExitPolicy,
    pub agent_task_prompt: Option<String>,
    pub root_prompt_snapshot: Option<Value>,
    pub up_to_message_count: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct CompileSessionContextRequest {
    pub session_id: String,
    pub invocation_id: String,
    pub profile: ResolvedAgentProfile,
    pub visible_tools: Vec<AgentModelTool>,
    pub session_groups: Vec<Vec<AgentModelMessage>>,
    pub accepts_images: bool,
}

#[derive(Debug, Clone)]
pub struct CompiledContext {
    pub mode: CompilationMode,
    pub messages: Vec<AgentModelMessage>,
    /// Exclusive upper index of Segment 1 (`StaticPrefix`): `messages[0..static_prefix_end_index]`.
    pub static_prefix_end_index: usize,
    /// Exclusive upper index of Segment 2 (`AppendOnlyHistory`):
    /// `messages[static_prefix_end_index..history_end_index]`.
    /// Segment 3 (`EphemeralTail`) is `messages[history_end_index..]`.
    pub history_end_index: usize,
    pub generation_parameters: Map<String, Value>,
    pub context_limits: ContextLimits,
    pub cache_scope: String,
    pub preset_name: String,
    pub accepts_images: bool,
    pub active_world_books: Vec<String>,
    pub world_info: WorldInfoActivationResult,
    pub macro_engine: Arc<MacroEngine>,
    pub effective_state: ChatStateVersion,
    pub state_binding: Option<tt_ports::repositories::chat_state_repository::ChatStateBinding>,
    /// True iff `state_binding` binds the live tail message's active swipe pointer (P1-R3-07).
    pub is_live_tail_bound: bool,
    pub next_variables: Map<String, Value>,
    pub next_global_variables: Option<Map<String, Value>>,
    pub next_global_variable_ops: Vec<GlobalVariableOp>,
    pub next_message_variables: Option<Map<String, Value>>,
    pub next_character_variables: Option<(String, Map<String, Value>)>,
    pub next_preset_variables: Option<(String, Map<String, Value>)>,
    pub next_scene_working_set: SceneWorkingSet,
    pub provenance: PromptProvenanceDto,
}

impl CompiledContext {
    /// Converts the compiled 3-segment context into a `ChatCompletionGenerateRequestDto`
    /// carrying session-scoped cache hints (`_tauritavern_cache_*`) and native provenance
    /// (`_tauritavern_provenance`) for `ChatCompletionService`.
    /// Serializes `self.provenance` once for downstream chat completion, preview,
    /// and Agent prompt snapshot payloads; fails fast instead of silently dropping provenance.
    pub fn serialized_provenance_value(&self) -> Result<Value, ApplicationError> {
        serde_json::to_value(&self.provenance).map_err(|err| {
            ApplicationError::InternalError(format!(
                "context_compiler.provenance_serialize_failed: failed to serialize prompt provenance for scope `{}`: {err}",
                self.cache_scope
            ))
        })
    }

    pub fn to_chat_completion_request_dto(
        &self,
        stream: bool,
    ) -> Result<ChatCompletionGenerateRequestDto, ApplicationError> {
        let canonical_messages = self.to_canonical_messages()?;
        let openai_messages = canonical_messages
            .iter()
            .cloned()
            .map(CanonicalMessage::into_openai_value)
            .collect();
        let mut payload = self.generation_parameters.clone();
        payload.insert("stream".to_string(), Value::Bool(stream));
        payload.insert("messages".to_string(), Value::Array(openai_messages));
        payload.insert(
            CACHE_SCOPE_FIELD.to_string(),
            Value::String(self.cache_scope.clone()),
        );
        payload.insert(
            CACHE_STATIC_PREFIX_END_FIELD.to_string(),
            Value::from(self.static_prefix_end_index as u64),
        );
        payload.insert(
            CACHE_HISTORY_END_FIELD.to_string(),
            Value::from(self.history_end_index as u64),
        );
        payload.insert(
            PROVENANCE_FIELD.to_string(),
            self.serialized_provenance_value()?,
        );
        Ok(ChatCompletionGenerateRequestDto::from_payload(payload)
            .with_canonical_messages(canonical_messages))
    }

    pub fn to_canonical_messages(&self) -> Result<Vec<CanonicalMessage>, ApplicationError> {
        self.messages
            .iter()
            .enumerate()
            .map(|(idx, msg)| agent_message_to_canonical(msg, idx))
            .collect()
    }

    pub fn to_openai_messages(&self) -> Result<Vec<Value>, ApplicationError> {
        Ok(self
            .to_canonical_messages()?
            .into_iter()
            .map(CanonicalMessage::into_openai_value)
            .collect())
    }

    /// Serializes a self-contained prompt snapshot JSON for run workspace audit & resume.
    pub fn to_agent_prompt_snapshot(
        &self,
        context_policy: &AgentContextPolicy,
    ) -> Result<Value, ApplicationError> {
        let provenance = self.serialized_provenance_value()?;
        let activated_entries: Vec<Value> = self
            .world_info
            .static_constant_entries
            .iter()
            .chain(self.world_info.ephemeral_dynamic_entries.iter())
            .map(|item| {
                json!({
                    "world": &item.entry.book_name,
                    "uid": item.entry.uid,
                    "displayName": &item.entry.comment,
                    "constant": item.entry.constant,
                    "content": &item.rendered_text,
                })
            })
            .collect();
        Ok(json!({
            "contextPolicy": context_policy,
            "messages": &self.messages,
            "generationParameters": &self.generation_parameters,
            "acceptsImages": self.accepts_images,
            "contextLimits": {
                "context": self.context_limits.context,
                "response": self.context_limits.response,
                "tokenizerModel": &self.context_limits.tokenizer_model,
            },
            "cacheAnchors": {
                "scope": &self.cache_scope,
                "staticPrefixEndIndex": self.static_prefix_end_index,
                "historyEndIndex": self.history_end_index,
            },
            "worldInfoActivation": {
                "entries": activated_entries,
            },
            "frozenRunInputSnapshot": {
                "macroContext": self.macro_engine.to_macro_context_json(),
                "variables": {
                    "local": &self.next_variables,
                    "global": self.macro_engine.global_variables_as_map(),
                },
            },
            "activeWorldBooks": &self.active_world_books,
            "activatedWorldInfoRefs": self.world_info.activated_refs.iter().collect::<Vec<_>>(),
            "provenance": provenance,
        }))
    }
}

#[derive(Default)]
pub(super) struct PromptAssemblyState {
    pub(super) messages: Vec<AgentModelMessage>,
    pub(super) pieces: Vec<ProvenancePieceDto>,
    pub(super) static_prefix_tokens: usize,
    pub(super) history_tokens: usize,
    pub(super) ephemeral_tail_tokens: usize,
    pub(super) static_prefix_end_index: usize,
    pub(super) history_end_index: usize,
}
