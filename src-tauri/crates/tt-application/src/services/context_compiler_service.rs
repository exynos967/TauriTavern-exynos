use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::dto::tokenization_dto::TextTokenCountRequestDto;
use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::agent_profile_service::{
    ensure_profile_model_configured, materialize_agent_system_prompt,
};
use crate::services::chat_completion_service::{
    CACHE_HISTORY_END_FIELD, CACHE_SCOPE_FIELD, CACHE_STATIC_PREFIX_END_FIELD, PROVENANCE_FIELD,
    STABLE_CHAT_ID_FIELD,
};
use crate::services::chat_payload_loader::load_chat_header_and_messages;
use crate::services::chat_state_service::ChatStateService;
use crate::services::llm_connection_service::LlmConnectionService;
use crate::services::prompt_template_service::{
    PromptTemplateService, TemplateSessionInit, merge_persistent_injects,
};
use crate::services::regex_service::RegexService;
use crate::services::tokenization_service::TokenizationService;
use crate::services::world_info_engine_service::{
    WorldInfoActivationRequest, WorldInfoActivationResult, WorldInfoEngineService,
};
use tt_contracts::context_compiler::{CompilationMode, ExtensionPromptDto};
use tt_contracts::llm_ir::{
    CanonicalMessage, CanonicalRole, CanonicalToolCall, CanonicalToolResultMeta,
};
use tt_contracts::observability::{
    PromptProvenanceDto, ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
};
use tt_contracts::prompt_template::TemplateEvalMode;
use tt_contracts::tavern_helper::TavernRegexQueryDto;
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::profile::{
    AgentContextPolicy, AgentModelBindingMode, AgentPresetBindingMode, AgentPresetRef,
    ResolvedAgentProfile,
};
use tt_domain::models::agent::{
    AgentChatRef, AgentInvocationExitPolicy, AgentModelContentPart, AgentModelMessage,
    AgentModelRole, AgentModelTool, AgentToolResult,
};
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet, extract_message_vars};
use tt_domain::models::preset::{PresetDocument, PresetType};
use tt_domain::models::regex_script::{RegexExecutionOptions, RegexPlacement, RegexScript};
use tt_domain::models::tool::{ToolArguments, ToolId, ToolInvocation};
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
use tt_domain::models::world_info::{WorldBookScope, WorldInfoInsertionStrategy};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

const DEFAULT_CONTEXT_LIMIT: usize = 16_384;
const DEFAULT_RESPONSE_TOKENS: usize = 1_024;
const DEFAULT_TOKENIZER_MODEL: &str = "gpt-4o";
const DEFAULT_WI_BUDGET_PCT: f64 = 0.25;
const DEFAULT_WI_HARD_TOKEN_CAP: usize = 4_096;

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
    pub next_variables: Map<String, Value>,
    pub next_global_variables: Option<Map<String, Value>>,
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
        let mut payload = self.generation_parameters.clone();
        payload.insert("stream".to_string(), Value::Bool(stream));
        payload.insert(
            "messages".to_string(),
            Value::Array(self.to_openai_messages()?),
        );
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
        Ok(ChatCompletionGenerateRequestDto { payload })
    }

    pub fn to_openai_messages(&self) -> Result<Vec<Value>, ApplicationError> {
        self.messages
            .iter()
            .enumerate()
            .map(|(idx, msg)| agent_message_to_openai_value(msg, idx))
            .collect()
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

/// Unified Rust-native prompt & context compiler.
///
/// Serves as the single compilation entry point for standard Chat Completion generation,
/// RequestInspector previews, Chat Agent runs (root / SubAgent / Handoff), and Session
/// runs (initial start + compaction rebuild), eliminating all cross-WebView prompt
/// assembly roundtrips (`prompt_assembly_requested`).
pub struct ContextCompilerService {
    world_info_engine: Arc<WorldInfoEngineService>,
    chat_state_service: Arc<ChatStateService>,
    prompt_template_service: Arc<PromptTemplateService>,
    regex_service: Arc<RegexService>,
    character_repository: Arc<dyn CharacterRepository>,
    chat_repository: Arc<dyn ChatRepository>,
    group_chat_repository: Arc<dyn GroupChatRepository>,
    preset_repository: Arc<dyn PresetRepository>,
    settings_repository: Arc<dyn SettingsRepository>,
    tokenization_service: Arc<TokenizationService>,
    llm_connection_service: Arc<LlmConnectionService>,
}

impl ContextCompilerService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        world_info_engine: Arc<WorldInfoEngineService>,
        chat_state_service: Arc<ChatStateService>,
        prompt_template_service: Arc<PromptTemplateService>,
        regex_service: Arc<RegexService>,
        character_repository: Arc<dyn CharacterRepository>,
        chat_repository: Arc<dyn ChatRepository>,
        group_chat_repository: Arc<dyn GroupChatRepository>,
        preset_repository: Arc<dyn PresetRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
        tokenization_service: Arc<TokenizationService>,
        llm_connection_service: Arc<LlmConnectionService>,
    ) -> Self {
        Self {
            world_info_engine,
            chat_state_service,
            prompt_template_service,
            regex_service,
            character_repository,
            chat_repository,
            group_chat_repository,
            preset_repository,
            settings_repository,
            tokenization_service,
            llm_connection_service,
        }
    }

    /// Compiles a chat context (standard generation, RequestInspector preview, or Chat Agent)
    /// straight from Rust SQLite repositories into the strict 3-segment KV-Cache layout.
    pub async fn compile_chat_context(
        &self,
        request: CompileChatContextRequest,
    ) -> Result<CompiledContext, ApplicationError> {
        let workspace_key =
            workspace_id_for_stable_chat_id(&request.chat_ref, &request.stable_chat_id)?;

        // 1. Load Preset projection & generation parameters.
        let (preset_name, preset_doc) = self
            .load_preset_document(
                request.preset_name.as_deref(),
                request.inline_preset.as_ref(),
            )
            .await?;

        let mut generation_parameters = preset_doc.generation_parameters_map();
        generation_parameters.insert(
            STABLE_CHAT_ID_FIELD.to_string(),
            Value::String(request.stable_chat_id.clone()),
        );

        let accepts_images = false;
        if let (Some(conn_ref), Some(model_id)) = (
            request
                .connection_ref
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
            request.model_id.as_deref().filter(|s| !s.trim().is_empty()),
        ) {
            self.llm_connection_service
                .apply_connection_to_payload(conn_ref, model_id, &mut generation_parameters)
                .await?;
        }
        if !generation_parameters.contains_key("chat_completion_source") {
            generation_parameters.insert(
                "chat_completion_source".to_string(),
                Value::String("openai".to_string()),
            );
        }

        let context_limits = resolve_context_limits(&preset_doc, &generation_parameters);

        // 2. Load Character (when character chat) and Chat history directly from SQLite.
        let character: Option<Arc<Character>> = match &request.chat_ref {
            AgentChatRef::Character { character_id, .. } => {
                crate::services::prompt_template_service::load_optional_character(
                    self.character_repository.as_ref(),
                    character_id,
                )
                .await?
            }
            AgentChatRef::Group { .. } => None,
        };

        let (header_meta, raw_messages) = self
            .load_chat_history(&request.chat_ref, request.up_to_message_count)
            .await?;

        // 3. Resolve unified branch/swipe state version & global variables.
        let effective_state = self
            .chat_state_service
            .resolve_effective_state(&workspace_key, &raw_messages, None, header_meta.as_ref())
            .await?;
        let global_variables = self.chat_state_service.get_global_variables().await?;
        let message_variables = raw_messages
            .last()
            .map(extract_message_vars)
            .unwrap_or_default();
        let materialize_initial =
            effective_state.state_id.is_empty() && effective_state.variables.is_empty();

        let user_name = request
            .user_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "User".to_string());
        let char_name = character
            .as_ref()
            .map(|c| c.name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Assistant".to_string());

        let (last_message, last_user_message, last_char_message) =
            extract_recent_role_texts(&raw_messages);

        let deterministic_seed = derive_seed(
            &request.stable_chat_id,
            raw_messages.len(),
            &request.generation_type,
        );

        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name: user_name.clone(),
            char_name: char_name.clone(),
            group_names: None,
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            persona: request.persona_description.clone(),
            mes_examples: character.as_ref().map(|c| c.mes_example.clone()),
            system_prompt: character.as_ref().map(|c| c.data.system_prompt.clone()),
            post_history_instructions: character
                .as_ref()
                .map(|c| c.data.post_history_instructions.clone()),
            creator_notes: character.as_ref().map(|c| c.creator_notes.clone()),
            character_version: character.as_ref().map(|c| c.character_version.clone()),
            first_message: character.as_ref().map(|c| c.first_mes.clone()),
            alternate_greetings: character
                .as_ref()
                .map(|c| c.data.alternate_greetings.clone())
                .unwrap_or_default(),
            model: generation_parameters
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            last_message,
            last_user_message,
            last_char_message,
            last_message_id: raw_messages.len().checked_sub(1).map(|i| i as i64),
            current_swipe_id: raw_messages
                .last()
                .and_then(|m| m.get("swipe_id"))
                .and_then(Value::as_i64),
            input: None,
            local_variables: effective_state.variables.clone(),
            global_variables: global_variables.clone(),
            outlets: HashMap::new(),
            seed: deterministic_seed,
            now: None,
        });

        // 4. Collect scoped WorldBooks, preload 3-layer Regex scripts, and start unified EJS + Macro session.
        let scoped_books = collect_scoped_world_books(
            character.as_deref(),
            header_meta.as_ref(),
            &request.extra_world_books,
        );
        let active_world_books: Vec<String> =
            scoped_books.iter().map(|(_, name)| name.clone()).collect();

        let regex_scripts: Vec<RegexScript> = self
            .regex_service
            .list_effective_regexes(
                character.as_ref().map(|c| c.name.as_str()),
                Some(preset_name.as_str()),
                &TavernRegexQueryDto::default(),
            )
            .await?
            .into_iter()
            .map(|scoped| scoped.script)
            .collect();

        let template_session = self
            .prompt_template_service
            .begin_session(TemplateSessionInit {
                mode: if request.read_only_preview {
                    TemplateEvalMode::ReadOnlyPreview
                } else {
                    TemplateEvalMode::Commit
                },
                character: character.clone(),
                chat_messages: raw_messages.clone(),
                active_world_books: active_world_books.clone(),
                global_variables,
                local_variables: effective_state.variables.clone(),
                message_variables,
                evaluate_ejs: request.evaluate_ejs,
                materialize_initial_into_local: materialize_initial,
                macro_engine,
            })
            .await?;

        let world_info = if request.include_world_info && !scoped_books.is_empty() {
            let mut scan_messages: Vec<String> = raw_messages
                .iter()
                .filter_map(|m| m.get("mes").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect();
            scan_messages.extend(
                request
                    .extension_prompts
                    .iter()
                    .filter(|p| p.scan)
                    .map(|p| p.value.clone()),
            );
            let scan = GreenLightScanContext {
                messages: scan_messages,
                total_chat_messages: raw_messages.len(),
                character_name: character.as_ref().map(|c| c.name.clone()),
                character_tags: character
                    .as_ref()
                    .map(|c| c.tags.clone())
                    .unwrap_or_default(),
                persona_description: request.persona_description.clone(),
                character_description: character.as_ref().map(|c| c.description.clone()),
                character_personality: character.as_ref().map(|c| c.personality.clone()),
                character_depth_prompt: character
                    .as_ref()
                    .and_then(|c| c.data.extensions.get("depth_prompt"))
                    .and_then(|v| v.get("prompt"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                scenario: character.as_ref().map(|c| c.scenario.clone()),
                creator_notes: character.as_ref().map(|c| c.creator_notes.clone()),
                timed_state: effective_state.scene_working_set.timed_world_info.clone(),
            };
            let wi_req = WorldInfoActivationRequest {
                scoped_books,
                scan,
                green_light_config: GreenLightConfig {
                    generation_type: request.generation_type.clone(),
                    deterministic_seed,
                    insertion_strategy: WorldInfoInsertionStrategy::Evenly,
                    ..Default::default()
                },
                compilation_mode: request.compilation_mode,
                context_limit: context_limits.context,
                budget_pct: request
                    .world_info_budget_pct
                    .unwrap_or(DEFAULT_WI_BUDGET_PCT),
                hard_token_cap: request
                    .world_info_hard_token_cap
                    .unwrap_or(DEFAULT_WI_HARD_TOKEN_CAP),
                tokenizer_model: context_limits.tokenizer_model.clone(),
                local_embedding_model: LocalEmbeddingModel::default(),
                ..Default::default()
            };
            let wi_macros = template_session.macro_engine_snapshot();
            self.world_info_engine
                .activate_for_context(&wi_req, &wi_macros)
                .await?
        } else {
            WorldInfoActivationResult {
                next_timed_state: effective_state.scene_working_set.timed_world_info.clone(),
                ..Default::default()
            }
        };

        for (outlet_name, outlet_val) in &world_info.outlets {
            template_session.set_outlet(outlet_name.clone(), outlet_val.clone());
        }

        // 5. Assemble the strict 3-segment KV-Cache-friendly prompt.
        let mut messages = Vec::<AgentModelMessage>::new();
        let mut pieces = Vec::<ProvenancePieceDto>::new();
        let mut static_prefix_tokens = 0usize;
        let mut history_tokens = 0usize;
        let mut ephemeral_tail_tokens = 0usize;

        let (preset_static_prompts, preset_tail_prompts) = preset_doc.split_prompt_segments();

        // === SEGMENT 1: Frozen StaticPrefix ===
        let mut static_sections = Vec::<String>::new();

        for p in &preset_static_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if rendered.trim().is_empty() {
                continue;
            }
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            static_prefix_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::Preset,
                identifier: p.identifier.clone(),
                label: if p.name.is_empty() {
                    p.identifier.clone()
                } else {
                    p.name.clone()
                },
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(rendered);
        }

        if let Some(ch) = &character {
            for (id, label, raw) in [
                (
                    "char_system_prompt",
                    "Character System Prompt",
                    ch.data.system_prompt.as_str(),
                ),
                (
                    "char_description",
                    "Character Description",
                    ch.description.as_str(),
                ),
                (
                    "char_personality",
                    "Character Personality",
                    ch.personality.as_str(),
                ),
                ("char_scenario", "Scenario", ch.scenario.as_str()),
                (
                    "char_mes_example",
                    "Example Dialogue",
                    ch.mes_example.as_str(),
                ),
            ] {
                if raw.trim().is_empty() {
                    continue;
                }
                let rendered = template_session
                    .evaluate_segment(raw, &format!("character:{id}"), None)
                    .await?;
                if rendered.trim().is_empty() {
                    continue;
                }
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                static_prefix_tokens += tok;
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::StaticPrefix,
                    source_kind: ProvenanceSourceKind::Character,
                    identifier: id.to_string(),
                    label: label.to_string(),
                    tokens: tok,
                    cache_pinned: true,
                    message_index: Some(0),
                });
                static_sections.push(rendered);
            }
        }

        if let Some(persona) = request
            .persona_description
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let rendered = template_session
                .evaluate_segment(persona, "persona:description", None)
                .await?;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            static_prefix_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::Persona,
                identifier: "persona_description".to_string(),
                label: "Persona".to_string(),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(rendered);
        }

        // WorldInfo L0 Catalog (deterministic, <= 2,000 tokens).
        if !world_info.l0_catalog_text.is_empty() {
            let block = format!(
                "<worldinfo_catalog>\n{}\n</worldinfo_catalog>",
                world_info.l0_catalog_text
            );
            static_prefix_tokens += world_info.l0_catalog_tokens;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::WorldinfoL0,
                identifier: "worldinfo_l0_catalog".to_string(),
                label: "WorldInfo L0 Catalog".to_string(),
                tokens: world_info.l0_catalog_tokens,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(block);
        }

        // Core Constant (Blue-Light) WorldInfo entries (EJS + Macro + WorldInfo prompt regex).
        for item in &world_info.static_constant_entries {
            let source_label = format!("worldinfo:{}", item.entry.canonical_ref());
            let evaluated = template_session
                .evaluate_segment(&item.rendered_text, &source_label, None)
                .await?;
            let wi_macros = template_session.macro_engine_snapshot();
            let rendered = RegexService::apply_preloaded_scripts(
                &regex_scripts,
                &evaluated,
                RegexExecutionOptions {
                    placement: Some(RegexPlacement::WorldInfo),
                    is_markdown: false,
                    is_prompt: true,
                    is_edit: false,
                    depth: None,
                },
                Some(&wi_macros),
            )?;
            if rendered.trim().is_empty() {
                continue;
            }
            let tok = if rendered == item.rendered_text {
                item.tokens
            } else {
                self.count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await
            };
            static_prefix_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::WorldinfoL2,
                identifier: item.entry.canonical_ref(),
                label: if item.entry.comment.is_empty() {
                    item.entry.canonical_ref()
                } else {
                    item.entry.comment.clone()
                },
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(rendered);
        }

        // Static persistent `@INJECT` blocks explicitly pinned to StaticPrefix.
        for inject in &effective_state.scene_working_set.persistent_injects {
            if !inject.static_prefix || inject.content.trim().is_empty() {
                continue;
            }
            let rendered = template_session
                .evaluate_segment(&inject.content, &format!("inject:{}", inject.id), None)
                .await?;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            static_prefix_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Static Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(rendered);
        }

        // Static `@INJECT` directives emitted dynamically during Segment 1 template evaluation.
        let mut emitted_static_inject_ids = std::collections::HashSet::<String>::new();
        for inject in template_session
            .take_injects()
            .into_iter()
            .filter(|i| i.static_prefix && !i.content.trim().is_empty())
        {
            emitted_static_inject_ids.insert(inject.id.clone());
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &inject.content)
                .await;
            static_prefix_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Static Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(inject.content);
        }

        // Consolidate all StaticPrefix sections (Preset + Character + Persona + L0 + Constant WI +
        // Agent system prompt) into a single System message so KV Cache prefixes and provider
        // system-block layouts stay strictly aligned at `messages[0]`.
        let mut has_agent_system_prompt = false;
        if let Some(agent_sys) = request
            .agent_system_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            has_agent_system_prompt = true;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, agent_sys)
                .await;
            static_prefix_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::AgentSystem,
                identifier: "agentSystemPrompt".to_string(),
                label: "Agent System Prompt".to_string(),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(agent_sys.to_owned());
        }

        if !static_sections.is_empty() {
            messages.push(AgentModelMessage {
                role: AgentModelRole::System,
                parts: vec![AgentModelContentPart::Text {
                    text: static_sections.join("\n\n"),
                }],
                provider_metadata: if has_agent_system_prompt {
                    json!({ "promptComponent": "agentSystemPrompt" })
                } else {
                    Value::Null
                },
            });
        }

        let static_prefix_end_index = messages.len();

        // === SEGMENT 2: Append-Only Immutable Chat History ===
        // Strict invariant: NEVER insert dynamic worldinfo or mutable variable blocks here.
        let history_macros = template_session.macro_engine_snapshot();
        let chat_locator = format_chat_ref_locator(&request.chat_ref);
        let total_history = raw_messages.len();
        for (chat_idx, raw_msg) in raw_messages.iter().enumerate() {
            let depth = total_history.saturating_sub(1).saturating_sub(chat_idx) as i32;
            let Some(model_msg) = convert_chat_record_to_model_message(
                raw_msg,
                chat_idx,
                &chat_locator,
                &history_macros,
                &regex_scripts,
                depth,
            )?
            else {
                continue;
            };
            let msg_idx = messages.len();
            let text_preview = message_plain_text(&model_msg);
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &text_preview)
                .await;
            history_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::History,
                source_kind: ProvenanceSourceKind::Chat,
                identifier: format!("chat:{chat_idx}"),
                label: format!("Message #{chat_idx}"),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(msg_idx),
            });
            messages.push(model_msg);
        }

        // Runtime prompts use ST positions (before prompt, after prompt, in-chat depth).
        // Insert from the back so equal-depth entries keep their original order.
        let history_len = messages.len() - static_prefix_end_index;
        let mut extensions = Vec::new();
        for prompt in &request.extension_prompts {
            let index = match prompt.position {
                2 => 0,
                0 => static_prefix_end_index,
                1 => static_prefix_end_index + history_len.saturating_sub(prompt.depth),
                _ => continue,
            };
            let text = template_session
                .evaluate_segment(
                    &prompt.value,
                    &format!("extension:{}", prompt.identifier),
                    None,
                )
                .await?;
            if text.trim().is_empty() {
                continue;
            }
            let tokens = self
                .count_tokens(&context_limits.tokenizer_model, &text)
                .await;
            let role = match prompt.role {
                1 => AgentModelRole::User,
                2 => AgentModelRole::Assistant,
                _ => AgentModelRole::System,
            };
            extensions.push((
                index,
                prompt,
                tokens,
                AgentModelMessage {
                    role,
                    parts: vec![AgentModelContentPart::Text { text }],
                    provider_metadata: Value::Null,
                },
            ));
        }
        extensions.sort_by_key(|(index, _, _, _)| *index);
        let mut static_prefix_end_index = static_prefix_end_index;
        for (index, prompt, tokens, message) in extensions.into_iter().rev() {
            for piece in &mut pieces {
                if let Some(i) = &mut piece.message_index
                    && *i >= index
                {
                    *i += 1;
                }
            }
            let segment = if prompt.position == 1 {
                history_tokens += tokens;
                ProvenanceSegmentKind::History
            } else {
                static_prefix_end_index += 1;
                static_prefix_tokens += tokens;
                ProvenanceSegmentKind::StaticPrefix
            };
            pieces.push(ProvenancePieceDto {
                segment,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: format!("extension:{}", prompt.identifier),
                label: prompt.identifier.clone(),
                tokens,
                cache_pinned: false,
                message_index: Some(index),
            });
            messages.insert(index, message);
        }
        let history_end_index = messages.len();

        // === SEGMENT 3: Ephemeral Tail (Dynamic Reference Zone, never persisted to history) ===
        let mut tail_sections = Vec::<String>::new();

        if !world_info.ephemeral_dynamic_entries.is_empty() {
            let mut wi_blocks = Vec::with_capacity(world_info.ephemeral_dynamic_entries.len());
            for item in &world_info.ephemeral_dynamic_entries {
                let source_label = format!("worldinfo:{}", item.entry.canonical_ref());
                let evaluated = template_session
                    .evaluate_segment(&item.rendered_text, &source_label, None)
                    .await?;
                let wi_macros = template_session.macro_engine_snapshot();
                let rendered = RegexService::apply_preloaded_scripts(
                    &regex_scripts,
                    &evaluated,
                    RegexExecutionOptions {
                        placement: Some(RegexPlacement::WorldInfo),
                        is_markdown: false,
                        is_prompt: true,
                        is_edit: false,
                        depth: None,
                    },
                    Some(&wi_macros),
                )?;
                if rendered.trim().is_empty() {
                    continue;
                }
                let tok = if rendered == item.rendered_text {
                    item.tokens
                } else {
                    self.count_tokens(&context_limits.tokenizer_model, &rendered)
                        .await
                };
                ephemeral_tail_tokens += tok;
                let source_kind = match item.level {
                    tt_contracts::observability::WorldInfoInjectedLevel::L1 => {
                        ProvenanceSourceKind::WorldinfoL1
                    }
                    _ => ProvenanceSourceKind::WorldinfoL2,
                };
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind,
                    identifier: item.entry.canonical_ref(),
                    label: if item.entry.comment.is_empty() {
                        item.entry.canonical_ref()
                    } else {
                        item.entry.comment.clone()
                    },
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(history_end_index),
                });
                wi_blocks.push(rendered);
            }
            if !wi_blocks.is_empty() {
                tail_sections.push(format!(
                    "<worldinfo_context>\n{}\n</worldinfo_context>",
                    wi_blocks.join("\n\n")
                ));
            }
        }

        // Dynamic persisted `@INJECT` entries from branch state.
        let mut dynamic_injects: Vec<_> = effective_state
            .scene_working_set
            .persistent_injects
            .iter()
            .filter(|i| !i.static_prefix && !i.content.trim().is_empty())
            .collect();
        dynamic_injects.sort_by_key(|i| i.priority);
        for inject in dynamic_injects {
            let rendered = template_session
                .evaluate_segment(&inject.content, &format!("inject:{}", inject.id), None)
                .await?;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            ephemeral_tail_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Dynamic Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(history_end_index),
            });
            tail_sections.push(rendered);
        }

        if !effective_state.scene_working_set.active_anchors.is_empty() {
            let anchor_text = format!(
                "<scene_anchors>\n{}\n</scene_anchors>",
                effective_state.scene_working_set.active_anchors.join("\n")
            );
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &anchor_text)
                .await;
            ephemeral_tail_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::SceneState,
                identifier: "scene_anchors".to_string(),
                label: "Scene Anchors".to_string(),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(history_end_index),
            });
            tail_sections.push(anchor_text);
        }

        for p in &preset_tail_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if rendered.trim().is_empty() {
                continue;
            }
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            ephemeral_tail_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::Preset,
                identifier: p.identifier.clone(),
                label: if p.name.is_empty() {
                    p.identifier.clone()
                } else {
                    p.name.clone()
                },
                tokens: tok,
                cache_pinned: false,
                message_index: Some(history_end_index),
            });
            tail_sections.push(rendered);
        }

        if let Some(post_instr) = character
            .as_ref()
            .map(|c| c.data.post_history_instructions.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            let rendered = template_session
                .evaluate_segment(post_instr, "character:post_history_instructions", None)
                .await?;
            if !rendered.trim().is_empty() {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                ephemeral_tail_tokens += tok;
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::Character,
                    identifier: "post_history_instructions".to_string(),
                    label: "Post-History Instructions".to_string(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(history_end_index),
                });
                tail_sections.push(rendered);
            }
        }

        // Dynamic `@INJECT` directives emitted during template evaluation across any segment.
        let mut emitted_dynamic_injects: Vec<_> = template_session
            .take_injects()
            .into_iter()
            .filter(|i| !emitted_static_inject_ids.contains(&i.id) && !i.content.trim().is_empty())
            .collect();
        emitted_dynamic_injects.sort_by_key(|i| i.priority);
        for inject in emitted_dynamic_injects {
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &inject.content)
                .await;
            ephemeral_tail_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Template @INJECT: {}", inject.id),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(history_end_index),
            });
            tail_sections.push(inject.content);
        }

        if !tail_sections.is_empty() {
            messages.push(AgentModelMessage {
                role: AgentModelRole::System,
                parts: vec![AgentModelContentPart::Text {
                    text: tail_sections.join("\n\n"),
                }],
                provider_metadata: Value::Null,
            });
        }

        if let Some(task_prompt) = request
            .agent_task_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let msg_idx = messages.len();
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, task_prompt)
                .await;
            ephemeral_tail_tokens += tok;
            pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::AgentTask,
                identifier: "agentTask".to_string(),
                label: "Agent Task".to_string(),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(msg_idx),
            });
            messages.push(AgentModelMessage {
                role: AgentModelRole::User,
                parts: vec![AgentModelContentPart::Text {
                    text: task_prompt.to_owned(),
                }],
                provider_metadata: json!({ "promptComponent": "agentTask" }),
            });
        }

        let cache_scope = match request.cache_scope_suffix.as_deref() {
            Some(suffix) if !suffix.trim().is_empty() => format!("{workspace_key}:{suffix}"),
            _ => workspace_key,
        };

        let (finalized_tpl, template_trace) = template_session.finalize().into_trace();

        let mut next_scene_working_set = effective_state.scene_working_set.clone();
        next_scene_working_set.timed_world_info = world_info.next_timed_state.clone();
        merge_persistent_injects(
            &mut next_scene_working_set.persistent_injects,
            &finalized_tpl.injects,
        );

        let next_variables = finalized_tpl.local_variables;
        let next_global_variables = finalized_tpl
            .global_dirty
            .then_some(finalized_tpl.global_variables);

        let total_tokens = static_prefix_tokens + history_tokens + ephemeral_tail_tokens;
        let provenance = PromptProvenanceDto {
            static_prefix_end_index,
            history_end_index,
            total_tokens,
            static_prefix_tokens,
            history_tokens,
            ephemeral_tail_tokens,
            pieces,
            world_info_trace: Some(world_info.trace.clone()),
            template_trace,
        };

        Ok(CompiledContext {
            mode: request.compilation_mode,
            messages,
            static_prefix_end_index,
            history_end_index,
            generation_parameters,
            context_limits,
            cache_scope,
            preset_name,
            accepts_images,
            active_world_books,
            world_info,
            macro_engine: Arc::new(finalized_tpl.macro_engine),
            state_binding: raw_messages
                .last()
                .filter(|_| request.generation_type != "swipe")
                .map(
                    |last| tt_ports::repositories::chat_state_repository::ChatStateBinding {
                        chat_ref: request.chat_ref.clone(),
                        message_index: raw_messages.len() - 1,
                        swipe_id: last["swipe_id"].as_u64().unwrap_or(0) as usize,
                        message_variables: None,
                    },
                ),
            effective_state,
            next_variables,
            next_global_variables,
            next_scene_working_set,
            provenance,
        })
    }

    /// Compiles a Chat Agent invocation (Root, Delegated SubAgent, or Handoff) 100% in-process
    /// in Rust without any cross-WebView `prompt_assembly_requested` roundtrip.
    pub async fn compile_agent_invocation(
        &self,
        request: CompileAgentInvocationRequest,
    ) -> Result<CompiledContext, ApplicationError> {
        ensure_profile_model_configured(&request.profile)?;
        let agent_system_prompt = materialize_agent_system_prompt(
            &request.visible_tools,
            &request.profile,
            request.exit_policy,
        );

        let (preset_name, inline_preset) = self
            .resolve_profile_preset(&request.profile, request.root_prompt_snapshot.as_ref())
            .await?;

        let (connection_ref, model_id, fallback_conn_params) = self
            .resolve_profile_model_params(&request.profile, request.root_prompt_snapshot.as_ref())
            .await?;

        let chat_ref = request.chat_ref.clone().unwrap_or(AgentChatRef::Group {
            chat_id: request.stable_chat_id.clone(),
        });

        let mut compiled = self
            .compile_chat_context(CompileChatContextRequest {
                chat_ref,
                stable_chat_id: request.stable_chat_id.clone(),
                generation_type: request.generation_type,
                preset_name,
                inline_preset,
                connection_ref,
                model_id,
                user_name: None,
                persona_description: None,
                extra_world_books: Vec::new(),
                compilation_mode: CompilationMode::Agent,
                read_only_preview: true,
                agent_system_prompt: Some(agent_system_prompt),
                agent_task_prompt: request.agent_task_prompt,
                cache_scope_suffix: Some(request.invocation_id),
                up_to_message_count: request.up_to_message_count,
                world_info_budget_pct: None,
                world_info_hard_token_cap: None,
                evaluate_ejs: true,
                extension_prompts: Vec::new(),
                include_world_info: request.profile.context.include_activated_world_info,
            })
            .await?;

        for (k, v) in fallback_conn_params {
            compiled.generation_parameters.insert(k, v);
        }

        // Inherit any remaining root generation parameters (e.g. custom endpoints) when profile
        // uses `CurrentPromptSnapshot` model mode, without clobbering captured model bindings.
        if request.profile.model.mode == AgentModelBindingMode::CurrentPromptSnapshot
            && let Some(root_gen) = request.root_prompt_snapshot.as_ref().and_then(|s| {
                s.get("generationParameters")
                    .or_else(|| s.get("chatCompletionPayload"))
                    .or_else(|| s.get("generateData"))
                    .and_then(Value::as_object)
            })
        {
            for (k, v) in root_gen {
                if !matches!(
                    k.as_str(),
                    "messages" | "prompt" | "tools" | "tool_choice" | "stream"
                ) {
                    compiled
                        .generation_parameters
                        .entry(k.clone())
                        .or_insert_with(|| v.clone());
                }
            }
        }

        // Preserve captured macro context from root frozen snapshot when present so child
        // workspace skills and shell JS render identical frozen macro values.
        if let Some(root_snap) = request.root_prompt_snapshot.as_ref()
            && let Some(macro_ctx) = root_snap.pointer("/frozenRunInputSnapshot/macroContext")
            && let Ok(captured_macros) = MacroEngine::from_context(
                macro_ctx,
                root_snap.pointer("/frozenRunInputSnapshot/promptInputs/extensionPrompts"),
            )
        {
            compiled.macro_engine = Arc::new(captured_macros);
        }

        Ok(compiled)
    }

    /// Compiles a persistent Session run (both initial start and context-compaction rebuild)
    /// 100% in-process in Rust without any frontend broker roundtrip.
    pub async fn compile_session_context(
        &self,
        request: CompileSessionContextRequest,
    ) -> Result<CompiledContext, ApplicationError> {
        ensure_profile_model_configured(&request.profile)?;
        let agent_system_prompt = materialize_agent_system_prompt(
            &request.visible_tools,
            &request.profile,
            AgentInvocationExitPolicy::ReplyAllowed,
        );

        let (preset_name, inline_preset) =
            self.resolve_profile_preset(&request.profile, None).await?;
        let (resolved_preset_name, preset_doc) = self
            .load_preset_document(preset_name.as_deref(), inline_preset.as_ref())
            .await?;

        let mut generation_parameters = preset_doc.generation_parameters_map();
        let (connection_ref, model_id, fallback_conn_params) = self
            .resolve_profile_model_params(&request.profile, None)
            .await?;
        let accepts_images = request.accepts_images;
        if let (Some(conn_ref), Some(model_id)) = (connection_ref.as_deref(), model_id.as_deref()) {
            self.llm_connection_service
                .apply_connection_to_payload(conn_ref, model_id, &mut generation_parameters)
                .await?;
        }
        for (k, v) in fallback_conn_params {
            generation_parameters.entry(k).or_insert(v);
        }
        if !generation_parameters.contains_key("chat_completion_source") {
            generation_parameters.insert(
                "chat_completion_source".to_string(),
                Value::String("openai".to_string()),
            );
        }

        let context_limits = resolve_context_limits(&preset_doc, &generation_parameters);
        let global_variables = self.chat_state_service.get_global_variables().await?;
        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name: "User".to_string(),
            char_name: request.profile.display_name.clone(),
            model: generation_parameters
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            global_variables: global_variables.clone(),
            seed: derive_seed(&request.session_id, request.session_groups.len(), "session"),
            ..Default::default()
        });
        let template_session = self
            .prompt_template_service
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::ReadOnlyPreview,
                character: None,
                chat_messages: Vec::new(),
                active_world_books: Vec::new(),
                global_variables,
                local_variables: Map::new(),
                message_variables: Map::new(),
                evaluate_ejs: true,
                materialize_initial_into_local: false,
                macro_engine,
            })
            .await?;

        let (preset_static_prompts, preset_tail_prompts) = preset_doc.split_prompt_segments();
        let mut messages = Vec::<AgentModelMessage>::new();
        let mut pieces = Vec::<ProvenancePieceDto>::new();
        let mut static_prefix_tokens = 0usize;
        let mut history_tokens = 0usize;
        let mut ephemeral_tail_tokens = 0usize;

        // === Segment 1: StaticPrefix ===
        let mut static_blocks = Vec::<String>::new();
        for p in &preset_static_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if !rendered.trim().is_empty() {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                static_prefix_tokens += tok;
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::StaticPrefix,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: p.identifier.clone(),
                    label: if p.name.is_empty() {
                        p.identifier.clone()
                    } else {
                        p.name.clone()
                    },
                    tokens: tok,
                    cache_pinned: true,
                    message_index: Some(0),
                });
                static_blocks.push(rendered);
            }
        }
        let sys_tok = self
            .count_tokens(&context_limits.tokenizer_model, &agent_system_prompt)
            .await;
        static_prefix_tokens += sys_tok;
        pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::AgentSystem,
            identifier: "agentSystemPrompt".to_string(),
            label: "Agent System Prompt".to_string(),
            tokens: sys_tok,
            cache_pinned: true,
            message_index: Some(0),
        });
        static_blocks.push(agent_system_prompt);
        messages.push(AgentModelMessage {
            role: AgentModelRole::System,
            parts: vec![AgentModelContentPart::Text {
                text: static_blocks.join("\n\n"),
            }],
            provider_metadata: json!({ "promptComponent": "agentSystemPrompt" }),
        });

        let static_prefix_end_index = messages.len();

        // === Segment 2: Append-Only Session History ===
        for (group_idx, group) in request.session_groups.into_iter().enumerate() {
            for msg in group {
                let msg_idx = messages.len();
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &message_plain_text(&msg))
                    .await;
                history_tokens += tok;
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::History,
                    source_kind: ProvenanceSourceKind::Chat,
                    identifier: format!("session_group:{group_idx}"),
                    label: format!("Session Turn #{group_idx}"),
                    tokens: tok,
                    cache_pinned: true,
                    message_index: Some(msg_idx),
                });
                messages.push(msg);
            }
        }
        let history_end_index = messages.len();

        // === Segment 3: EphemeralTail ===
        let mut tail_blocks = Vec::<String>::new();
        for p in &preset_tail_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if !rendered.trim().is_empty() {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                ephemeral_tail_tokens += tok;
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: p.identifier.clone(),
                    label: p.name.clone(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(history_end_index),
                });
                tail_blocks.push(rendered);
            }
        }
        if !tail_blocks.is_empty() {
            messages.push(AgentModelMessage {
                role: AgentModelRole::System,
                parts: vec![AgentModelContentPart::Text {
                    text: tail_blocks.join("\n\n"),
                }],
                provider_metadata: Value::Null,
            });
        }

        let (finalized_tpl, template_trace) = template_session.finalize().into_trace();
        let cache_scope = format!("session:{}:{}", request.session_id, request.invocation_id);
        let total_tokens = static_prefix_tokens + history_tokens + ephemeral_tail_tokens;
        let provenance = PromptProvenanceDto {
            static_prefix_end_index,
            history_end_index,
            total_tokens,
            static_prefix_tokens,
            history_tokens,
            ephemeral_tail_tokens,
            pieces,
            world_info_trace: None,
            template_trace,
        };

        let empty_state = ChatStateVersion::empty_root(
            &request.session_id,
            chrono::Utc::now().timestamp_millis(),
        );

        Ok(CompiledContext {
            mode: CompilationMode::Agent,
            messages,
            static_prefix_end_index,
            history_end_index,
            generation_parameters,
            context_limits,
            cache_scope,
            preset_name: resolved_preset_name,
            accepts_images,
            active_world_books: Vec::new(),
            world_info: WorldInfoActivationResult::default(),
            macro_engine: Arc::new(finalized_tpl.macro_engine),
            state_binding: None,
            effective_state: empty_state,
            next_variables: Map::new(),
            next_global_variables: None,
            next_scene_working_set: SceneWorkingSet::default(),
            provenance,
        })
    }

    async fn load_preset_document(
        &self,
        preset_name: Option<&str>,
        inline_preset: Option<&Value>,
    ) -> Result<(String, PresetDocument), ApplicationError> {
        if let Some(inline) = inline_preset {
            let doc = PresetDocument::from_value(inline)?;
            let name = if doc.name.is_empty() {
                preset_name.unwrap_or("Default").to_string()
            } else {
                doc.name.clone()
            };
            return Ok((name, doc));
        }

        if let Some(name) = preset_name.map(str::trim).filter(|s| !s.is_empty()) {
            return self.load_named_openai_preset(name, false).await;
        }

        // Resolve user's active OpenAI preset from user settings; only explicit NotFound / unset
        // falls back to built-in Default. Storage, settings-schema, missing custom preset, and
        // preset-parse errors propagate fail-fast with exact locator context.
        let stored = match self.settings_repository.load_user_settings().await {
            Ok(stored) => stored,
            Err(tt_domain::errors::DomainError::NotFound(_)) => {
                return Ok(("Default".to_string(), PresetDocument::default()));
            }
            Err(err) => {
                return Err(ApplicationError::InternalError(format!(
                    "context_compiler.settings_load_failed: failed to load user settings for active OpenAI preset: {err}"
                )));
            }
        };
        let active_name = stored
            .settings
            .get::<String>(&["oai_settings", "preset_settings_openai"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_active_preset_setting: invalid `oai_settings.preset_settings_openai`: {err}"
                ))
            })?;
        let Some(active_name) = active_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(("Default".to_string(), PresetDocument::default()));
        };
        self.load_named_openai_preset(active_name, active_name.eq_ignore_ascii_case("Default"))
            .await
    }

    async fn load_named_openai_preset(
        &self,
        name: &str,
        allow_builtin_default_fallback: bool,
    ) -> Result<(String, PresetDocument), ApplicationError> {
        let preset_type = PresetType::OpenAI;
        let loaded = match self
            .preset_repository
            .get_preset(name, &preset_type)
            .await
            .map_err(|err| {
                ApplicationError::InternalError(format!(
                    "context_compiler.preset_load_failed: failed to read preset `{name}` for apiId `openai`: {err}"
                ))
            })? {
            Some(doc) => Some(doc),
            None => self
                .preset_repository
                .get_default_preset(name, &preset_type)
                .await
                .map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "context_compiler.default_preset_load_failed: failed to read default preset `{name}` for apiId `openai`: {err}"
                    ))
                })?,
        };
        let Some(json_doc) = loaded else {
            if allow_builtin_default_fallback {
                return Ok(("Default".to_string(), PresetDocument::default()));
            }
            return Err(ApplicationError::NotFound(format!(
                "context_compiler.preset_not_found: preset `{name}` for apiId `openai` does not exist"
            )));
        };
        let mut doc = PresetDocument::from_json_document(&json_doc).map_err(|err| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_preset_document: failed to parse preset `{name}` for apiId `openai`: {err}"
            ))
        })?;
        if doc.name.is_empty() {
            doc.name = name.to_owned();
        }
        Ok((name.to_owned(), doc))
    }

    async fn resolve_profile_preset(
        &self,
        profile: &ResolvedAgentProfile,
        root_snapshot: Option<&Value>,
    ) -> Result<(Option<String>, Option<Value>), ApplicationError> {
        match profile.preset.mode {
            AgentPresetBindingMode::Ref => {
                let preset_ref = profile.preset.ref_.as_ref().ok_or_else(|| {
                    ApplicationError::ValidationError(
                        "context_compiler.profile_preset_ref_required: preset.ref is required"
                            .to_string(),
                    )
                })?;
                if !preset_ref.api_id.eq_ignore_ascii_case("openai") {
                    return Err(ApplicationError::ValidationError(format!(
                        "context_compiler.unsupported_preset_api: unsupported apiId `{}` (only `openai` Chat Completion presets are supported)",
                        preset_ref.api_id
                    )));
                }
                Ok((Some(preset_ref.name.clone()), None))
            }
            AgentPresetBindingMode::CurrentPromptSnapshot => {
                let inline = root_snapshot
                    .and_then(|s| s.pointer("/frozenRunInputSnapshot/currentPreset/settings"))
                    .cloned();
                let name = root_snapshot
                    .and_then(|s| s.pointer("/frozenRunInputSnapshot/currentPreset/name"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                Ok((name, inline))
            }
        }
    }

    async fn resolve_profile_model_params(
        &self,
        profile: &ResolvedAgentProfile,
        root_snapshot: Option<&Value>,
    ) -> Result<(Option<String>, Option<String>, Map<String, Value>), ApplicationError> {
        match profile.model.mode {
            AgentModelBindingMode::ConnectionRef => Ok((
                profile.model.connection_ref.clone(),
                profile.model.model_id.clone(),
                Map::new(),
            )),
            AgentModelBindingMode::CurrentPromptSnapshot => {
                let mut fallback = Map::new();
                if let Some(conn) = root_snapshot
                    .and_then(|s| s.pointer("/frozenRunInputSnapshot/currentModelConnection"))
                    .and_then(Value::as_object)
                {
                    let source_obj = conn
                        .get("settings")
                        .and_then(Value::as_object)
                        .unwrap_or(conn);
                    for (k, v) in source_obj {
                        if !matches!(
                            k.as_str(),
                            "messages" | "prompt" | "tools" | "tool_choice" | "stream"
                        ) {
                            fallback.insert(k.clone(), v.clone());
                        }
                    }
                    if !fallback.contains_key("chat_completion_source")
                        && let Some(source) = source_obj.get("source")
                    {
                        fallback.insert("chat_completion_source".to_string(), source.clone());
                    }
                }
                Ok((None, None, fallback))
            }
            AgentModelBindingMode::RequiresConfiguration => {
                ensure_profile_model_configured(profile)?;
                Ok((None, None, Map::new()))
            }
        }
    }

    async fn load_chat_history(
        &self,
        chat_ref: &AgentChatRef,
        up_to_message_count: Option<usize>,
    ) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
        let (header, mut messages) = load_chat_header_and_messages(
            chat_ref,
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await?;
        let header_meta = header.and_then(|h| h.get("chat_metadata").cloned());
        if let Some(limit) = up_to_message_count {
            messages.truncate(limit);
        }
        Ok((header_meta, messages))
    }

    async fn count_tokens(&self, model: &str, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        if model.trim().is_empty() {
            return estimate_tokens_fast(text);
        }
        self.tokenization_service
            .count_text_tokens(TextTokenCountRequestDto {
                model: model.to_owned(),
                text: text.to_owned(),
            })
            .await
            .map(|res| res.count)
            .unwrap_or_else(|_| estimate_tokens_fast(text))
    }
}

/// Extracts `AgentPresetRef` from a captured `currentPreset` JSON object (used by skill scope resolution).
pub(crate) fn current_preset_ref(preset: &Value) -> Result<AgentPresetRef, ApplicationError> {
    let object = preset.as_object().ok_or_else(|| {
        ApplicationError::ValidationError(
            "context_compiler.current_preset_invalid: currentPreset must be an object".to_string(),
        )
    })?;
    let api_id = object
        .get("apiId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("openai");
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApplicationError::ValidationError(
                "context_compiler.current_preset_name_required: currentPreset.name is required"
                    .to_string(),
            )
        })?;
    Ok(AgentPresetRef {
        api_id: api_id.to_owned(),
        name: name.to_owned(),
    })
}

fn collect_scoped_world_books(
    character: Option<&Character>,
    chat_metadata: Option<&Value>,
    extra: &[(WorldBookScope, String)],
) -> Vec<(WorldBookScope, String)> {
    let mut scoped = Vec::new();
    // Chat-bound lorebook (highest scope priority).
    if let Some(chat_world) = chat_metadata
        .and_then(|m| m.get("world_info"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        scoped.push((WorldBookScope::Chat, chat_world.to_owned()));
    }
    // Character primary lorebook (`data.extensions.world`).
    if let Some(ch) = character {
        let world = ch.data.extensions.world().trim();
        if !world.is_empty() {
            scoped.push((WorldBookScope::Character, world.to_owned()));
        }
        if let Some(extra_books) = ch
            .data
            .extensions
            .get("extra_books")
            .and_then(Value::as_array)
        {
            for item in extra_books {
                if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    scoped.push((WorldBookScope::Character, name.to_owned()));
                }
            }
        }
    }
    scoped.extend(extra.iter().cloned());
    scoped
}

fn resolve_context_limits(preset: &PresetDocument, params: &Map<String, Value>) -> ContextLimits {
    let context = preset
        .openai_max_context
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_CONTEXT_LIMIT);
    let response = preset
        .openai_max_tokens
        .filter(|&n| n > 0 && n < context)
        .unwrap_or_else(|| DEFAULT_RESPONSE_TOKENS.min(context / 2).max(1));
    let tokenizer_model = params
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TOKENIZER_MODEL)
        .to_owned();
    ContextLimits {
        context,
        response,
        tokenizer_model,
    }
}

fn derive_seed(stable_id: &str, message_count: usize, generation_type: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(stable_id.as_bytes());
    hasher.update((message_count as u64).to_le_bytes());
    hasher.update(generation_type.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 >= 8 bytes"))
}

fn extract_recent_role_texts(
    messages: &[Value],
) -> (Option<String>, Option<String>, Option<String>) {
    let last_message = messages
        .last()
        .and_then(|m| m.get("mes"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m.get("is_user").and_then(Value::as_bool).unwrap_or(false))
        .and_then(|m| m.get("mes"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let last_char = messages
        .iter()
        .rev()
        .find(|m| {
            !m.get("is_user").and_then(Value::as_bool).unwrap_or(false)
                && !m.get("is_system").and_then(Value::as_bool).unwrap_or(false)
        })
        .and_then(|m| m.get("mes"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    (last_message, last_user, last_char)
}

fn format_chat_ref_locator(chat_ref: &AgentChatRef) -> String {
    match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => format!("character:{character_id}/{file_name}"),
        AgentChatRef::Group { chat_id } => format!("group:{chat_id}"),
    }
}

fn parse_required_tool_id(raw_name: &str, context_label: &str) -> Result<ToolId, ApplicationError> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err(ApplicationError::ValidationError(format!(
            "context_compiler.invalid_tool_name: {context_label} has empty tool name"
        )));
    }
    ToolId::parse(trimmed)
        .or_else(|_| ToolId::prompt(trimmed))
        .map_err(|err| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_name: {context_label} has invalid tool name `{trimmed}`: {err}"
            ))
        })
}

fn convert_chat_record_to_model_message(
    record: &Value,
    message_index: usize,
    chat_locator: &str,
    macros: &MacroEngine,
    regex_scripts: &[RegexScript],
    depth: i32,
) -> Result<Option<AgentModelMessage>, ApplicationError> {
    let obj = record.as_object().ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "context_compiler.invalid_message_record: message at `{chat_locator}` index {message_index} must be a JSON object"
        ))
    })?;
    let explicit_role = obj.get("role").and_then(Value::as_str);
    let is_user = obj.get("is_user").and_then(Value::as_bool).unwrap_or(false);
    let is_system = obj
        .get("is_system")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mes = obj.get("mes").and_then(Value::as_str).unwrap_or("");
    let macro_rendered = macros
        .render(mes, MAX_EXPANDED_TEXT_BYTES)
        .map(std::borrow::Cow::into_owned)
        .map_err(|err| {
            ApplicationError::ValidationError(format!(
                "context_compiler.macro_render_failed: message at `{chat_locator}` index {message_index}: {err}"
            ))
        })?;

    let placement = if explicit_role == Some("user") || (explicit_role.is_none() && is_user) {
        Some(RegexPlacement::UserInput)
    } else if explicit_role == Some("assistant")
        || (explicit_role.is_none() && !is_user && !is_system)
    {
        Some(RegexPlacement::AiOutput)
    } else {
        None
    };

    let rendered_mes = if let Some(placement) = placement {
        RegexService::apply_preloaded_scripts(
            regex_scripts,
            &macro_rendered,
            RegexExecutionOptions {
                placement: Some(placement),
                is_markdown: false,
                is_prompt: true,
                is_edit: false,
                depth: Some(depth),
            },
            Some(macros),
        )?
    } else {
        macro_rendered
    };

    // First-class Tool result messages (`role == "tool"`).
    if explicit_role == Some("tool") {
        let locator = format!("tool result at `{chat_locator}` index {message_index}");
        let call_id = obj
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} is missing a non-empty `tool_call_id`"
                ))
            })?
            .to_owned();
        let (tool_id, provider_metadata) = match obj.get("name") {
            None | Some(Value::Null) => (
                ToolId::prompt("tool").expect("static valid tool id"),
                json!({ "omitToolName": true }),
            ),
            Some(Value::String(raw)) if raw.trim().is_empty() => (
                ToolId::prompt("tool").expect("static valid tool id"),
                json!({ "omitToolName": true }),
            ),
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                (
                    parse_required_tool_id(trimmed, &locator)?,
                    json!({ "toolName": trimmed }),
                )
            }
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_name: {locator} has non-string `name`: {other}"
                )));
            }
        };
        let is_error = match obj.get("is_error").or_else(|| obj.get("isError")) {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} has non-boolean `is_error`: {other}"
                )));
            }
        };
        let error_code = match obj.get("error_code").or_else(|| obj.get("errorCode")) {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} has non-string `error_code`: {other}"
                )));
            }
        };
        let structured = obj
            .get("structured")
            .or_else(|| obj.get("structured_content"))
            .or_else(|| obj.get("structuredContent"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        let resource_refs = match obj.get("resource_refs").or_else(|| obj.get("resourceRefs")) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .enumerate()
                .map(|(ref_idx, item)| {
                    item.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| {
                            ApplicationError::ValidationError(format!(
                                "context_compiler.invalid_tool_result: {locator} has invalid `resource_refs[{ref_idx}]`: expected non-empty string"
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(other) => {
                return Err(ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_result: {locator} has non-array `resource_refs`: {other}"
                )));
            }
        };
        let normalized_meta = CanonicalToolResultMeta {
            is_error,
            error_code,
            structured: (!structured.is_null()).then_some(structured),
            resource_refs,
        }
        .normalize_and_validate()
        .map_err(|msg| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_result: {locator}: {msg}"
            ))
        })?;
        return Ok(Some(AgentModelMessage {
            role: AgentModelRole::Tool,
            parts: vec![AgentModelContentPart::ToolResult {
                result: AgentToolResult {
                    call_id,
                    tool_id,
                    content: rendered_mes,
                    structured: normalized_meta.structured.unwrap_or(Value::Null),
                    is_error: normalized_meta.is_error,
                    error_code: normalized_meta.error_code,
                    resource_refs: normalized_meta.resource_refs,
                    images: Vec::new(),
                },
            }],
            provider_metadata,
        }));
    }

    // Hidden system narration messages in ST (`is_system: true` without explicit tool role) are skipped
    // unless `extra.type` is empty and text is non-empty system prompt.
    if is_system && explicit_role != Some("system") {
        return Ok(None);
    }

    let role = match explicit_role {
        Some("system") => AgentModelRole::System,
        Some("user") => AgentModelRole::User,
        Some("assistant") => AgentModelRole::Assistant,
        _ if is_user => AgentModelRole::User,
        _ => AgentModelRole::Assistant,
    };

    let mut parts = Vec::new();
    if !rendered_mes.is_empty() {
        parts.push(AgentModelContentPart::Text { text: rendered_mes });
    }

    // First-class Assistant `tool_calls[]`.
    if role == AgentModelRole::Assistant
        && let Some(raw_calls) = obj.get("tool_calls")
        && !raw_calls.is_null()
    {
        let calls = raw_calls.as_array().ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "context_compiler.invalid_tool_calls: assistant message at `{chat_locator}` index {message_index} has non-array `tool_calls`"
            ))
        })?;
        for (call_idx, call) in calls.iter().enumerate() {
            let call_obj = call.as_object().ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_tool_call: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] must be a JSON object"
                ))
            })?;
            let call_id = call_obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_call_id: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] is missing a non-empty `id`"
                    ))
                })?
                .to_owned();
            let func = call_obj
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_call: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] is missing `function` object"
                    ))
                })?;
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_call_name: assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}] is missing a non-empty `function.name`"
                    ))
                })?;
            let arguments = ToolArguments::decode(func.get("arguments"));
            let tool_id = parse_required_tool_id(
                name,
                &format!(
                    "assistant message at `{chat_locator}` index {message_index} tool_calls[{call_idx}]"
                ),
            )?;
            parts.push(AgentModelContentPart::ToolCall {
                call: ToolInvocation {
                    call_id,
                    tool_id,
                    arguments,
                    provider_metadata: json!({ "modelAlias": name }),
                },
            });
        }
    }

    if parts.is_empty() {
        return Ok(None);
    }

    Ok(Some(AgentModelMessage {
        role,
        parts,
        provider_metadata: Value::Null,
    }))
}

fn tool_id_wire_name(tool_id: &ToolId) -> &str {
    if tool_id.is_prompt() {
        tool_id.native_name()
    } else {
        tool_id.as_str()
    }
}

fn tool_result_wire_content(result: &AgentToolResult) -> String {
    let base = if result.content.trim().is_empty() && !result.structured.is_null() {
        serde_json::to_string(&result.structured).unwrap_or_else(|_| result.content.clone())
    } else {
        result.content.clone()
    };
    if !result.is_error {
        return base;
    }
    let trimmed = base.trim();
    if trimmed.starts_with("## Tool error") {
        return base;
    }
    match (
        result
            .error_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        trimmed.is_empty(),
    ) {
        (Some(code), true) => format!("## Tool error ({code})"),
        (Some(code), false) => format!("## Tool error ({code})\n\n{trimmed}"),
        (None, true) => "## Tool error".to_string(),
        (None, false) => format!("## Tool error\n\n{trimmed}"),
    }
}

fn agent_message_to_openai_value(
    message: &AgentModelMessage,
    message_index: usize,
) -> Result<Value, ApplicationError> {
    let role = CanonicalRole::from(message.role);
    let mut canonical = CanonicalMessage::new(role);
    let mut texts = Vec::new();
    for part in &message.parts {
        match part {
            AgentModelContentPart::Text { text } => texts.push(text.clone()),
            AgentModelContentPart::ToolCall { call } => {
                let alias = call
                    .provider_metadata
                    .get("modelAlias")
                    .and_then(Value::as_str)
                    .unwrap_or(call.tool_id.native_name());
                canonical.tool_calls.push(CanonicalToolCall {
                    id: call.call_id.clone(),
                    name: alias.to_string(),
                    arguments: call.arguments.clone(),
                    signature: None,
                    extra: Map::new(),
                });
            }
            AgentModelContentPart::ToolResult { result } => {
                canonical.tool_call_id = Some(result.call_id.clone());
                let explicit_name = message
                    .provider_metadata
                    .get("toolName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let omit_name = message
                    .provider_metadata
                    .get("omitToolName")
                    .and_then(Value::as_bool)
                    == Some(true);
                canonical.name = explicit_name.or_else(|| {
                    (!omit_name).then(|| tool_id_wire_name(&result.tool_id).to_owned())
                });
                let meta = CanonicalToolResultMeta {
                    is_error: result.is_error,
                    error_code: result.error_code.clone(),
                    structured: (!result.structured.is_null()).then(|| result.structured.clone()),
                    resource_refs: result.resource_refs.clone(),
                }
                .normalize_and_validate()
                .map_err(|err| {
                    ApplicationError::ValidationError(format!(
                        "context_compiler.invalid_tool_result: compiled message index {message_index} (tool_call_id `{}`): {err}",
                        result.call_id
                    ))
                })?;
                if !meta.is_empty() {
                    canonical.tool_result = Some(meta);
                }
                texts.push(tool_result_wire_content(result));
            }
            _ => {}
        }
    }
    if !texts.is_empty() {
        canonical.explicit_content = Some(Value::String(texts.join("\n")));
    }
    Ok(canonical.into_openai_value())
}

fn message_plain_text(message: &AgentModelMessage) -> String {
    let mut out = String::new();
    for part in &message.parts {
        match part {
            AgentModelContentPart::Text { text } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            AgentModelContentPart::ToolResult { result } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&tool_result_wire_content(result));
            }
            AgentModelContentPart::ToolCall { call } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(call.tool_id.as_str());
            }
            _ => {}
        }
    }
    out
}
