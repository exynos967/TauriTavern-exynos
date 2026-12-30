mod agent_and_session;
mod history_budget;
mod macros_and_ejs;
mod messages;
mod preset;
mod segments;
mod types;
mod world_info;

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;

use crate::dto::tokenization_dto::TextTokenCountRequestDto;
use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_payload_loader::load_chat_header_and_messages;
use crate::services::chat_state_service::ChatStateService;
use crate::services::llm_connection_service::LlmConnectionService;
use crate::services::prompt_template_service::{
    HostVariableScopeCoordinator, PromptTemplateService, merge_persistent_injects,
};
use crate::services::regex_service::{RegexQuery, RegexService};
use crate::services::tokenization_service::TokenizationService;
use crate::services::world_compiler_service::WorldCompilerService;
use crate::services::world_info_engine_service::WorldInfoEngineService;
use tt_contracts::context_compiler::ExtensionPromptDto;
use tt_contracts::observability::PromptProvenanceDto;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::{
    ChatStateVersion, TimedWorldInfoState, chat_workspace_key, extract_message_vars,
};
use tt_domain::models::regex_script::RegexScript;
use tt_domain::models::tavern_helper::{
    extract_character_tavern_variables, extract_preset_tavern_variables,
};
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::chat_state_repository::ChatStateBinding;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;

use history_budget::enforce_history_token_budget;
use macros_and_ejs::{ChatVariableSnapshots, derive_seed};
use messages::{
    extract_moonshot_prefill_reasoning, prepare_preset_entry_fields, tool_definition_from_entry,
};
use preset::resolve_context_limits_with_overrides;
use types::{PromptAssemblyState, ReasoningPromptConfig, ResolvedCardFields};

pub(crate) use preset::current_preset_ref;
pub use types::{
    CompileAgentInvocationRequest, CompileChatContextInput, CompileChatContextRequest,
    CompileSessionContextRequest, CompiledContext, ContextLimits,
};
pub use world_info::{LoadedWorldInfoSettings, load_world_info_settings_from_doc};

/// Determines whether a compilation must run in read-only preview mode (zero persistence
/// side effects). Distinguishes a genuinely empty persisted chat (`persisted_messages_empty == true`,
/// measured BEFORE `up_to_message_count` truncation) from swiping message #0 of a non-empty
/// persisted chat (`persisted_messages_empty == false`, `up_to_message_count == Some(0)`).
pub fn should_force_read_only_preview(
    requested_preview: bool,
    has_inline_messages: bool,
    has_chat_ref: bool,
    persisted_messages_empty: bool,
) -> bool {
    requested_preview || has_inline_messages || !has_chat_ref || persisted_messages_empty
}

/// Authoritative chat state & floor binding loaded for standalone timed WorldInfo scans.
#[derive(Debug, Clone)]
pub struct StandaloneTimedWorldInfoContext {
    pub stable_chat_id: String,
    pub effective_state: ChatStateVersion,
    pub binding: ChatStateBinding,
}

const GROUP_GENERATION_MODE_APPEND: u8 = 1;
const GROUP_GENERATION_MODE_APPEND_DISABLED: u8 = 2;
const DEFAULT_DEPTH_PROMPT_DEPTH: usize = 4;

/// Unified Rust-native prompt & context compiler.
///
/// Serves as the single compilation entry point for standard Chat Completion generation,
/// RequestInspector previews, Chat Agent runs (root / SubAgent / Handoff), and Session
/// runs (initial start + compaction rebuild), eliminating all cross-WebView prompt
/// assembly roundtrips (`prompt_assembly_requested`).
pub struct ContextCompilerService {
    world_info_engine: Arc<WorldInfoEngineService>,
    world_compiler: Option<Arc<WorldCompilerService>>,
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
            world_compiler: None,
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

    pub fn with_world_compiler(mut self, world_compiler: Arc<WorldCompilerService>) -> Self {
        self.world_compiler = Some(world_compiler);
        self
    }

    pub fn world_compiler(&self) -> Option<&Arc<WorldCompilerService>> {
        self.world_compiler.as_ref()
    }

    pub fn host_scope_coordinator(&self) -> &Arc<HostVariableScopeCoordinator> {
        self.prompt_template_service.host_scope_coordinator()
    }

    /// Compiles a chat context (standard generation, RequestInspector preview, or Chat Agent)
    /// straight from Rust SQLite repositories (or temporary inline messages) into the strict
    /// 3-segment KV-Cache layout.
    pub async fn compile_chat_context(
        &self,
        request: impl Into<CompileChatContextInput>,
    ) -> Result<CompiledContext, ApplicationError> {
        let request = request.into();
        let is_group = is_group_compile_request(&request);

        // 1. Load Preset projection & generation parameters.
        let (preset_name, preset_doc) = self
            .load_preset_document(
                request.preset_name.as_deref(),
                request.inline_preset.as_ref(),
            )
            .await?;

        let generation_parameters = self
            .prepare_chat_generation_parameters(&preset_doc, &request)
            .await?;
        let accepts_images = request.accepts_images.unwrap_or(false);
        let context_limits = resolve_context_limits_with_overrides(
            &preset_doc,
            &generation_parameters,
            request.max_context,
            request.max_response_tokens,
        );

        // 2. Load Character (direct character chat OR speaking character in group chat) and Chat history.
        let (character, character_storage_stem) = self.load_chat_character(&request).await?;
        let (header_meta, raw_messages, persisted_messages_empty) =
            self.load_chat_history_or_inline(&request).await?;

        let effective_read_only_preview = should_force_read_only_preview(
            request.read_only_preview,
            request.inline_messages.is_some(),
            request.chat_ref.is_some(),
            persisted_messages_empty,
        );

        let workspace_key = match &request.chat_ref {
            Some(chat_ref) => {
                let sid = if request.stable_chat_id.trim().is_empty() && effective_read_only_preview
                {
                    "inline"
                } else {
                    request.stable_chat_id.as_str()
                };
                workspace_id_for_stable_chat_id(chat_ref, sid)?
            }
            None => {
                let sid = request.stable_chat_id.trim();
                let key_id = if sid.is_empty() { "inline" } else { sid };
                chat_workspace_key(if is_group { "group" } else { "character" }, key_id)
            }
        };

        // 2b. Resolve character / group APPEND cards, multi-member depth_prompts, and chat_metadata overrides.
        let resolved_cards = self
            .resolve_card_fields_and_group_depth_prompts(
                &request,
                is_group,
                character.as_deref(),
                header_meta.as_ref(),
            )
            .await?;
        let reasoning_cfg = self.resolve_reasoning_prompt_config(&request).await;

        // 3. Resolve unified branch/swipe state version & scoped variables.
        let effective_state = self
            .chat_state_service
            .resolve_effective_state(&workspace_key, &raw_messages, None, header_meta.as_ref())
            .await?;
        let vars = ChatVariableSnapshots {
            global_variables: self.chat_state_service.get_global_variables().await?,
            preset_variables: extract_preset_tavern_variables(&preset_doc.extra),
            character_variables: character
                .as_deref()
                .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
                .unwrap_or_default(),
            message_variables: raw_messages
                .last()
                .map(extract_message_vars)
                .unwrap_or_default(),
        };
        let materialize_initial =
            effective_state.state_id.is_empty() && effective_state.variables.is_empty();

        let seed_chat_id = if request.stable_chat_id.trim().is_empty() {
            workspace_key.as_str()
        } else {
            request.stable_chat_id.as_str()
        };
        let deterministic_seed =
            derive_seed(seed_chat_id, raw_messages.len(), &request.generation_type);
        let macro_engine = Self::build_chat_macro_engine(
            &request,
            character.as_deref(),
            &resolved_cards,
            &raw_messages,
            &generation_parameters,
            &effective_state,
            &vars,
            deterministic_seed,
        );

        // 4. Collect scoped WorldBooks, preload 3-layer Regex scripts, and start unified EJS + Macro session.
        let scoped_books = self
            .collect_all_scoped_world_books(
                character.as_deref(),
                header_meta.as_ref(),
                &request.extra_world_books,
            )
            .await;
        let active_world_books: Vec<String> =
            scoped_books.iter().map(|(_, name)| name.clone()).collect();

        let regex_scripts: Vec<RegexScript> = self
            .regex_service
            .list_effective_regexes(
                character_storage_stem.as_deref(),
                Some(preset_name.as_str()),
                &RegexQuery::default(),
            )
            .await?
            .into_iter()
            .map(|scoped| scoped.script)
            .collect();

        let template_session = self
            .begin_chat_template_session(
                &request,
                effective_read_only_preview,
                character.clone(),
                raw_messages.clone(),
                active_world_books.clone(),
                &effective_state,
                vars,
                materialize_initial,
                macro_engine,
                &preset_doc,
            )
            .await?;

        for ext in &request.extension_prompts {
            if let Some(outlet_name) = ext.identifier.strip_prefix("customWIOutlet_")
                && !outlet_name.is_empty()
            {
                template_session.set_outlet(outlet_name.to_string(), ext.value.clone());
            }
        }

        let mut world_info_session = self
            .begin_world_info_for_chat(
                &request,
                scoped_books,
                &raw_messages,
                character.as_deref(),
                &resolved_cards,
                &effective_state,
                &context_limits,
                deterministic_seed,
                &template_session,
                &regex_scripts,
            )
            .await?;

        // 5. Assemble the strict 3-segment KV-Cache-friendly prompt.
        let mut assembly = PromptAssemblyState::default();
        let prompt_partitions = preset_doc.partition_prompt_entries();

        // Fail fast if any `ATTACH_EXISTING` entry carries custom `fields`.
        for attach_entry in &prompt_partitions.attach_existing {
            let macro_snap = template_session.macro_engine_snapshot();
            let _ = prepare_preset_entry_fields(attach_entry, &macro_snap)?;
        }

        // Compile `role == "tool_definition"` preset entries into tool schemas (never messages).
        for tool_entry in &prompt_partitions.tool_definitions {
            let rendered_desc = template_session
                .evaluate_segment(
                    &tool_entry.content,
                    &format!("preset:{}", tool_entry.identifier),
                    None,
                )
                .await?;
            let macro_snap = template_session.macro_engine_snapshot();
            let prepared_fields =
                prepare_preset_entry_fields(tool_entry, &macro_snap)?.unwrap_or_default();
            assembly
                .preset_tool_definitions
                .push(tool_definition_from_entry(&rendered_desc, prepared_fields));
        }

        let emitted_static_inject_ids = self
            .assemble_static_prefix(
                &request,
                &preset_doc,
                is_group,
                &prompt_partitions.static_prefix,
                &resolved_cards,
                &mut world_info_session,
                &effective_state,
                &template_session,
                &regex_scripts,
                &context_limits,
                &mut assembly,
            )
            .await?;

        let mut effective_extension_prompts = request.extension_prompts.clone();
        if !resolved_cards.group_depth_prompts.is_empty()
            && !effective_extension_prompts.iter().any(|p| {
                p.identifier.starts_with("group_depth_prompt:")
                    || p.identifier.starts_with("4_depth_prompt")
            })
        {
            effective_extension_prompts.extend(resolved_cards.group_depth_prompts.clone());
        }

        let active_char_name = character
            .as_deref()
            .map(|c| c.name.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                request
                    .active_character_name
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            });

        self.assemble_history_and_extensions(
            &request,
            &preset_doc,
            &prompt_partitions.in_chat,
            &raw_messages,
            &effective_extension_prompts,
            active_char_name,
            is_group,
            accepts_images,
            &reasoning_cfg,
            &template_session,
            &regex_scripts,
            &context_limits,
            &mut assembly,
        )
        .await?;

        self.assemble_ephemeral_tail(
            &prompt_partitions.ephemeral_tail,
            character.as_deref(),
            &mut world_info_session,
            &effective_state,
            &emitted_static_inject_ids,
            &template_session,
            &regex_scripts,
            &context_limits,
            &mut assembly,
        )
        .await?;

        let world_info = world_info_session.finalize();

        self.apply_world_info_injects(
            request.include_world_info,
            &active_world_books,
            &world_info,
            &template_session,
            &regex_scripts,
            &context_limits,
            deterministic_seed,
            &mut assembly,
        )
        .await?;

        self.append_generation_mode_prompts(
            &request,
            &preset_doc,
            is_group,
            &template_session,
            &context_limits,
            &mut assembly,
        )
        .await?;

        // 6. Enforce mandatory context token budget across history turns atomically.
        enforce_history_token_budget(&mut assembly, &context_limits, request.tool_token_overhead)?;

        // 6b. Moonshot partial mode: extract leading `<think>` reasoning from the final
        // plain Assistant prefill message into `reasoning_content`.
        extract_moonshot_prefill_reasoning(&mut assembly, &generation_parameters, &reasoning_cfg);

        let cache_scope = match request.cache_scope_suffix.as_deref() {
            Some(suffix) if !suffix.trim().is_empty() => format!("{workspace_key}:{suffix}"),
            _ => workspace_key,
        };

        let (finalized_tpl, template_trace) = template_session.finalize().into_trace();

        let mut next_scene_working_set = effective_state.scene_working_set.clone();
        if !matches!(request.generation_type.as_str(), "quiet" | "impersonate") {
            next_scene_working_set.timed_world_info = world_info.next_timed_state.clone();
        }
        merge_persistent_injects(
            &mut next_scene_working_set.persistent_injects,
            &finalized_tpl.injects,
        );

        let next_global_variable_ops = finalized_tpl.global_variable_ops();
        let next_variables = finalized_tpl.local_variables;
        let next_global_variables = finalized_tpl
            .global_dirty
            .then_some(finalized_tpl.global_variables);
        let next_message_variables = finalized_tpl
            .message_dirty
            .then_some(finalized_tpl.message_variables);
        let next_character_variables = finalized_tpl
            .character_dirty
            .then_some(character_storage_stem)
            .flatten()
            .map(|stem| (stem, finalized_tpl.character_variables));
        let next_preset_variables = finalized_tpl
            .preset_dirty
            .then(|| {
                (!preset_name.trim().is_empty())
                    .then_some((preset_name.clone(), finalized_tpl.preset_variables))
            })
            .flatten();

        let total_tokens = assembly.static_prefix_tokens
            + assembly.history_tokens
            + assembly.ephemeral_tail_tokens;
        let provenance = PromptProvenanceDto {
            static_prefix_end_index: assembly.static_prefix_end_index,
            history_end_index: assembly.history_end_index,
            total_tokens,
            static_prefix_tokens: assembly.static_prefix_tokens,
            history_tokens: assembly.history_tokens,
            ephemeral_tail_tokens: assembly.ephemeral_tail_tokens,
            pieces: assembly.pieces,
            world_info_trace: Some(world_info.trace.clone()),
            template_trace,
        };

        let state_binding = if effective_read_only_preview {
            None
        } else if let (Some(chat_ref), Some(last)) = (&request.chat_ref, raw_messages.last()) {
            let chat_state_mutated = next_variables != effective_state.variables
                || next_scene_working_set != effective_state.scene_working_set;
            let bind_pointer = match request.generation_type.as_str() {
                "swipe" => false,
                "impersonate" | "quiet" => chat_state_mutated,
                _ => true,
            };
            if !bind_pointer && next_message_variables.is_none() {
                None
            } else {
                Some(ChatStateBinding {
                    chat_ref: chat_ref.clone(),
                    message_index: raw_messages.len() - 1,
                    swipe_id: last["swipe_id"].as_u64().unwrap_or(0) as usize,
                    message_variables: next_message_variables.clone(),
                    allow_append_next_swipe: false,
                    bind_chat_state_pointer: bind_pointer,
                })
            }
        } else {
            None
        };
        let is_live_tail_bound = !effective_read_only_preview
            && request.up_to_message_count.is_none()
            && state_binding
                .as_ref()
                .is_some_and(|b| b.bind_chat_state_pointer);

        Ok(CompiledContext {
            mode: request.compilation_mode,
            messages: assembly.messages,
            static_prefix_end_index: assembly.static_prefix_end_index,
            history_end_index: assembly.history_end_index,
            generation_parameters,
            context_limits,
            cache_scope,
            preset_name,
            accepts_images,
            active_world_books,
            world_info,
            macro_engine: Arc::new(finalized_tpl.macro_engine),
            state_binding,
            is_live_tail_bound,
            read_only_preview: effective_read_only_preview,
            effective_state,
            next_variables,
            next_global_variables,
            next_global_variable_ops,
            next_message_variables,
            next_character_variables,
            next_preset_variables,
            next_scene_working_set,
            provenance,
            preset_tool_definitions: assembly.preset_tool_definitions,
        })
    }

    /// Reads the persisted user settings `JsonDocument` directly from `settings_repository`
    /// for lightweight runtime queries such as `world_info_engine_handle::Activate`.
    pub async fn load_persisted_settings_document(
        &self,
    ) -> Option<tt_domain::json_document::JsonDocument> {
        self.settings_repository
            .load_user_settings()
            .await
            .ok()
            .map(|stored| stored.settings)
    }

    /// Loads the authoritative chat state and latest-floor binding for standalone timed
    /// WorldInfo scans (e.g. `world_info_engine_handle::Activate`).
    ///
    /// Returns `Ok(None)` when the persisted chat has 0 messages (empty chats stay strictly
    /// read-only and have no message floor to bind).
    pub async fn load_chat_timed_world_info_state(
        &self,
        chat_ref: &AgentChatRef,
        stable_chat_id: Option<&str>,
    ) -> Result<Option<StandaloneTimedWorldInfoContext>, ApplicationError> {
        let (header_meta, messages, persisted_empty) =
            self.load_chat_history(chat_ref, None).await?;
        if persisted_empty {
            return Ok(None);
        }

        let resolved_stable_chat_id = if let Some(explicit) =
            stable_chat_id.map(str::trim).filter(|s| !s.is_empty())
        {
            explicit.to_string()
        } else {
            match chat_ref {
                AgentChatRef::Group { chat_id } => {
                    let trimmed = chat_id.trim();
                    if trimmed.is_empty() {
                        return Err(ApplicationError::ValidationError(
                            "Group chatRef.chatId is required".to_string(),
                        ));
                    }
                    trimmed.to_string()
                }
                AgentChatRef::Character {
                    character_id,
                    file_name,
                } => header_meta
                    .as_ref()
                    .and_then(|meta| meta.get("integrity"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| {
                        ApplicationError::ValidationError(format!(
                            "Character chat `{character_id}/{file_name}` is missing chat_metadata.integrity; pass stableChatId or initialize chat header integrity"
                        ))
                    })?,
            }
        };

        let workspace_key = workspace_id_for_stable_chat_id(chat_ref, &resolved_stable_chat_id)?;
        let effective_state = self
            .chat_state_service
            .resolve_effective_state(&workspace_key, &messages, None, header_meta.as_ref())
            .await?;
        let last = messages
            .last()
            .expect("non-empty persisted chat checked via persisted_empty");
        let binding = ChatStateBinding {
            chat_ref: chat_ref.clone(),
            message_index: messages.len() - 1,
            swipe_id: last["swipe_id"].as_u64().unwrap_or(0) as usize,
            message_variables: None,
            allow_append_next_swipe: false,
            bind_chat_state_pointer: true,
        };

        Ok(Some(StandaloneTimedWorldInfoContext {
            stable_chat_id: resolved_stable_chat_id,
            effective_state,
            binding,
        }))
    }

    /// Commits updated timed WorldInfo state (`sticky`/`cooldown`) produced by a standalone
    /// scan back to the chat's authoritative state version tree.
    ///
    /// Returns `Ok((false, None))` without touching SQLite when `next_timed_state` is unchanged;
    /// otherwise returns `Ok((committed, chat_revision))`.
    pub async fn commit_standalone_timed_world_info(
        &self,
        ctx: &StandaloneTimedWorldInfoContext,
        next_timed_state: TimedWorldInfoState,
    ) -> Result<(bool, Option<i64>), ApplicationError> {
        if next_timed_state == ctx.effective_state.scene_working_set.timed_world_info {
            return Ok((false, None));
        }
        let mut next_scene_working_set = ctx.effective_state.scene_working_set.clone();
        next_scene_working_set.timed_world_info = next_timed_state;
        let outcome = self
            .chat_state_service
            .commit_compiled_context_state(
                Some(ctx.binding.clone()),
                &ctx.effective_state,
                ctx.effective_state.variables.clone(),
                next_scene_working_set,
                None,
            )
            .await?;
        Ok((outcome.state.is_some(), outcome.chat_revision))
    }

    async fn load_chat_character(
        &self,
        request: &CompileChatContextInput,
    ) -> Result<(Option<Arc<Character>>, Option<String>), ApplicationError> {
        let character: Option<Arc<Character>> = match &request.chat_ref {
            Some(AgentChatRef::Character { character_id, .. }) => {
                let lookup = request
                    .character_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(character_id.as_str());
                crate::services::prompt_template_service::load_optional_character(
                    self.character_repository.as_ref(),
                    lookup,
                )
                .await?
            }
            Some(AgentChatRef::Group { .. }) | None => {
                let speaker = request
                    .character_id
                    .as_deref()
                    .or(request.active_character_name.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(speaker) = speaker {
                    crate::services::prompt_template_service::load_optional_character(
                        self.character_repository.as_ref(),
                        speaker,
                    )
                    .await?
                } else {
                    None
                }
            }
        };
        let character_storage_stem = character
            .as_ref()
            .and_then(|c| {
                c.avatar
                    .strip_suffix(".png")
                    .or_else(|| c.avatar.strip_suffix(".PNG"))
                    .map(ToOwned::to_owned)
            })
            .or_else(|| request.character_id.clone());
        Ok((character, character_storage_stem))
    }

    async fn load_chat_history_or_inline(
        &self,
        request: &CompileChatContextInput,
    ) -> Result<(Option<Value>, Vec<Value>, bool), ApplicationError> {
        if let Some(mut inline_msgs) = request.inline_messages.clone() {
            if let Some(limit) = request.up_to_message_count {
                inline_msgs.truncate(limit);
            }
            let header_meta = unwrap_inline_header_meta(request.inline_header_meta.as_ref());
            return Ok((header_meta, inline_msgs, false));
        }

        if let Some(ref chat_ref) = request.chat_ref {
            let (mut header_meta, messages, persisted_empty) = self
                .load_chat_history(chat_ref, request.up_to_message_count)
                .await?;
            if header_meta.is_none() {
                header_meta = unwrap_inline_header_meta(request.inline_header_meta.as_ref());
            }
            return Ok((header_meta, messages, persisted_empty));
        }

        Ok((
            unwrap_inline_header_meta(request.inline_header_meta.as_ref()),
            Vec::new(),
            false,
        ))
    }

    async fn load_chat_history(
        &self,
        chat_ref: &AgentChatRef,
        up_to_message_count: Option<usize>,
    ) -> Result<(Option<Value>, Vec<Value>, bool), ApplicationError> {
        let (header, mut messages) = load_chat_header_and_messages(
            chat_ref,
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await?;
        let persisted_empty = messages.is_empty();
        let header_meta = header.and_then(|h| h.get("chat_metadata").cloned());
        if let Some(limit) = up_to_message_count {
            messages.truncate(limit);
        }
        Ok((header_meta, messages, persisted_empty))
    }

    async fn resolve_card_fields_and_group_depth_prompts(
        &self,
        request: &CompileChatContextInput,
        is_group: bool,
        active_character: Option<&Character>,
        header_meta: Option<&Value>,
    ) -> Result<ResolvedCardFields, ApplicationError> {
        let user_name = request
            .user_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("User");

        let meta_system_prompt = non_empty_owned(
            request
                .chat_metadata_overrides
                .as_ref()
                .and_then(|o| o.system_prompt.as_deref()),
        )
        .or_else(|| non_empty_owned(header_meta_field(header_meta, "system_prompt")));
        let meta_scenario = non_empty_owned(
            request
                .chat_metadata_overrides
                .as_ref()
                .and_then(|o| o.scenario.as_deref()),
        )
        .or_else(|| non_empty_owned(header_meta_field(header_meta, "scenario")));
        let meta_mes_example = non_empty_owned(
            request
                .chat_metadata_overrides
                .as_ref()
                .and_then(|o| o.mes_example.as_deref()),
        )
        .or_else(|| non_empty_owned(header_meta_field(header_meta, "mes_example")));

        let is_group_append = is_group
            && matches!(
                request.group_generation_mode,
                Some(GROUP_GENERATION_MODE_APPEND | GROUP_GENERATION_MODE_APPEND_DISABLED)
            )
            && !request.group_member_character_ids.is_empty();

        if is_group_append {
            let mut loaded_members = Vec::<Arc<Character>>::new();
            let mut seen_keys = HashSet::<String>::new();
            for member_id in &request.group_member_character_ids {
                let trimmed = member_id.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(card) =
                    crate::services::prompt_template_service::load_optional_character(
                        self.character_repository.as_ref(),
                        trimmed,
                    )
                    .await?
                {
                    let dedup_key = if !card.avatar.trim().is_empty() {
                        card.avatar.clone()
                    } else {
                        card.name.clone()
                    };
                    if seen_keys.insert(dedup_key) {
                        loaded_members.push(card);
                    }
                }
            }

            if !loaded_members.is_empty() {
                let join_prefix = request.group_join_prefix.as_deref().unwrap_or("");
                let join_suffix = request.group_join_suffix.as_deref().unwrap_or("");

                let description = join_group_card_field(
                    &loaded_members,
                    "Description",
                    join_prefix,
                    join_suffix,
                    user_name,
                    |c| c.description.as_str(),
                    false,
                );
                let personality = join_group_card_field(
                    &loaded_members,
                    "Personality",
                    join_prefix,
                    join_suffix,
                    user_name,
                    |c| c.personality.as_str(),
                    false,
                );
                let combined_scenario = join_group_card_field(
                    &loaded_members,
                    "Scenario",
                    join_prefix,
                    join_suffix,
                    user_name,
                    |c| c.scenario.as_str(),
                    false,
                );
                let combined_examples = join_group_card_field(
                    &loaded_members,
                    "Example Messages",
                    join_prefix,
                    join_suffix,
                    user_name,
                    |c| c.mes_example.as_str(),
                    true,
                );

                let mut group_depth_prompts = Vec::new();
                let mut depth_scan_parts = Vec::new();
                for (idx, member) in loaded_members.iter().enumerate() {
                    let Some(dp) = member
                        .data
                        .extensions
                        .get("depth_prompt")
                        .and_then(Value::as_object)
                    else {
                        continue;
                    };
                    let Some(raw_prompt) = dp
                        .get("prompt")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let expanded = replace_char_user_tokens(raw_prompt, &member.name, user_name);
                    let depth = dp
                        .get("depth")
                        .and_then(Value::as_u64)
                        .map(|d| d as usize)
                        .unwrap_or(DEFAULT_DEPTH_PROMPT_DEPTH);
                    let role = parse_depth_prompt_role(dp.get("role"));
                    depth_scan_parts.push(expanded.clone());
                    group_depth_prompts.push(ExtensionPromptDto {
                        identifier: format!("group_depth_prompt:{idx}:{}", member.name),
                        value: expanded,
                        position: 1,
                        depth,
                        role,
                        scan: false,
                    });
                }

                return Ok(ResolvedCardFields {
                    system_prompt: meta_system_prompt.or_else(|| {
                        active_character
                            .map(|c| c.data.system_prompt.as_str())
                            .and_then(|s| non_empty_owned(Some(s)))
                    }),
                    description: non_empty_owned(Some(&description)),
                    personality: non_empty_owned(Some(&personality)),
                    scenario: meta_scenario.or_else(|| non_empty_owned(Some(&combined_scenario))),
                    mes_example: meta_mes_example
                        .or_else(|| non_empty_owned(Some(&combined_examples))),
                    depth_prompt_scan_text: (!depth_scan_parts.is_empty())
                        .then(|| depth_scan_parts.join("\n")),
                    group_depth_prompts,
                });
            }
        }

        Ok(ResolvedCardFields {
            system_prompt: meta_system_prompt.or_else(|| {
                active_character
                    .map(|c| c.data.system_prompt.as_str())
                    .and_then(|s| non_empty_owned(Some(s)))
            }),
            description: active_character
                .map(|c| c.description.as_str())
                .and_then(|s| non_empty_owned(Some(s))),
            personality: active_character
                .map(|c| c.personality.as_str())
                .and_then(|s| non_empty_owned(Some(s))),
            scenario: meta_scenario.or_else(|| {
                active_character
                    .map(|c| c.scenario.as_str())
                    .and_then(|s| non_empty_owned(Some(s)))
            }),
            mes_example: meta_mes_example.or_else(|| {
                active_character
                    .map(|c| c.mes_example.as_str())
                    .and_then(|s| non_empty_owned(Some(s)))
            }),
            depth_prompt_scan_text: active_character
                .and_then(|c| c.data.extensions.get("depth_prompt"))
                .and_then(|v| v.get("prompt"))
                .and_then(Value::as_str)
                .and_then(|s| non_empty_owned(Some(s))),
            group_depth_prompts: Vec::new(),
        })
    }

    async fn resolve_reasoning_prompt_config(
        &self,
        request: &CompileChatContextInput,
    ) -> ReasoningPromptConfig {
        let mut cfg = ReasoningPromptConfig::default();
        if let Ok(stored) = self.settings_repository.load_shared_user_settings().await
            && let Ok(Some(Value::Object(reasoning))) =
                stored.settings.get::<Value>(&["power_user", "reasoning"])
        {
            if let Some(add) = reasoning.get("add_to_prompts").and_then(Value::as_bool) {
                cfg.add_to_prompts = add;
            }
            if let Some(max) = reasoning.get("max_additions").and_then(Value::as_u64) {
                cfg.max_additions = max as usize;
            }
            if let Some(prefix) = reasoning.get("prefix").and_then(Value::as_str) {
                cfg.prefix = prefix.to_string();
            }
            if let Some(suffix) = reasoning.get("suffix").and_then(Value::as_str) {
                cfg.suffix = suffix.to_string();
            }
            if let Some(separator) = reasoning.get("separator").and_then(Value::as_str) {
                cfg.separator = separator.to_string();
            }
        }

        if let Some(add) = request.reasoning_add_to_prompts {
            cfg.add_to_prompts = add;
        }
        if let Some(max) = request.reasoning_max_additions {
            cfg.max_additions = max;
        }
        if let Some(ref prefix) = request.reasoning_prefix {
            cfg.prefix = prefix.clone();
        }
        if let Some(ref suffix) = request.reasoning_suffix {
            cfg.suffix = suffix.clone();
        }
        if let Some(ref separator) = request.reasoning_separator {
            cfg.separator = separator.clone();
        }
        cfg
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

fn is_group_compile_request(request: &CompileChatContextInput) -> bool {
    matches!(request.chat_ref, Some(AgentChatRef::Group { .. }))
        || !request.group_member_names.is_empty()
        || !request.group_member_character_ids.is_empty()
        || request.group_generation_mode.is_some()
}

fn unwrap_inline_header_meta(meta: Option<&Value>) -> Option<Value> {
    meta.map(|v| v.get("chat_metadata").cloned().unwrap_or_else(|| v.clone()))
}

fn header_meta_field<'a>(header_meta: Option<&'a Value>, key: &str) -> Option<&'a str> {
    header_meta.and_then(|m| m.get(key)).and_then(Value::as_str)
}

fn non_empty_owned(raw: Option<&str>) -> Option<String> {
    raw.filter(|s| !s.trim().is_empty()).map(ToOwned::to_owned)
}

fn parse_depth_prompt_role(value: Option<&Value>) -> u8 {
    match value {
        Some(Value::Number(n)) => match n.as_u64() {
            Some(1) => 1,
            Some(2) => 2,
            _ => 0,
        },
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "user" | "1" => 1,
            "assistant" | "2" => 2,
            _ => 0,
        },
        _ => 0,
    }
}

pub(super) fn replace_case_insensitive_literal(
    input: &str,
    needle_lower: &str,
    replacement: &str,
) -> String {
    if needle_lower.is_empty() || input.len() < needle_lower.len() {
        return input.to_string();
    }
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel_pos) = lower[cursor..].find(needle_lower) {
        let start = cursor + rel_pos;
        out.push_str(&input[cursor..start]);
        out.push_str(replacement);
        cursor = start + needle_lower.len();
    }
    out.push_str(&input[cursor..]);
    out
}

fn replace_char_user_tokens(input: &str, char_name: &str, user_name: &str) -> String {
    let step1 = replace_case_insensitive_literal(input, "{{char}}", char_name);
    replace_case_insensitive_literal(&step1, "{{user}}", user_name)
}

fn join_group_card_field<F>(
    members: &[Arc<Character>],
    field_name: &str,
    join_prefix: &str,
    join_suffix: &str,
    user_name: &str,
    getter: F,
    ensure_start_tag: bool,
) -> String
where
    F: Fn(&Character) -> &str,
{
    let mut values = Vec::<String>::new();
    for member in members {
        let trimmed = getter(member).trim();
        if trimmed.is_empty() {
            continue;
        }
        let body = if ensure_start_tag && !trimmed.starts_with("<START>") {
            format!("<START>\n{trimmed}")
        } else {
            trimmed.to_string()
        };
        let prefix = replace_char_user_tokens(
            &replace_case_insensitive_literal(join_prefix, "<fieldname>", field_name),
            &member.name,
            user_name,
        );
        let suffix = replace_char_user_tokens(
            &replace_case_insensitive_literal(join_suffix, "<fieldname>", field_name),
            &member.name,
            user_name,
        );
        let rendered_body = replace_char_user_tokens(
            &replace_case_insensitive_literal(&body, "<fieldname>", field_name),
            &member.name,
            user_name,
        );
        values.push(format!("{prefix}{rendered_body}{suffix}"));
    }
    values.join("\n")
}
