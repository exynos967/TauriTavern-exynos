use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::errors::ApplicationError;
use crate::services::chat_completion_service::{
    CACHE_HISTORY_END_FIELD, CACHE_SCOPE_FIELD, CACHE_STATIC_PREFIX_END_FIELD, PROVENANCE_FIELD,
};
use crate::services::world_info_engine_service::WorldInfoActivationResult;
use tt_contracts::context_compiler::{
    ChatMetadataOverridesDto, CompilationMode, ExtensionPromptDto, ForcedWorldInfoEntryDto,
};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldInfoCompilerMode {
    #[default]
    Legacy,
    CompilerLocal,
    CompilerLlm,
}

impl WorldInfoCompilerMode {
    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compiler_local" => Self::CompilerLocal,
            "compiler_llm" => Self::CompilerLlm,
            _ => Self::Legacy,
        }
    }
}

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

impl CompileChatContextRequest {
    pub fn into_input(self) -> CompileChatContextInput {
        self.into()
    }
}

/// Full Tier 1 ChatCompletion compilation input supporting all SillyTavern semantics
/// (inline/empty chats, group APPEND/APPEND_DISABLED, tool turn controls, forced WorldInfo,
/// bias/continue_prefill/literal tail, chat_metadata overrides, reasoning, media, names_behavior).
///
/// `CompileChatContextRequest` converts losslessly into `CompileChatContextInput` via `From`,
/// preserving 100% source compatibility for existing Rust callers.
#[derive(Debug, Clone)]
pub struct CompileChatContextInput {
    pub chat_ref: Option<AgentChatRef>,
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
    pub active_character_name: Option<String>,
    pub group_member_names: Vec<String>,
    pub quiet_prompt: Option<String>,
    pub quiet_image: Option<String>,
    pub impersonate_prompt: Option<String>,
    pub continue_mode: bool,
    pub character_id: Option<String>,
    /// Temporary / unpersisted in-memory chat messages (compiled as `read_only_preview = true`).
    pub inline_messages: Option<Vec<Value>>,
    /// Optional header / `chat_metadata` object accompanying `inline_messages`.
    pub inline_header_meta: Option<Value>,
    /// Group generation mode: `0=SWAP`, `1=APPEND`, `2=APPEND_DISABLED`.
    pub group_generation_mode: Option<u8>,
    pub group_join_prefix: Option<String>,
    pub group_join_suffix: Option<String>,
    /// Participating group member storage stems / avatars / names (ordered).
    pub group_member_character_ids: Vec<String>,
    pub group_nudge_prompt: Option<String>,
    /// Token overhead reserved for tool definitions advertised to the model.
    pub tool_token_overhead: usize,
    /// Strip completed tool turns occurring before the latest user message.
    pub strip_old_tool_calls: bool,
    /// Literal user prompt appended verbatim at the very end of EphemeralTail (no macro/EJS).
    pub literal_tail_prompt: Option<String>,
    /// Optional prompt bias appended to EphemeralTail (assistant prefill or user message).
    pub prompt_bias: Option<String>,
    pub prompt_bias_is_user: bool,
    /// Continue mode prefill: keep the final assistant message as prefill without `continue_nudge_prompt`.
    pub continue_prefill: bool,
    /// Explicitly force-activated WorldInfo entries (`WORLDINFO_FORCE_ACTIVATE`).
    pub forced_world_info_refs: Vec<ForcedWorldInfoEntryDto>,
    /// Explicit overrides for `system_prompt` / `scenario` / `mes_example` (also auto-read from `header_meta`).
    pub chat_metadata_overrides: Option<ChatMetadataOverridesDto>,
    /// Character names behavior (`-1=None`, `0=Default`, `1=Completion`, `2=Content`).
    pub names_behavior: Option<i32>,
    /// Whether multimodal image attachments from `extra.media` should be inlined.
    pub accepts_images: Option<bool>,
    /// Optional overrides for `power_user.reasoning` prompt injection settings.
    pub reasoning_prefix: Option<String>,
    pub reasoning_suffix: Option<String>,
    pub reasoning_separator: Option<String>,
    pub reasoning_add_to_prompts: Option<bool>,
    pub reasoning_max_additions: Option<usize>,
    /// Optional live context token limit override (takes precedence over `preset.openai_max_context`).
    pub max_context: Option<usize>,
    /// Optional live response token limit override (takes precedence over `preset.openai_max_tokens`).
    pub max_response_tokens: Option<usize>,
    /// Optional override for WorldInfo compilation strategy (`legacy` / `compiler_local` / `compiler_llm`).
    pub world_info_compiler_mode: Option<WorldInfoCompilerMode>,
}

impl Default for CompileChatContextInput {
    fn default() -> Self {
        Self {
            chat_ref: None,
            stable_chat_id: String::new(),
            generation_type: "normal".to_string(),
            preset_name: None,
            inline_preset: None,
            connection_ref: None,
            model_id: None,
            user_name: None,
            persona_description: None,
            extra_world_books: Vec::new(),
            compilation_mode: CompilationMode::Standard,
            read_only_preview: false,
            agent_system_prompt: None,
            agent_task_prompt: None,
            cache_scope_suffix: None,
            up_to_message_count: None,
            world_info_budget_pct: None,
            world_info_hard_token_cap: None,
            include_world_info: true,
            evaluate_ejs: true,
            extension_prompts: Vec::new(),
            active_character_name: None,
            group_member_names: Vec::new(),
            quiet_prompt: None,
            quiet_image: None,
            impersonate_prompt: None,
            continue_mode: false,
            character_id: None,
            inline_messages: None,
            inline_header_meta: None,
            group_generation_mode: None,
            group_join_prefix: None,
            group_join_suffix: None,
            group_member_character_ids: Vec::new(),
            group_nudge_prompt: None,
            tool_token_overhead: 0,
            strip_old_tool_calls: false,
            literal_tail_prompt: None,
            prompt_bias: None,
            prompt_bias_is_user: false,
            continue_prefill: false,
            forced_world_info_refs: Vec::new(),
            chat_metadata_overrides: None,
            names_behavior: None,
            accepts_images: None,
            reasoning_prefix: None,
            reasoning_suffix: None,
            reasoning_separator: None,
            reasoning_add_to_prompts: None,
            reasoning_max_additions: None,
            max_context: None,
            max_response_tokens: None,
            world_info_compiler_mode: None,
        }
    }
}

impl From<CompileChatContextRequest> for CompileChatContextInput {
    fn from(req: CompileChatContextRequest) -> Self {
        Self {
            chat_ref: Some(req.chat_ref),
            stable_chat_id: req.stable_chat_id,
            generation_type: req.generation_type,
            preset_name: req.preset_name,
            inline_preset: req.inline_preset,
            connection_ref: req.connection_ref,
            model_id: req.model_id,
            user_name: req.user_name,
            persona_description: req.persona_description,
            extra_world_books: req.extra_world_books,
            compilation_mode: req.compilation_mode,
            read_only_preview: req.read_only_preview,
            agent_system_prompt: req.agent_system_prompt,
            agent_task_prompt: req.agent_task_prompt,
            cache_scope_suffix: req.cache_scope_suffix,
            up_to_message_count: req.up_to_message_count,
            world_info_budget_pct: req.world_info_budget_pct,
            world_info_hard_token_cap: req.world_info_hard_token_cap,
            include_world_info: req.include_world_info,
            evaluate_ejs: req.evaluate_ejs,
            extension_prompts: req.extension_prompts,
            active_character_name: req.active_character_name,
            group_member_names: req.group_member_names,
            quiet_prompt: req.quiet_prompt,
            quiet_image: req.quiet_image,
            impersonate_prompt: req.impersonate_prompt,
            continue_mode: req.continue_mode,
            character_id: req.character_id,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct ResolvedCardFields {
    pub(super) system_prompt: Option<String>,
    pub(super) description: Option<String>,
    pub(super) personality: Option<String>,
    pub(super) scenario: Option<String>,
    pub(super) mes_example: Option<String>,
    pub(super) depth_prompt_scan_text: Option<String>,
    pub(super) group_depth_prompts: Vec<ExtensionPromptDto>,
}

#[derive(Debug, Clone)]
pub(super) struct ReasoningPromptConfig {
    pub(super) add_to_prompts: bool,
    pub(super) max_additions: usize,
    pub(super) prefix: String,
    pub(super) suffix: String,
    pub(super) separator: String,
}

impl Default for ReasoningPromptConfig {
    fn default() -> Self {
        Self {
            add_to_prompts: false,
            max_additions: 1,
            prefix: "<think>\n".to_string(),
            suffix: "\n</think>".to_string(),
            separator: "\n\n".to_string(),
        }
    }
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
    pub evaluate_ejs: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct CompileSessionContextRequest {
    pub session_id: String,
    pub invocation_id: String,
    pub profile: ResolvedAgentProfile,
    pub visible_tools: Vec<AgentModelTool>,
    pub session_groups: Vec<Vec<AgentModelMessage>>,
    pub accepts_images: bool,
    pub evaluate_ejs: Option<bool>,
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
    /// True when compilation ran in read-only preview mode (explicit preview or inline/unpersisted chat).
    pub read_only_preview: bool,
    pub next_variables: Map<String, Value>,
    pub next_global_variables: Option<Map<String, Value>>,
    pub next_global_variable_ops: Vec<GlobalVariableOp>,
    pub next_message_variables: Option<Map<String, Value>>,
    pub next_character_variables: Option<(String, Map<String, Value>)>,
    pub next_preset_variables: Option<(String, Map<String, Value>)>,
    pub next_scene_working_set: SceneWorkingSet,
    pub provenance: PromptProvenanceDto,
    pub preset_tool_definitions: Vec<Value>,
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
        if !self.preset_tool_definitions.is_empty() && !payload.contains_key("tools") {
            payload.insert(
                "tools".to_string(),
                Value::Array(self.preset_tool_definitions.clone()),
            );
        }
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
    pub(super) preset_tool_definitions: Vec<Value>,
}
