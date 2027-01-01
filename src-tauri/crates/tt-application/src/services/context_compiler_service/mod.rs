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
use crate::services::chat_completion_service::ChatCompletionService;
use crate::services::chat_payload_loader::load_chat_header_and_messages;
use crate::services::chat_state_service::ChatStateService;
use crate::services::llm_connection_service::LlmConnectionService;
use crate::services::prompt_template_service::{
    HostVariableScopeCoordinator, PromptTemplateService, TemplateSession,
    TemplateSessionCheckpoint, merge_persistent_injects,
};
use crate::services::regex_service::{RegexQuery, RegexService};
use crate::services::tokenization_service::TokenizationService;
use crate::services::world_compiler_service::{WorldCompilerLlmClient, WorldCompilerService};
use crate::services::world_info_engine_service::{
    WorldInfoActivationResult, WorldInfoActivationSession, WorldInfoEngineService,
};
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
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use history_budget::{BudgetEnforcementOutcome, enforce_history_token_budget};
use macros_and_ejs::{ChatVariableSnapshots, derive_seed};
use messages::{
    extract_moonshot_prefill_reasoning, prepare_preset_entry_fields, tool_definition_from_entry,
};
use preset::resolve_context_limits_with_overrides;
use types::{PromptAssemblyState, ReasoningPromptConfig, ResolvedCardFields};
use world_info::PendingCompilerPlanCommit;

pub(crate) use preset::current_preset_ref;
pub use types::{
    CompileAgentInvocationRequest, CompileChatContextInput, CompileChatContextRequest,
    CompileSessionContextRequest, CompiledContext, ContextLimits, WorldInfoCompilerMode,
};
pub(crate) use world_info::WorldCompilerRuntimePlan;
pub use world_info::{
    LoadedWorldInfoSettings, load_world_info_settings_from_doc, resolve_oai_settings_model_id,
};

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

/// Finalizes a Compiler-mode `WorldInfoActivationSession` after `enforce_history_token_budget`.
///
/// If the budget enforcement pass reclaimed the standalone `world_compiler:scene_brief` message,
/// rolls back the `TemplateSession` checkpoint captured right before WorldCompiler ran (undoing
/// all dynamic EJS side effects from the reclaimed brief) and records an empty admission with
/// `brief_tokens == 0` so neither `activated_refs` nor `next_timed_state` (`sticky`/`cooldown`)
/// advance for reclaimed entries.
fn finalize_compiler_world_info_after_budget(
    mut world_info_session: WorldInfoActivationSession,
    pending_commit: Option<PendingCompilerPlanCommit>,
    ejs_checkpoint: TemplateSessionCheckpoint,
    template_session: &TemplateSession,
    budget_outcome: BudgetEnforcementOutcome,
) -> WorldInfoActivationResult {
    if budget_outcome.reclaimed_world_compiler_scene_brief {
        let rolled_back_ejs = template_session.rollback(ejs_checkpoint);
        if let Some(commit) = pending_commit {
            commit.commit_reclaimed(
                &mut world_info_session,
                budget_outcome.reclaimed_scene_brief_tokens,
                rolled_back_ejs,
            );
        }
    } else if let Some(commit) = pending_commit {
        commit.commit(&mut world_info_session);
    }
    world_info_session.finalize()
}

/// Unified Rust-native prompt & context compiler.
///
/// Serves as the single compilation entry point for standard Chat Completion generation,
/// RequestInspector previews, Chat Agent runs (root / SubAgent / Handoff), and Session
/// runs (initial start + compaction rebuild), eliminating all cross-WebView prompt
/// assembly roundtrips (`prompt_assembly_requested`).
pub struct ContextCompilerService {
    world_info_engine: Arc<WorldInfoEngineService>,
    world_compiler: Option<Arc<WorldCompilerService>>,
    world_compiler_chat_completion: Option<Arc<ChatCompletionService>>,
    world_compiler_llm_client: Option<Arc<dyn WorldCompilerLlmClient>>,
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
            world_compiler_chat_completion: None,
            world_compiler_llm_client: None,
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

    pub fn with_world_compiler_chat_completion(
        mut self,
        service: Arc<ChatCompletionService>,
    ) -> Self {
        self.world_compiler_chat_completion = Some(service);
        self
    }

    pub fn with_world_compiler_llm_client(
        mut self,
        client: Arc<dyn WorldCompilerLlmClient>,
    ) -> Self {
        self.world_compiler_llm_client = Some(client);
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

        // Allocate a strictly monotonic turn-ordering ticket synchronously BEFORE ANY `.await`
        // (preset/history I/O, retrieval, `route_identity().await`) for potentially eligible live
        // chat compilations so a slower earlier request can never out-order a newer turn's
        // cross-turn session memory snapshot.
        let turn_memory_ticket = if !request.read_only_preview
            && request.up_to_message_count.is_none()
            && request.inline_messages.is_none()
            && !request.continue_mode
            && request.chat_ref.is_some()
            && matches!(
                request.generation_type.trim().to_ascii_lowercase().as_str(),
                "" | "normal" | "group_chat"
            ) {
            self.world_compiler
                .as_ref()
                .map(|wc| wc.allocate_turn_memory_ticket())
        } else {
            None
        };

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

        let native_settings = self
            .settings_repository
            .load_tauritavern_settings()
            .await
            .unwrap_or_default();
        let wc_settings = &native_settings.world_compiler;

        let wi_settings = self
            .settings_repository
            .load_shared_user_settings()
            .await
            .ok()
            .map(|stored| load_world_info_settings_from_doc(&stored.settings))
            .unwrap_or_default();
        let native_plugin_mode = wc_settings
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(WorldInfoCompilerMode::parse_str);
        let compiler_mode = request
            .world_info_compiler_mode
            .or(native_plugin_mode)
            .or(wi_settings.compiler_mode)
            .unwrap_or(WorldInfoCompilerMode::Legacy);
        let use_world_compiler =
            self.world_compiler.is_some() && compiler_mode != WorldInfoCompilerMode::Legacy;

        let preloaded_headers: Option<Arc<Vec<WorldEntryHeader>>> = if use_world_compiler {
            let mut seen_books = HashSet::<&str>::new();
            let mut unique_header_books = Vec::<String>::new();
            for name in &active_world_books {
                let trimmed = name.trim();
                if !trimmed.is_empty() && seen_books.insert(trimmed) {
                    unique_header_books.push(trimmed.to_string());
                }
            }
            if request.include_world_info {
                for forced in &request.forced_world_info_refs {
                    let world = forced.world.trim();
                    let uid = forced.uid.trim();
                    if !world.is_empty() && !uid.is_empty() && seen_books.insert(world) {
                        unique_header_books.push(world.to_string());
                    }
                }
            }
            if !unique_header_books.is_empty()
                && let Some(world_compiler) = self.world_compiler.as_ref()
            {
                let headers = world_compiler
                    .world_info_repository()
                    .list_entry_headers_for_books(&unique_header_books)
                    .await?;
                Some(Arc::new(headers))
            } else {
                None
            }
        } else {
            None
        };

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
                preloaded_headers.as_ref().map(Arc::clone),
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
                effective_read_only_preview,
                &generation_parameters,
                scoped_books,
                &raw_messages,
                character.as_deref(),
                &resolved_cards,
                &effective_state,
                &context_limits,
                deterministic_seed,
                &template_session,
                &regex_scripts,
                &wi_settings,
                wc_settings,
                compiler_mode,
                use_world_compiler,
                preloaded_headers,
                turn_memory_ticket,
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

        enum DeferredWorldInfo {
            Finalized(Box<WorldInfoActivationResult>),
            CompilerPending {
                session: Box<WorldInfoActivationSession>,
                pending_commit: Option<Box<PendingCompilerPlanCommit>>,
                ejs_checkpoint: Box<TemplateSessionCheckpoint>,
            },
        }

        let deferred_world_info = if world_info_session.is_compiler_mode() {
            // In compiler mode, assemble all non-WI EphemeralTail sections, WorldInfo `@INJECT`
            // / `[GENERATE:BEFORE|AFTER]` entries, and generation-mode prompts BEFORE running
            // WorldCompiler so joint budget calculation reserves every fixed post-history
            // overhead accurately and already-executed shortcut entries never run twice.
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
                false,
            )
            .await?;

            let pre_compiler_activated_refs = world_info_session.activated_refs().clone();
            let inject_outcome = self
                .apply_world_info_injects_with_activated_refs(
                    request.include_world_info,
                    &active_world_books,
                    &pre_compiler_activated_refs,
                    &template_session,
                    &regex_scripts,
                    &context_limits,
                    deterministic_seed,
                    &mut assembly,
                )
                .await?;
            world_info_session.record_pre_executed_generate_inject_refs(
                &inject_outcome.injected_enabled_generate_entries,
            );

            self.append_generation_mode_prompts(
                &request,
                &preset_doc,
                is_group,
                &template_session,
                &context_limits,
                &mut assembly,
            )
            .await?;

            let wi_ejs_checkpoint = template_session.checkpoint();
            let pending_commit = self
                .insert_compiled_ephemeral_world_info_message(
                    &mut world_info_session,
                    &template_session,
                    &regex_scripts,
                    &context_limits,
                    inject_outcome.executed_refs,
                    &mut assembly,
                )
                .await?;

            DeferredWorldInfo::CompilerPending {
                session: Box::new(world_info_session),
                pending_commit: pending_commit.map(Box::new),
                ejs_checkpoint: Box::new(wi_ejs_checkpoint),
            }
        } else {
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
                true,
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

            DeferredWorldInfo::Finalized(Box::new(world_info))
        };

        // 6. Enforce mandatory context token budget across history turns atomically.
        let budget_outcome = enforce_history_token_budget(
            &mut assembly,
            &context_limits,
            request.tool_token_overhead,
        )?;
        let world_info = match deferred_world_info {
            DeferredWorldInfo::Finalized(world_info) => *world_info,
            DeferredWorldInfo::CompilerPending {
                session,
                pending_commit,
                ejs_checkpoint,
            } => finalize_compiler_world_info_after_budget(
                *session,
                pending_commit.map(|commit| *commit),
                *ejs_checkpoint,
                &template_session,
                budget_outcome,
            ),
        };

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

    pub(super) async fn count_tokens_detailed(&self, model: &str, text: &str) -> (usize, bool) {
        if text.is_empty() {
            return (0, false);
        }
        if model.trim().is_empty() {
            return (estimate_tokens_fast(text), true);
        }
        match self
            .tokenization_service
            .count_text_tokens(TextTokenCountRequestDto {
                model: model.to_owned(),
                text: text.to_owned(),
            })
            .await
        {
            Ok(res) => (res.count, res.fallback),
            Err(_) => (estimate_tokens_fast(text), true),
        }
    }

    async fn count_tokens(&self, model: &str, text: &str) -> usize {
        self.count_tokens_detailed(model, text).await.0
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

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::{Map, Value, json};
    use tokio::sync::{Mutex, watch};

    use super::*;
    use crate::services::embedding_service::EmbeddingService;
    use crate::services::generation_runtime::GenerationRuntime;
    use crate::services::noop_deps_test_support::NoopDeps;
    use crate::services::world_compiler_service::{
        CompilerLlmRequest, CompilerLlmResponse, WorldCompilerLlmClient,
    };
    use crate::services::world_info_engine_service::WorldInfoActivationSession;
    use crate::test_support::TestSecretRepository;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::observability::{
        ProvenanceSegmentKind, ProvenanceSourceKind, RequestDescriptionDto, RequestTransportDto,
    };
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::agent::AgentModelContentPart;
    use tt_domain::models::chat::{Chat, ChatMessage};
    use tt_domain::models::llm_connection::{
        LLM_CONNECTION_KIND, LLM_CONNECTION_SCHEMA_VERSION, LlmConnectionAdapterHints,
        LlmConnectionAuth, LlmConnectionCapabilities, LlmConnectionDefinition,
        LlmConnectionEndpoint, LlmConnectionId, LlmConnectionProvider, LlmConnectionRouting,
        LlmConnectionSecretRef, LlmConnectionSummary,
    };
    use tt_domain::models::persona::Personas;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::regex_script::RegexPlacement;
    use tt_domain::models::secret::SecretKeys;
    use tt_domain::models::settings::revision::{
        GlobalVariablesUpdate, SettingsRevisionTransition, UserSettingsRevision,
    };
    use tt_domain::models::settings::{
        ChatBackupSettings, SettingsSnapshot, TauriTavernSettings, WorldCompilerSettings,
    };
    use tt_domain::models::world_info::compiler::{
        CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple,
        CompiledUnit, CompilerSourceMode, EntryAudience, EntrySemanticRole, UnitKind,
        WORLD_IR_VERSION, compute_entry_compile_fingerprint,
    };
    use tt_domain::models::world_info::distill::{
        estimate_tokens_fast, refresh_entry_derived_fields,
    };
    use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
    use tt_domain::models::world_info::{
        SelectiveLogic, WorldBookMeta, WorldBookScope, WorldEntry, WorldEntryL1Source,
    };
    use tt_ports::avatar_images::ImageCrop;
    use tt_ports::byte_reader::ByteReader;
    use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
    use tt_ports::prompt_template::{
        PromptTemplateEvalOutput, PromptTemplateEvalRequest, PromptTemplateEvaluator,
        PromptTemplateHost,
    };
    use tt_ports::repositories::character_repository::{
        CharacterChat, CharacterCreateResult, CharacterRepository, StoredCharacter,
    };
    use tt_ports::repositories::chat_completion_repository::{
        ChatCompletionApiConfig, ChatCompletionNormalizationReport, ChatCompletionRepository,
        ChatCompletionRepositoryGenerateResponse, ChatCompletionSource, ChatCompletionStreamDelta,
        ChatCompletionWireCodec, ChatCompletionWirePayloadRequest, EncodedWirePayload,
        GenerationCall, WireRequest,
    };
    use tt_ports::repositories::chat_repository::{
        CharacterChatIdentity, ChatBackupCatalogEntry, ChatMessageSearchHit,
        ChatMessageSearchQuery, ChatMessagesReadResult, ChatPayloadChunk, ChatPayloadCursor,
        ChatPayloadTail, ChatRepository, ChatSearchResult, FindLastMessageQuery,
        LocatedChatMessage, PinnedCharacterChat,
    };
    use tt_ports::repositories::chat_state_repository::{
        AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateCommitOutcome,
        ChatStateRepository, OutputSideEffectRecord,
    };
    use tt_ports::repositories::llm_connection_repository::LlmConnectionRepository;
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::prompt_cache_repository::{
        PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
    };
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::settings_repository::{
        PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult,
        SettingsRepository, StoredUserSettings,
    };
    use tt_ports::repositories::tokenizer_repository::{Estimated, TokenizerRepository};
    use tt_ports::repositories::world_compiler_repository::{
        BookManifestUpdate, CompiledUnitFtsHit, ScopedSemanticGraphCas, WorldCompilerRepository,
    };
    use tt_ports::repositories::world_info_repository::{
        WorldBookReplaceMode, WorldEntryFtsHit, WorldEntryHeader, WorldInfoRepository,
    };

    #[derive(Default)]
    struct TestWorldInfoRepo {
        books: Mutex<HashMap<String, (WorldBookMeta, Vec<WorldEntry>)>>,
        list_entries_calls: AtomicUsize,
        list_entries_for_books_calls: AtomicUsize,
        list_entry_headers_for_books_calls: AtomicUsize,
        get_entries_by_keys_calls: AtomicUsize,
        full_entries_read: AtomicUsize,
        full_body_bytes_read: AtomicUsize,
    }

    impl TestWorldInfoRepo {
        fn reset_counts(&self) {
            self.list_entries_calls.store(0, Ordering::SeqCst);
            self.list_entries_for_books_calls.store(0, Ordering::SeqCst);
            self.list_entry_headers_for_books_calls
                .store(0, Ordering::SeqCst);
            self.get_entries_by_keys_calls.store(0, Ordering::SeqCst);
            self.full_entries_read.store(0, Ordering::SeqCst);
            self.full_body_bytes_read.store(0, Ordering::SeqCst);
        }

        async fn total_book_body_bytes(&self, book_name: &str) -> usize {
            self.books
                .lock()
                .await
                .get(book_name)
                .map(|(_, entries)| entries.iter().map(|e| e.content.len()).sum())
                .unwrap_or(0)
        }

        async fn put_book(&self, book_name: &str, entries: Vec<WorldEntry>) {
            let entries: Vec<WorldEntry> = entries
                .into_iter()
                .map(|mut e| {
                    e.book_name = book_name.to_string();
                    refresh_entry_derived_fields(&mut e, false);
                    e
                })
                .collect();
            let meta = WorldBookMeta {
                name: book_name.to_string(),
                display_name: book_name.to_string(),
                book_meta_raw: "{}".to_string(),
                entry_key_order: entries.iter().map(|e| e.entry_key.clone()).collect(),
                entry_count: entries.len(),
                constant_tokens: entries
                    .iter()
                    .filter(|e| e.constant && !e.disabled)
                    .map(|e| e.token_count)
                    .sum(),
                revision: 1,
                updated_at_ms: 1_700_000_000_000,
            };
            self.books
                .lock()
                .await
                .insert(book_name.to_string(), (meta, entries));
        }
    }

    #[async_trait]
    impl WorldInfoRepository for TestWorldInfoRepo {
        async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            Ok(None)
        }
        async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
            self.books.lock().await.remove(name);
            Ok(())
        }
        async fn import_world_info(
            &self,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(self.books.lock().await.keys().cloned().collect())
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_world_book_meta(
            &self,
            name: &str,
        ) -> Result<Option<WorldBookMeta>, DomainError> {
            Ok(self.books.lock().await.get(name).map(|(m, _)| m.clone()))
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            Ok(self
                .books
                .lock()
                .await
                .values()
                .map(|(m, _)| m.clone())
                .collect())
        }
        async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
            self.list_entries_calls.fetch_add(1, Ordering::SeqCst);
            let out = self
                .books
                .lock()
                .await
                .get(book_name)
                .map(|(_, entries)| entries.clone())
                .unwrap_or_default();
            self.full_entries_read
                .fetch_add(out.len(), Ordering::SeqCst);
            self.full_body_bytes_read
                .fetch_add(out.iter().map(|e| e.content.len()).sum(), Ordering::SeqCst);
            Ok(out)
        }
        async fn list_entries_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.list_entries_for_books_calls
                .fetch_add(1, Ordering::SeqCst);
            let books = self.books.lock().await;
            let mut out = Vec::new();
            for name in book_names {
                if let Some((_, entries)) = books.get(name) {
                    out.extend(entries.iter().cloned());
                }
            }
            self.full_entries_read
                .fetch_add(out.len(), Ordering::SeqCst);
            self.full_body_bytes_read
                .fetch_add(out.iter().map(|e| e.content.len()).sum(), Ordering::SeqCst);
            Ok(out)
        }
        async fn list_entry_headers_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntryHeader>, DomainError> {
            self.list_entry_headers_for_books_calls
                .fetch_add(1, Ordering::SeqCst);
            let books = self.books.lock().await;
            let mut out = Vec::new();
            let mut seen = HashSet::<&str>::new();
            for name in book_names {
                if !name.is_empty()
                    && seen.insert(name.as_str())
                    && let Some((_, entries)) = books.get(name)
                {
                    out.extend(entries.iter().map(WorldEntryHeader::from_entry));
                }
            }
            Ok(out)
        }
        async fn get_entry(
            &self,
            book_name: &str,
            uid: i64,
        ) -> Result<Option<WorldEntry>, DomainError> {
            let entry = self
                .books
                .lock()
                .await
                .get(book_name)
                .and_then(|(_, entries)| entries.iter().find(|e| e.uid == uid).cloned());
            if let Some(ref found) = entry {
                self.full_entries_read.fetch_add(1, Ordering::SeqCst);
                self.full_body_bytes_read
                    .fetch_add(found.content.len(), Ordering::SeqCst);
            }
            Ok(entry)
        }
        async fn get_entries_by_keys(
            &self,
            keys: &[(String, i64)],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.get_entries_by_keys_calls
                .fetch_add(1, Ordering::SeqCst);
            let books = self.books.lock().await;
            let mut seen = HashSet::<(&str, i64)>::new();
            let mut out = Vec::new();
            for (book_name, uid) in keys {
                if !book_name.is_empty()
                    && seen.insert((book_name.as_str(), *uid))
                    && let Some((_, entries)) = books.get(book_name)
                    && let Some(entry) = entries.iter().find(|e| e.uid == *uid)
                {
                    out.push(entry.clone());
                }
            }
            self.full_entries_read
                .fetch_add(out.len(), Ordering::SeqCst);
            self.full_body_bytes_read
                .fetch_add(out.iter().map(|e| e.content.len()).sum(), Ordering::SeqCst);
            Ok(out)
        }
        async fn upsert_entry(
            &self,
            _: &str,
            entry: WorldEntry,
        ) -> Result<WorldEntry, DomainError> {
            Ok(entry)
        }
        async fn upsert_entries_batch(
            &self,
            book_name: &str,
            entries: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.put_book(book_name, entries.clone()).await;
            Ok(entries)
        }
        async fn replace_book_entries(
            &self,
            book_name: &str,
            entries: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.put_book(book_name, entries.clone()).await;
            Ok(entries)
        }
        async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn update_entry_l1(
            &self,
            _: &str,
            _: i64,
            _: String,
            _: WorldEntryL1Source,
            _: String,
        ) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            Ok(Vec::new())
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
    }

    #[derive(Default)]
    struct TestWorldCompilerRepo {
        entries: Mutex<HashMap<(String, i64), CompiledEntryRecord>>,
        units: Mutex<HashMap<String, CompiledUnit>>,
        triples: Mutex<Vec<CompiledTriple>>,
        manifests: Mutex<HashMap<String, CompiledBookManifest>>,
        aliases: Mutex<Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>>,
        dependencies: Mutex<
            Vec<(
                String,
                tt_domain::models::world_info::compiler::CompiledDependencyEdge,
            )>,
        >,
        book_graph_states:
            Mutex<HashMap<String, tt_domain::models::world_info::compiler::CompiledBookGraphState>>,
        scope_views: Mutex<
            HashMap<
                (String, String),
                tt_domain::models::world_info::compiler::CompiledBookScopeView,
            >,
        >,
        scope_generation_seqs: Mutex<HashMap<String, i64>>,
    }

    impl TestWorldCompilerRepo {
        fn canonical_scope_books(book_name: &str, scope_books: &[String]) -> Vec<String> {
            let mut set = std::collections::BTreeSet::<String>::new();
            let trimmed_self = book_name.trim();
            if !trimmed_self.is_empty() {
                set.insert(trimmed_self.to_string());
            }
            for raw in scope_books {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    set.insert(trimmed.to_string());
                }
            }
            set.into_iter().collect()
        }

        fn allocate_next_scope_gen_locked(
            seqs: &mut HashMap<String, i64>,
            scope_views: &HashMap<
                (String, String),
                tt_domain::models::world_info::compiler::CompiledBookScopeView,
            >,
            book_name: &str,
            current_scope_gen: i64,
        ) -> i64 {
            let seq = seqs.get(book_name).copied().unwrap_or(0);
            let max_existing = scope_views
                .values()
                .filter(|v| v.book_name == book_name)
                .map(|v| v.graph_generation)
                .max()
                .unwrap_or(0);
            let next_gen = seq
                .max(max_existing)
                .max(current_scope_gen)
                .saturating_add(1);
            seqs.insert(book_name.to_string(), next_gen);
            next_gen
        }
    }

    #[async_trait]
    impl WorldCompilerRepository for TestWorldCompilerRepo {
        async fn list_compiled_entries(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .entries
                .lock()
                .await
                .values()
                .filter(|r| allowed.contains(r.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_compiled_units(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<CompiledUnit> = self
                .units
                .lock()
                .await
                .values()
                .filter(|u| allowed.contains(u.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
            Ok(out)
        }
        async fn get_compiled_unit(
            &self,
            unit_id: &str,
        ) -> Result<Option<CompiledUnit>, DomainError> {
            Ok(self.units.lock().await.get(unit_id).cloned())
        }
        async fn list_compiled_triples(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledTriple>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .triples
                .lock()
                .await
                .iter()
                .filter(|t| allowed.contains(t.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_book_manifests(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledBookManifest>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .manifests
                .lock()
                .await
                .values()
                .filter(|m| allowed.contains(m.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn upsert_compiled_entry_bundle(
            &self,
            bundle: CompiledEntryBundle,
        ) -> Result<(), DomainError> {
            self.upsert_compiled_book_bundles(vec![bundle], None).await
        }
        async fn upsert_compiled_book_bundles(
            &self,
            bundles: Vec<CompiledEntryBundle>,
            manifest: Option<CompiledBookManifest>,
        ) -> Result<(), DomainError> {
            let mut entries = self.entries.lock().await;
            let mut units = self.units.lock().await;
            let mut triples = self.triples.lock().await;
            for bundle in bundles {
                let book = bundle.entry.book_name.clone();
                let uid = bundle.entry.uid;
                entries.insert((book.clone(), uid), bundle.entry);
                units.retain(|_, u| !(u.book_name == book && u.uid == uid));
                for u in bundle.units {
                    units.insert(u.unit_id.clone(), u);
                }
                triples.retain(|t| !(t.book_name == book && t.uid == uid));
                triples.extend(bundle.triples);
            }
            if let Some(m) = manifest {
                self.manifests.lock().await.insert(m.book_name.clone(), m);
            }
            Ok(())
        }
        async fn prune_stale_book_ir(
            &self,
            book_name: &str,
            live_entries: &[(i64, String)],
        ) -> Result<usize, DomainError> {
            let live: HashMap<i64, &str> = live_entries
                .iter()
                .map(|(uid, sha)| (*uid, sha.as_str()))
                .collect();
            let mut entries = self.entries.lock().await;
            let mut units = self.units.lock().await;
            let mut triples = self.triples.lock().await;
            let stale: HashSet<i64> = entries
                .iter()
                .filter_map(|((b, uid), rec)| {
                    if b != book_name {
                        return None;
                    }
                    let keep = live
                        .get(uid)
                        .is_some_and(|sha| *sha == rec.content_sha256.as_str());
                    (!keep).then_some(*uid)
                })
                .collect();
            for uid in &stale {
                entries.remove(&(book_name.to_string(), *uid));
            }
            units.retain(|_, u| !(u.book_name == book_name && stale.contains(&u.uid)));
            triples.retain(|t| !(t.book_name == book_name && stale.contains(&t.uid)));
            Ok(stale.len())
        }
        async fn publish_compiled_book_snapshot(
            &self,
            book_name: &str,
            _: Option<i64>,
            live_entries: &[(i64, String)],
            bundles: Vec<CompiledEntryBundle>,
            manifest: BookManifestUpdate,
        ) -> Result<usize, DomainError> {
            let pruned = self.prune_stale_book_ir(book_name, live_entries).await?;
            let manifest_opt = match manifest {
                BookManifestUpdate::Upsert(m) => Some(m),
                BookManifestUpdate::Delete => {
                    self.manifests.lock().await.remove(book_name);
                    None
                }
                BookManifestUpdate::Keep => None,
            };
            self.upsert_compiled_book_bundles(bundles, manifest_opt)
                .await?;
            Ok(pruned)
        }
        async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
            self.entries.lock().await.retain(|(b, _), _| b != book_name);
            self.units
                .lock()
                .await
                .retain(|_, u| u.book_name != book_name);
            self.triples
                .lock()
                .await
                .retain(|t| t.book_name != book_name);
            self.manifests.lock().await.remove(book_name);
            self.aliases
                .lock()
                .await
                .retain(|a| a.book_name != book_name);
            self.dependencies
                .lock()
                .await
                .retain(|(_, d)| d.source_book != book_name);
            self.book_graph_states.lock().await.remove(book_name);
            self.scope_views
                .lock()
                .await
                .retain(|(b, _), _| b != book_name);
            self.scope_generation_seqs.lock().await.remove(book_name);
            Ok(())
        }
        async fn replace_book_semantic_graph(
            &self,
            book_name: &str,
            _expected_book_revision: Option<i64>,
            aliases: Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>,
            dependencies: Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>,
        ) -> Result<(), DomainError> {
            let mut stored_aliases = self.aliases.lock().await;
            stored_aliases.retain(|a| a.book_name != book_name);
            stored_aliases.extend(aliases);
            drop(stored_aliases);

            let mut stored_deps = self.dependencies.lock().await;
            stored_deps.retain(|(_, d)| d.source_book != book_name);
            stored_deps.extend(dependencies.into_iter().map(|d| (String::new(), d)));
            Ok(())
        }
        async fn replace_book_semantic_graph_with_state(
            &self,
            book_name: &str,
            expected_book_revision: Option<i64>,
            expected_graph_generation: Option<i64>,
            aliases: Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>,
            dependencies: Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>,
            mut graph_state: tt_domain::models::world_info::compiler::CompiledBookGraphState,
        ) -> Result<i64, DomainError> {
            let states = self.book_graph_states.lock().await;
            let current_gen = states
                .get(book_name)
                .map(|s| s.graph_generation)
                .unwrap_or(0);
            if let Some(expected_gen) = expected_graph_generation
                && current_gen != expected_gen
            {
                return Err(DomainError::Conflict(format!(
                    "graph_generation mismatch for `{book_name}`: expected {expected_gen}, actual {current_gen}"
                )));
            }
            drop(states);
            self.replace_book_semantic_graph(
                book_name,
                expected_book_revision,
                aliases,
                dependencies,
            )
            .await?;
            let next_gen = current_gen + 1;
            graph_state.graph_generation = next_gen;
            self.book_graph_states
                .lock()
                .await
                .insert(book_name.to_string(), graph_state);
            Ok(next_gen)
        }
        async fn list_book_graph_states(
            &self,
            book_names: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookGraphState>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .book_graph_states
                .lock()
                .await
                .values()
                .filter(|s| allowed.contains(s.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| a.book_name.cmp(&b.book_name));
            Ok(out)
        }
        async fn replace_book_scoped_semantic_graph(
            &self,
            book_name: &str,
            cas: &ScopedSemanticGraphCas,
            aliases: Option<Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>>,
            intra_dependencies: Option<
                Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>,
            >,
            cross_dependencies: Vec<
                tt_domain::models::world_info::compiler::CompiledDependencyEdge,
            >,
            mut scope_view: tt_domain::models::world_info::compiler::CompiledBookScopeView,
            book_graph_state: Option<
                tt_domain::models::world_info::compiler::CompiledBookGraphState,
            >,
        ) -> Result<i64, DomainError> {
            if book_name.trim().is_empty() {
                return Err(DomainError::InvalidData(
                    "replace_book_scoped_semantic_graph book_name must not be empty".to_string(),
                ));
            }
            if scope_view.book_name != book_name {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookScopeView.book_name (`{}`) does not match target book `{book_name}`",
                    scope_view.book_name
                )));
            }
            let canonical_scope = Self::canonical_scope_books(book_name, &scope_view.scope_books);
            let expected_hash =
                tt_domain::models::world_info::compiler::compute_scope_hash(&canonical_scope);
            if scope_view.scope_hash.trim().is_empty() || scope_view.scope_hash != expected_hash {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookScopeView.scope_hash (`{}`) does not match canonical hash (`{expected_hash}`)",
                    scope_view.scope_hash
                )));
            }
            let mutates_shared_graph =
                aliases.is_some() || intra_dependencies.is_some() || book_graph_state.is_some();
            if mutates_shared_graph && cas.expected_book_graph_generation.is_none() {
                return Err(DomainError::InvalidData(
                    "expected_book_graph_generation is required when mutating shared aliases, intra-book edges, or book_graph_state".to_string(),
                ));
            }

            let mut states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let view_key = (book_name.to_string(), scope_view.scope_hash.clone());
            let current_scope_gen = scope_views
                .get(&view_key)
                .map(|v| v.graph_generation)
                .unwrap_or(0);
            if let Some(expected_gen) = cas.expected_scope_generation
                && current_scope_gen != expected_gen
            {
                return Err(DomainError::Conflict(format!(
                    "scope_view generation mismatch for (`{book_name}`, `{}`): expected {expected_gen}, actual {current_scope_gen}",
                    scope_view.scope_hash
                )));
            }
            let current_book_gen = states.get(book_name).map_or(0, |s| s.graph_generation);
            if let Some(expected_book_gen) = cas.expected_book_graph_generation
                && current_book_gen != expected_book_gen
            {
                return Err(DomainError::Conflict(format!(
                    "world_ir_book_graph_state generation conflict for '{book_name}': expected {expected_book_gen}, current {current_book_gen}"
                )));
            }
            if book_graph_state.is_some()
                && let Some(ref exp_active_scope) = cas.expected_active_scope_books
            {
                let expected_canonical = if exp_active_scope.iter().any(|n| !n.trim().is_empty()) {
                    Self::canonical_scope_books(book_name, exp_active_scope)
                } else {
                    Vec::new()
                };
                let current_canonical = states
                    .get(book_name)
                    .map(|s| {
                        if s.scope_books.iter().any(|n| !n.trim().is_empty()) {
                            Self::canonical_scope_books(book_name, &s.scope_books)
                        } else {
                            Vec::new()
                        }
                    })
                    .unwrap_or_default();
                if current_canonical != expected_canonical {
                    return Err(DomainError::Conflict(format!(
                        "world_ir_book_graph_state active scope_books conflict for '{book_name}': expected {expected_canonical:?}, current {current_canonical:?}"
                    )));
                }
            }

            let next_scope_gen = Self::allocate_next_scope_gen_locked(
                &mut seqs,
                &scope_views,
                book_name,
                current_scope_gen,
            );
            if let Some(alias_rows) = aliases {
                let mut stored_aliases = self.aliases.lock().await;
                stored_aliases.retain(|a| a.book_name != book_name);
                stored_aliases.extend(alias_rows);
            }
            let protected_hash = scope_view.scope_hash.clone();
            let mut stored_deps = self.dependencies.lock().await;
            if let Some(intra_rows) = intra_dependencies {
                stored_deps.retain(|(sh, d)| !(d.source_book == book_name && sh.is_empty()));
                stored_deps.extend(intra_rows.into_iter().map(|d| (String::new(), d)));
            }
            stored_deps.retain(|(existing_sh, d)| {
                !(d.source_book == book_name && existing_sh == &protected_hash)
            });
            stored_deps.extend(
                cross_dependencies
                    .into_iter()
                    .map(|d| (protected_hash.clone(), d)),
            );

            scope_view.graph_generation = next_scope_gen;
            scope_view.scope_books = canonical_scope;
            scope_views.insert(view_key, scope_view);

            if mutates_shared_graph {
                let next_book_gen = current_book_gen.saturating_add(1);
                if let Some(mut gs) = book_graph_state {
                    gs.graph_generation = next_book_gen;
                    gs.scope_books = Self::canonical_scope_books(book_name, &gs.scope_books);
                    states.insert(book_name.to_string(), gs);
                } else if let Some(existing) = states.get_mut(book_name) {
                    existing.graph_generation = next_book_gen;
                }
            }

            let max_cached =
                tt_domain::models::world_info::compiler::MAX_CACHED_SCOPE_VIEWS_PER_BOOK;
            let mut candidates: Vec<(i64, String)> = scope_views
                .values()
                .filter(|v| v.book_name == book_name)
                .map(|v| (v.last_used_at_ms, v.scope_hash.clone()))
                .collect();
            if candidates.len() > max_cached {
                let excess = candidates.len() - max_cached;
                candidates.retain(|(_, sh)| sh != &protected_hash);
                candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                for (_, evicted_hash) in candidates.into_iter().take(excess) {
                    scope_views.remove(&(book_name.to_string(), evicted_hash.clone()));
                    if !evicted_hash.is_empty() {
                        stored_deps
                            .retain(|(sh, d)| !(d.source_book == book_name && sh == &evicted_hash));
                    }
                }
            }
            Ok(next_scope_gen)
        }
        async fn list_book_scope_views(
            &self,
            book_names: &[String],
            scope_hash: &str,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookScopeView>, DomainError>
        {
            if book_names.is_empty() || scope_hash.is_empty() {
                return Ok(Vec::new());
            }
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .scope_views
                .lock()
                .await
                .values()
                .filter(|v| allowed.contains(v.book_name.as_str()) && v.scope_hash == scope_hash)
                .cloned()
                .collect();
            out.sort_by(|a, b| a.book_name.cmp(&b.book_name));
            Ok(out)
        }
        async fn list_all_book_scope_views_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookScopeView>, DomainError>
        {
            let ref_set: HashSet<&str> = referenced_books.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .scope_views
                .lock()
                .await
                .values()
                .filter(|v| {
                    !ref_set.contains(v.book_name.as_str())
                        && v.scope_books.iter().any(|b| ref_set.contains(b.as_str()))
                })
                .cloned()
                .collect();
            out.sort_by(|a, b| {
                a.book_name
                    .cmp(&b.book_name)
                    .then_with(|| a.scope_hash.cmp(&b.scope_hash))
            });
            Ok(out)
        }
        async fn invalidate_book_scope_views_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<usize, DomainError> {
            let ref_set: HashSet<&str> = referenced_books.iter().map(String::as_str).collect();
            let mut views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let mut matching_keys: Vec<(String, String)> = views
                .iter()
                .filter(|(_, view)| {
                    !ref_set.contains(view.book_name.as_str())
                        && view
                            .scope_books
                            .iter()
                            .any(|b| ref_set.contains(b.as_str()))
                })
                .map(|(k, _)| k.clone())
                .collect();
            matching_keys.sort();
            let count = matching_keys.len();
            for key in matching_keys {
                if let Some(current_gen) = views.get(&key).map(|v| v.graph_generation) {
                    let next_gen = Self::allocate_next_scope_gen_locked(
                        &mut seqs,
                        &views,
                        &key.0,
                        current_gen,
                    );
                    if let Some(view) = views.get_mut(&key) {
                        view.graph_generation = next_gen;
                        view.graph_fingerprint.clear();
                        view.vector_linked_model_profile.clear();
                        view.completed_at_ms = 0;
                    }
                }
            }
            Ok(count)
        }
        async fn touch_book_scope_views(
            &self,
            book_names: &[String],
            scope_hash: &str,
            now_ms: i64,
        ) -> Result<(), DomainError> {
            if book_names.is_empty() || scope_hash.is_empty() {
                return Ok(());
            }
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            for view in self.scope_views.lock().await.values_mut() {
                if allowed.contains(view.book_name.as_str()) && view.scope_hash == scope_hash {
                    view.last_used_at_ms = view.last_used_at_ms.max(now_ms);
                }
            }
            Ok(())
        }
        async fn list_compiled_entity_aliases(
            &self,
            book_names: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .aliases
                .lock()
                .await
                .iter()
                .filter(|a| allowed.contains(a.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| {
                a.book_name
                    .cmp(&b.book_name)
                    .then_with(|| a.uid.cmp(&b.uid))
                    .then_with(|| a.unit_id.cmp(&b.unit_id))
                    .then_with(|| a.alias_norm.cmp(&b.alias_norm))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies(
            &self,
            book_names: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(_, d)| allowed.contains(d.source_book.as_str()))
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies_in_scope(
            &self,
            book_names: &[String],
            scope_hash: &str,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(sh, d)| {
                    allowed.contains(d.source_book.as_str())
                        && (sh.is_empty() || scope_hash.is_empty() || sh == scope_hash)
                })
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies_for_sources(
            &self,
            source_keys: &[(String, i64)],
            limit: usize,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            self.list_compiled_dependencies_for_sources_in_scope(source_keys, None, "", limit)
                .await
        }
        async fn list_compiled_dependencies_for_sources_in_scope(
            &self,
            source_keys: &[(String, i64)],
            source_unit_ids: Option<&[(String, i64, String)]>,
            scope_hash: &str,
            limit: usize,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            if source_keys.is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            if matches!(source_unit_ids, Some([])) {
                return Ok(Vec::new());
            }
            let allowed: HashSet<(&str, i64)> = source_keys
                .iter()
                .map(|(b, uid)| (b.as_str(), *uid))
                .collect();
            let allowed_units: Option<HashSet<(&str, i64, &str)>> = source_unit_ids.map(|units| {
                units
                    .iter()
                    .map(|(b, uid, unit_id)| (b.as_str(), *uid, unit_id.as_str()))
                    .collect()
            });
            let mut out: Vec<_> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(sh, d)| {
                    allowed.contains(&(d.source_book.as_str(), d.source_uid))
                        && (sh.is_empty() || scope_hash.is_empty() || sh == scope_hash)
                        && allowed_units.as_ref().is_none_or(|unit_set| {
                            d.source_unit_id.is_empty()
                                || unit_set.contains(&(
                                    d.source_book.as_str(),
                                    d.source_uid,
                                    d.source_unit_id.as_str(),
                                ))
                        })
                })
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            out.truncate(limit);
            Ok(out)
        }
        async fn search_units_fts(
            &self,
            query: &str,
            book_names: &[String],
            limit: usize,
        ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let terms: Vec<String> = query
                .split_whitespace()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| s.chars().count() >= 2)
                .collect();
            if terms.is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            let units = self.units.lock().await;
            let mut hits = Vec::new();
            for unit in units.values() {
                if !allowed.contains(unit.book_name.as_str()) {
                    continue;
                }
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.trigger_intents.join(" ")
                )
                .to_lowercase();
                let matched = terms
                    .iter()
                    .filter(|t| haystack.contains(t.as_str()))
                    .count();
                if matched > 0 {
                    hits.push(CompiledUnitFtsHit {
                        unit: unit.clone(),
                        rank: matched as f32,
                    });
                }
            }
            hits.sort_by(|a, b| {
                b.rank
                    .total_cmp(&a.rank)
                    .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
            });
            hits.truncate(limit);
            Ok(hits)
        }
    }

    struct TestSettingsRepo {
        doc: Mutex<JsonDocument>,
        native: Mutex<TauriTavernSettings>,
    }

    impl TestSettingsRepo {
        fn new(value: Value) -> Self {
            Self {
                doc: Mutex::new(JsonDocument::from_serialize(&value).expect("settings doc")),
                native: Mutex::new(TauriTavernSettings::default()),
            }
        }
    }

    #[async_trait]
    impl SettingsRepository for TestSettingsRepo {
        async fn save_tauritavern_settings(
            &self,
            settings: &TauriTavernSettings,
        ) -> Result<(), DomainError> {
            *self.native.lock().await = settings.clone();
            Ok(())
        }
        async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
            Ok(self.native.lock().await.clone())
        }
        async fn reset_tauritavern_settings(
            &self,
            _: ChatBackupSettings,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn save_user_settings(&self, doc: JsonDocument) -> Result<Personas, DomainError> {
            *self.doc.lock().await = doc;
            Ok(Personas::default())
        }
        async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
            Ok(StoredUserSettings {
                settings: self.doc.lock().await.clone(),
                revision: UserSettingsRevision {
                    hash_algorithm: "sha256".to_string(),
                    settings_hash: "test-rev".to_string(),
                },
                section_hashes: BTreeMap::new(),
            })
        }
        async fn reset_user_settings(&self, _: &[String]) -> Result<(), DomainError> {
            Ok(())
        }
        async fn begin_commit(
            &self,
            _: Option<UserSettingsRevision>,
        ) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(
            &self,
            _: &str,
            _: u64,
        ) -> Result<SettingsCommitResult, DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn create_snapshot(&self, _: JsonDocument) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
            Ok(Vec::new())
        }
        async fn load_snapshot(&self, _: &str) -> Result<JsonDocument, DomainError> {
            unimplemented!()
        }
        async fn get_sillytavern_settings_signature(
            &self,
        ) -> Result<SettingsAggregateSignature, DomainError> {
            Ok(SettingsAggregateSignature::default())
        }
        async fn get_themes(&self) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_moving_ui_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_quick_reply_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_reasoning_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            Ok((Vec::new(), Vec::new()))
        }
        async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
            unimplemented!()
        }
        async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
        async fn update_global_worldbooks(
            &self,
            books: Vec<String>,
        ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
            let rev = UserSettingsRevision {
                hash_algorithm: "sha256".to_string(),
                settings_hash: "test-rev".to_string(),
            };
            Ok((
                books,
                SettingsRevisionTransition {
                    previous: rev.clone(),
                    current: rev,
                },
            ))
        }
    }

    struct TestBasicRepos {
        persisted_chat: Mutex<Vec<Value>>,
        connections: Mutex<HashMap<String, LlmConnectionDefinition>>,
        chat_states: Mutex<HashMap<(String, String), ChatStateVersion>>,
        fail_tokenizer: AtomicBool,
        fallback_tokenizer: AtomicBool,
    }

    impl Default for TestBasicRepos {
        fn default() -> Self {
            Self {
                persisted_chat: Mutex::new(Vec::new()),
                connections: Mutex::new(HashMap::new()),
                chat_states: Mutex::new(HashMap::new()),
                fail_tokenizer: AtomicBool::new(false),
                fallback_tokenizer: AtomicBool::new(false),
            }
        }
    }

    impl TestBasicRepos {
        fn set_fail_tokenizer(&self, fail: bool) {
            self.fail_tokenizer.store(fail, Ordering::SeqCst);
        }

        fn set_fallback_tokenizer(&self, fallback: bool) {
            self.fallback_tokenizer.store(fallback, Ordering::SeqCst);
        }

        async fn put_chat_state(&self, state: ChatStateVersion) {
            self.chat_states
                .lock()
                .await
                .insert((state.workspace_key.clone(), state.state_id.clone()), state);
        }
    }

    #[async_trait]
    impl ChatStateRepository for TestBasicRepos {
        async fn get_state(
            &self,
            workspace_key: &str,
            state_id: &str,
        ) -> Result<Option<ChatStateVersion>, DomainError> {
            Ok(self
                .chat_states
                .lock()
                .await
                .get(&(workspace_key.to_string(), state_id.to_string()))
                .cloned())
        }
        async fn list_states(
            &self,
            workspace_key: &str,
        ) -> Result<Vec<ChatStateVersion>, DomainError> {
            Ok(self
                .chat_states
                .lock()
                .await
                .values()
                .filter(|s| s.workspace_key == workspace_key)
                .cloned()
                .collect())
        }
        async fn commit_state_and_globals(
            &self,
            _: Option<ChatStateVersion>,
            _: Option<ChatStateBinding>,
            _: Option<GlobalVariablesUpdate>,
        ) -> Result<ChatStateCommitOutcome, DomainError> {
            unimplemented!()
        }
        async fn get_output_side_effect_record(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<OutputSideEffectRecord>, DomainError> {
            Ok(None)
        }
        async fn update_output_side_effect_pending_aux(
            &self,
            _: &str,
            _: &str,
            _: Option<String>,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn commit_output_side_effect_atomic(
            &self,
            _: AtomicOutputSideEffectCommit,
        ) -> Result<AtomicOutputSideEffectOutcome, DomainError> {
            unimplemented!()
        }
        async fn copy_states(
            &self,
            _: &str,
            _: &str,
            _: Option<&std::collections::BTreeSet<String>>,
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn prune_unreachable_states(
            &self,
            _: &str,
            _: &std::collections::BTreeSet<String>,
        ) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
        async fn prune_unreachable_states_for_chat(
            &self,
            _: &AgentChatRef,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
        async fn delete_workspace_states(&self, _: &str) -> Result<usize, DomainError> {
            Ok(0)
        }
    }

    #[async_trait]
    impl CharacterRepository for TestBasicRepos {
        async fn find_by_name(&self, name: &str) -> Result<StoredCharacter, DomainError> {
            Err(DomainError::NotFound(format!("character {name}")))
        }
        async fn find_all(&self) -> Result<Vec<Character>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
        async fn delete(&self, _: &str, _: bool) -> Result<(), DomainError> {
            Ok(())
        }
        async fn write_character_card_json(
            &self,
            _: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn duplicate(&self, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn import_character(
            &self,
            _: &Path,
            _: Option<String>,
        ) -> Result<StoredCharacter, DomainError> {
            unimplemented!()
        }
        async fn replace_character(
            &self,
            _: &Path,
            _: &str,
            _: &str,
        ) -> Result<StoredCharacter, DomainError> {
            unimplemented!()
        }
        async fn read_character_card_json(&self, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn export_character_png_bytes(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
        async fn create_with_avatar(
            &self,
            _: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<CharacterCreateResult, DomainError> {
            unimplemented!()
        }
        async fn get_character_chats(
            &self,
            _: &str,
            _: bool,
        ) -> Result<Vec<CharacterChat>, DomainError> {
            Ok(Vec::new())
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[async_trait]
    impl PresetRepository for TestBasicRepos {
        async fn save_preset(
            &self,
            _: &str,
            _: &PresetType,
            _: JsonDocument,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_preset(&self, _: &str, _: &PresetType) -> Result<(), DomainError> {
            Ok(())
        }
        async fn preset_exists(&self, _: &str, _: &PresetType) -> Result<bool, DomainError> {
            Ok(false)
        }
        async fn get_preset(
            &self,
            _: &str,
            _: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            Ok(None)
        }
        async fn get_default_preset(
            &self,
            _: &str,
            _: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            Ok(None)
        }
    }

    #[async_trait]
    impl LlmConnectionRepository for TestBasicRepos {
        async fn list_connections(&self) -> Result<Vec<LlmConnectionSummary>, DomainError> {
            Ok(self
                .connections
                .lock()
                .await
                .values()
                .map(LlmConnectionDefinition::summary)
                .collect())
        }
        async fn load_connection(
            &self,
            id: &LlmConnectionId,
        ) -> Result<Option<LlmConnectionDefinition>, DomainError> {
            Ok(self.connections.lock().await.get(id.as_str()).cloned())
        }
        async fn save_connection(&self, def: &LlmConnectionDefinition) -> Result<(), DomainError> {
            self.connections
                .lock()
                .await
                .insert(def.id.as_str().to_string(), def.clone());
            Ok(())
        }
        async fn delete_connection(&self, id: &LlmConnectionId) -> Result<(), DomainError> {
            self.connections.lock().await.remove(id.as_str());
            Ok(())
        }
    }

    #[async_trait]
    impl TokenizerRepository for TestBasicRepos {
        async fn ensure_model_ready(&self, _: &str) -> Result<(), DomainError> {
            if self.fail_tokenizer.load(Ordering::SeqCst) {
                return Err(DomainError::InternalError(
                    "simulated tokenizer unavailable".to_string(),
                ));
            }
            Ok(())
        }
        fn encode(&self, _: &str, text: &str) -> Result<Vec<u32>, DomainError> {
            if self.fail_tokenizer.load(Ordering::SeqCst) {
                return Err(DomainError::InternalError(
                    "simulated tokenizer unavailable".to_string(),
                ));
            }
            Ok(vec![1; estimate_tokens_fast(text)])
        }
        fn decode(&self, _: &str, _: &[u32]) -> Result<String, DomainError> {
            Ok(String::new())
        }
        fn estimate_messages(
            &self,
            _: &str,
            requests: &[&[Value]],
        ) -> Result<Estimated<Vec<usize>>, DomainError> {
            if self.fail_tokenizer.load(Ordering::SeqCst) {
                return Err(DomainError::InternalError(
                    "simulated tokenizer unavailable".to_string(),
                ));
            }
            let counts = requests
                .iter()
                .map(|msgs| {
                    msgs.iter()
                        .map(|m| {
                            m.get("content")
                                .and_then(Value::as_str)
                                .map(estimate_tokens_fast)
                                .unwrap_or(0)
                        })
                        .sum()
                })
                .collect();
            Ok(Estimated {
                value: counts,
                fallback: self.fallback_tokenizer.load(Ordering::SeqCst),
            })
        }
        fn estimate_text(&self, _: &str, text: &str) -> Result<Estimated<usize>, DomainError> {
            if self.fail_tokenizer.load(Ordering::SeqCst) {
                return Err(DomainError::InternalError(
                    "simulated tokenizer unavailable".to_string(),
                ));
            }
            Ok(Estimated {
                value: estimate_tokens_fast(text),
                fallback: self.fallback_tokenizer.load(Ordering::SeqCst),
            })
        }
        fn estimate_text_prefixes(
            &self,
            _: &str,
            base: &str,
            suffixes: &[String],
            _: Option<usize>,
        ) -> Result<Estimated<Vec<usize>>, DomainError> {
            let base_tok = estimate_tokens_fast(base);
            let out = suffixes
                .iter()
                .map(|s| base_tok + estimate_tokens_fast(s))
                .collect();
            Ok(Estimated {
                value: out,
                fallback: self.fallback_tokenizer.load(Ordering::SeqCst),
            })
        }
    }

    #[async_trait]
    impl ChatRepository for TestBasicRepos {
        async fn save(&self, _: &Chat) -> Result<(), DomainError> {
            Ok(())
        }
        async fn get_chat(&self, _: &str, _: &str) -> Result<Chat, DomainError> {
            unimplemented!()
        }
        async fn delete_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rename_chat(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn add_message(&self, _: &str, _: &str, _: ChatMessage) -> Result<Chat, DomainError> {
            unimplemented!()
        }
        async fn search_chats(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_recent_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
            _: usize,
            _: &[PinnedCharacterChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(Vec::new())
        }
        async fn backup_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn backup_chat_automatic(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_chat_backup_catalog(
            &self,
        ) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
            Ok(Vec::new())
        }
        async fn open_chat_backup_download(
            &self,
            _: &str,
        ) -> Result<Box<dyn ByteReader>, DomainError> {
            unimplemented!()
        }
        async fn restore_character_chat_backup(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn delete_chat_backup(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn get_chat_payload(&self, _: &str, _: &str) -> Result<Vec<Value>, DomainError> {
            Ok(self.persisted_chat.lock().await.clone())
        }
        async fn get_chat_payload_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
        async fn get_chat_payload_tail_lines(
            &self,
            _: &str,
            _: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            let guard = self.persisted_chat.lock().await;
            if guard.is_empty() {
                return Err(DomainError::NotFound("chat not found".to_string()));
            }
            let header = serde_json::to_string(&guard[0]).unwrap_or_default();
            let lines: Vec<String> = guard[1..]
                .iter()
                .map(|v| serde_json::to_string(v).unwrap_or_default())
                .collect();
            let size = lines.len() as u64;
            Ok(ChatPayloadTail {
                header,
                lines,
                cursor: ChatPayloadCursor {
                    offset: 0,
                    size,
                    modified_millis: 0,
                },
                has_more_before: false,
            })
        }
        async fn get_chat_payload_before_lines(
            &self,
            _: &str,
            _: &str,
            _: ChatPayloadCursor,
            _: usize,
        ) -> Result<ChatPayloadChunk, DomainError> {
            unimplemented!()
        }
        async fn import_chat_payload(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Path,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_summary(
            &self,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<ChatSearchResult, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_metadata(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_integrity(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<String>, DomainError> {
            Ok(None)
        }
        async fn list_character_chat_identities(
            &self,
            _: &str,
        ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
            Ok(Vec::new())
        }
        async fn has_character_chat_with_integrity(
            &self,
            _: &str,
            _: &str,
        ) -> Result<bool, DomainError> {
            Ok(false)
        }
        async fn get_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
            unimplemented!()
        }
        async fn set_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn update_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename_character_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn list_character_chat_store_keys(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
        async fn find_last_character_chat_message(
            &self,
            _: &str,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            Ok(None)
        }
        async fn read_character_chat_messages(
            &self,
            _: &str,
            _: &str,
            _: &[usize],
        ) -> Result<ChatMessagesReadResult, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_raw_message(
            &self,
            _: &str,
            _: &str,
            _: usize,
        ) -> Result<Option<Value>, DomainError> {
            Ok(None)
        }
        async fn search_character_chat_messages(
            &self,
            _: &str,
            _: &str,
            _: ChatMessageSearchQuery,
        ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
            Ok(Vec::new())
        }
    }

    /// Minimal EJS evaluator wired to real `PromptTemplateHost` (`get_var` / `set_var` / `subst`)
    /// so `TemplateSession`'s real variable scopes and transactional `checkpoint`/`rollback`
    /// execute end-to-end inside `tt-application` unit tests.
    struct TestEjsEvaluator;

    #[async_trait]
    impl PromptTemplateEvaluator for TestEjsEvaluator {
        fn has_template_syntax(&self, text: &str) -> bool {
            text.contains("<%")
        }

        async fn evaluate(
            &self,
            request: PromptTemplateEvalRequest,
            host: Arc<dyn PromptTemplateHost>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<PromptTemplateEvalOutput, DomainError> {
            let tpl = request.template.as_str();
            let mut rendered = String::new();
            let mut rest = tpl;
            let mut accessed_volatile = false;

            while let Some(open) = rest.find("<%") {
                rendered.push_str(&rest[..open]);
                let after_open = &rest[open + 2..];
                let Some(close) = after_open.find("%>") else {
                    rendered.push_str(&rest[open..]);
                    rest = "";
                    break;
                };
                let script = after_open[..close].trim();
                rest = &after_open[close + 2..];

                if let Some(body) = script.strip_prefix("setvar(") {
                    if let Some(inner) = body.strip_suffix(");").or_else(|| body.strip_suffix(')'))
                        && let Some((k_raw, v_raw)) = inner.split_once(',')
                    {
                        let key = k_raw.trim().trim_matches('\'').trim_matches('"');
                        let val_str = v_raw.trim();
                        let val = if let Some(inner_num) = val_str.strip_prefix("Number(")
                            && let Some((num_expr, tail)) = inner_num.rsplit_once(')')
                        {
                            let (var_expr, default_val) = num_expr
                                .split_once("||")
                                .map(|(lhs, rhs)| {
                                    (lhs.trim(), rhs.trim().parse::<i64>().unwrap_or(0))
                                })
                                .unwrap_or((num_expr.trim(), 0));
                            let read_key = var_expr
                                .strip_prefix("getvar(")
                                .and_then(|s| s.strip_suffix(')'))
                                .map(|s| s.trim().trim_matches('\'').trim_matches('"'))
                                .unwrap_or("");
                            let current = match host.get_var(None, read_key)? {
                                Some(Value::Number(n)) => n.as_i64().unwrap_or(default_val),
                                Some(Value::String(s)) => {
                                    s.trim().parse::<i64>().unwrap_or(default_val)
                                }
                                _ => default_val,
                            };
                            let delta = tail
                                .trim()
                                .strip_prefix('+')
                                .and_then(|s| s.trim().parse::<i64>().ok())
                                .unwrap_or(0);
                            Value::Number((current + delta).into())
                        } else if let Ok(n) = val_str.parse::<i64>() {
                            Value::Number(n.into())
                        } else {
                            match val_str {
                                "true" => Value::Bool(true),
                                "false" => Value::Bool(false),
                                _ => Value::String(
                                    val_str.trim_matches('\'').trim_matches('"').to_string(),
                                ),
                            }
                        };
                        host.set_var(None, key, val, Some(&request.source_label))?;
                        accessed_volatile = true;
                    }
                } else if script.starts_with("if (getvar(") && script.ends_with('{') {
                    let key = script
                        .split("getvar(")
                        .nth(1)
                        .and_then(|s| s.split(')').next())
                        .map(|s| s.trim().trim_matches('\'').trim_matches('"'))
                        .unwrap_or("");
                    accessed_volatile = true;
                    let truthy = match host.get_var(None, key)? {
                        Some(Value::Bool(b)) => b,
                        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) != 0.0,
                        Some(Value::String(s)) => !s.is_empty() && s != "false" && s != "0",
                        Some(Value::Null) | None => false,
                        Some(_) => true,
                    };

                    if let Some(else_pos) = rest.find("<% } else { %>") {
                        let then_branch = &rest[..else_pos];
                        let after_else = &rest[else_pos + "<% } else { %>".len()..];
                        if let Some(end_pos) = after_else.find("<% } %>") {
                            let else_branch = &after_else[..end_pos];
                            rest = &after_else[end_pos + "<% } %>".len()..];
                            rendered.push_str(if truthy { then_branch } else { else_branch });
                        }
                    } else if let Some(end_pos) = rest.find("<% } %>") {
                        let then_branch = &rest[..end_pos];
                        rest = &rest[end_pos + "<% } %>".len()..];
                        if truthy {
                            rendered.push_str(then_branch);
                        }
                    }
                }
            }
            rendered.push_str(rest);

            // Match `QuickJsPromptTemplateEvaluator`: return EJS output directly so
            // `TemplateSession::evaluate_segment_in_book_tracked` performs the single
            // authoritative `MacroEngine` expansion pass.
            Ok(PromptTemplateEvalOutput {
                rendered,
                duration_ms: 1,
                injects: Vec::new(),
                accessed_volatile_js: accessed_volatile,
            })
        }
    }

    struct MockReconstructorLlmClient {
        calls: AtomicUsize,
        response_json: String,
        delay: Option<Duration>,
        fail_error: Option<String>,
    }

    impl MockReconstructorLlmClient {
        fn new(response_json: impl Into<String>) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                response_json: response_json.into(),
                delay: None,
                fail_error: None,
            }
        }

        fn new_delayed_ok(response_json: impl Into<String>, delay: Duration) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                response_json: response_json.into(),
                delay: Some(delay),
                fail_error: None,
            }
        }

        fn new_delayed_err(error_msg: impl Into<String>, delay: Duration) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                response_json: String::new(),
                delay: Some(delay),
                fail_error: Some(error_msg.into()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl WorldCompilerLlmClient for MockReconstructorLlmClient {
        async fn complete(
            &self,
            _req: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            if let Some(ref err_msg) = self.fail_error {
                return Err(ApplicationError::Transient(err_msg.clone()));
            }
            Ok(CompilerLlmResponse {
                text: self.response_json.clone(),
                prompt_tokens: 42,
                completion_tokens: 18,
            })
        }
    }

    struct NoopPromptCacheRepo;

    #[async_trait]
    impl PromptCacheRepository for NoopPromptCacheRepo {
        async fn load_prompt_digests(
            &self,
            _: PromptCacheKey,
        ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
            Ok(None)
        }
        async fn save_prompt_digests(
            &self,
            _: PromptCacheKey,
            _: PromptDigestSnapshot,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct PassThroughWireCodec;

    impl ChatCompletionWireCodec for PassThroughWireCodec {
        fn encode_request(
            &self,
            request: ChatCompletionWirePayloadRequest,
        ) -> Result<EncodedWirePayload, DomainError> {
            Ok(EncodedWirePayload {
                endpoint_path: "/chat/completions".to_string(),
                body: Value::Object(request.payload),
            })
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedChatCompletionCall {
        source: ChatCompletionSource,
        base_url: String,
        api_key: String,
        additional_headers: HashMap<String, String>,
        payload: Value,
    }

    #[derive(Default)]
    struct RecordingChatCompletionRepo {
        calls: Mutex<Vec<RecordedChatCompletionCall>>,
    }

    #[async_trait]
    impl ChatCompletionRepository for RecordingChatCompletionRepo {
        async fn list_models(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
        ) -> Result<Value, DomainError> {
            Ok(json!({ "data": [] }))
        }

        async fn generate(
            &self,
            source: ChatCompletionSource,
            config: &ChatCompletionApiConfig,
            _endpoint_path: &str,
            payload: &Value,
        ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
            self.calls.lock().await.push(RecordedChatCompletionCall {
                source,
                base_url: config.base_url.clone(),
                api_key: config.api_key.clone(),
                additional_headers: config.additional_headers.clone(),
                payload: payload.clone(),
            });

            Ok(ChatCompletionRepositoryGenerateResponse::new(
                json!({
                    "choices": [{
                        "finish_reason": "stop",
                        "message": {
                            "role": "assistant",
                            "content": "{\"rejected_false_positives\":[],\"selected_world_facts\":[],\"selected_characters\":[],\"selected_skills\":[],\"selected_references\":[],\"need_verbatim_spans\":[],\"synthesized_craft_and_rules\":null}"
                        }
                    }],
                    "usage": {
                        "prompt_tokens": 16,
                        "completion_tokens": 12
                    }
                }),
                ChatCompletionNormalizationReport::default(),
            ))
        }

        async fn generate_stream(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
            _: &str,
            _: &Value,
            _: GenerationStreamSender,
            _: GenerationCancelReceiver,
        ) -> Result<(), DomainError> {
            unreachable!()
        }

        async fn generate_with_deltas(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
            _: &str,
            _: &Value,
            _: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
        ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
            unreachable!()
        }

        async fn close_provider_session(&self, _: &str) {}

        fn describe_request<'a>(
            &self,
            _: ChatCompletionSource,
            config: &ChatCompletionApiConfig,
            endpoint_path: &str,
            payload: &'a Value,
            _: GenerationCall,
        ) -> Result<WireRequest<'a>, DomainError> {
            Ok(WireRequest {
                http: RequestDescriptionDto {
                    transport: RequestTransportDto::Http,
                    method: "POST".to_string(),
                    url: format!("{}{endpoint_path}", config.base_url),
                    headers: Vec::new(),
                },
                body: Cow::Borrowed(payload),
            })
        }
    }

    struct TestCompilerHarness {
        compiler: ContextCompilerService,
        world_compiler: Arc<WorldCompilerService>,
        wi_repo: Arc<TestWorldInfoRepo>,
        compiler_repo: Arc<TestWorldCompilerRepo>,
        settings_repo: Arc<TestSettingsRepo>,
        prompt_template_service: Arc<PromptTemplateService>,
        basic_repos: Arc<TestBasicRepos>,
    }

    fn build_test_harness(
        settings_json: Value,
        llm_client: Option<Arc<dyn WorldCompilerLlmClient>>,
    ) -> TestCompilerHarness {
        build_test_harness_with_chat_completion(settings_json, llm_client, None)
    }

    fn build_test_harness_with_chat_completion(
        settings_json: Value,
        llm_client: Option<Arc<dyn WorldCompilerLlmClient>>,
        chat_completion_override: Option<(
            Arc<RecordingChatCompletionRepo>,
            Arc<dyn SecretRepository>,
        )>,
    ) -> TestCompilerHarness {
        let noop = Arc::new(NoopDeps);
        let wi_repo = Arc::new(TestWorldInfoRepo::default());
        let compiler_repo = Arc::new(TestWorldCompilerRepo::default());
        let settings_repo = Arc::new(TestSettingsRepo::new(settings_json));
        let basic_repos = Arc::new(TestBasicRepos::default());

        let embedding_service = Arc::new(EmbeddingService::new(
            noop.clone(),
            noop.clone(),
            noop.clone(),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
                .expect("ignored ios policy"),
        ));
        let tokenization_service = Arc::new(TokenizationService::new(basic_repos.clone()));
        let world_info_engine = Arc::new(WorldInfoEngineService::new(
            wi_repo.clone(),
            noop.clone(),
            embedding_service,
            tokenization_service.clone(),
        ));
        let world_compiler = Arc::new(WorldCompilerService::new(
            wi_repo.clone(),
            compiler_repo.clone(),
        ));
        let chat_state_service = Arc::new(ChatStateService::new(
            basic_repos.clone(),
            settings_repo.clone(),
        ));
        let regex_service = Arc::new(RegexService::new(
            settings_repo.clone(),
            basic_repos.clone(),
            basic_repos.clone(),
        ));
        let prompt_template_service = Arc::new(
            PromptTemplateService::new(
                Arc::new(TestEjsEvaluator),
                chat_state_service.clone(),
                wi_repo.clone(),
                basic_repos.clone(),
                basic_repos.clone(),
                noop.clone(),
            )
            .with_context_repositories(basic_repos.clone(), settings_repo.clone()),
        );
        let llm_connection_service = Arc::new(LlmConnectionService::new(
            basic_repos.clone(),
            settings_repo.clone(),
        ));

        let mut compiler = ContextCompilerService::new(
            world_info_engine,
            chat_state_service,
            prompt_template_service.clone(),
            regex_service,
            basic_repos.clone(),
            basic_repos.clone(),
            noop,
            basic_repos.clone(),
            settings_repo.clone(),
            tokenization_service,
            llm_connection_service,
        )
        .with_world_compiler(world_compiler.clone());
        if let Some((chat_repo, secret_repo)) = chat_completion_override {
            let chat_service = Arc::new(ChatCompletionService::new(
                chat_repo,
                Arc::new(PassThroughWireCodec),
                secret_repo,
                settings_repo.clone(),
                Arc::new(NoopPromptCacheRepo),
                Arc::new(GenerationRuntime::new(None, false)),
                resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
                    .expect("ignored ios policy"),
            ));
            compiler = compiler.with_world_compiler_chat_completion(chat_service);
        }
        if let Some(client) = llm_client {
            compiler = compiler.with_world_compiler_llm_client(client);
        }

        TestCompilerHarness {
            compiler,
            world_compiler,
            wi_repo,
            compiler_repo,
            settings_repo,
            prompt_template_service,
            basic_repos,
        }
    }

    fn simple_preset(main_content: &str) -> Value {
        json!({
            "prompts": [
                {
                    "identifier": "main",
                    "name": "Main System",
                    "role": "system",
                    "content": main_content,
                    "enabled": true
                },
                { "identifier": "chatHistory", "marker": true, "enabled": true }
            ],
            "prompt_order": [{
                "character_id": 100001,
                "order": [
                    { "identifier": "main", "enabled": true },
                    { "identifier": "chatHistory", "enabled": true }
                ]
            }]
        })
    }

    fn join_segment_texts(compiled: &CompiledContext, range: std::ops::Range<usize>) -> String {
        compiled.messages[range]
            .iter()
            .flat_map(|m| {
                m.parts.iter().filter_map(|p| match p {
                    AgentModelContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn make_entry(
        book: &str,
        uid: i64,
        comment: &str,
        keys: &[&str],
        content: &str,
        constant: bool,
    ) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, uid);
        entry.comment = comment.to_string();
        entry.keys = keys.iter().map(|s| (*s).to_string()).collect();
        entry.content = content.to_string();
        entry.constant = constant;
        refresh_entry_derived_fields(&mut entry, false);
        entry
    }

    #[tokio::test]
    async fn compiler_local_expands_user_macro_cuts_blue_light_bloat_and_updates_trace() {
        let harness = build_test_harness(json!({}), None);
        let book = "KingdomLore";
        let bloat_topics = [
            "北方盐税法案与历年仓禀审计年表",
            "南港石砌防波堤与潮汐闸门维护手册",
            "旧历法闰月换算与天文台祭司薪俸表",
            "行会丝绸关税等级与马车过桥费细则",
            "铁矿脉品位测定与冶炉鼓风规范",
            "运河船闸编号与冬季破冰调度章程",
            "小麦休耕轮作制度与田亩丈量通则",
            "驿道马匹换乘配额与邮差铃铛规制",
        ];
        let mut entries: Vec<WorldEntry> = bloat_topics
            .iter()
            .enumerate()
            .map(|(i, title)| {
                let filler = format!(
                    "{title}：本条为纯背景百科档案第{}卷，详细记录王国财务官与工程司在过去三百年间的行政沿革、账目格式、度量衡换算、仓储盘点周期、各地分署印鉴样式与地方税吏轮岗名录，属于常规背景参考条目，不涉及当前行动目标。",
                    i + 1
                )
                .repeat(4);
                make_entry(book, (i + 1) as i64, title, &[], &filler, true)
            })
            .collect();
        entries.push(make_entry(
            book,
            99,
            "银月塔顶星象仪",
            &["银月塔"],
            "{{user}}抵达银月塔顶时，星象仪核心只回应{{user}}的誓言并投影出秘密航道。",
            false,
        ));
        harness.wi_repo.put_book(book, entries).await;

        let inline_msgs = vec![
            json!({ "is_user": false, "mes": "星港夜色沉沉，海风吹过灯塔。" }),
            json!({ "is_user": true, "mes": "我想登上银月塔调查塔顶的秘密。" }),
        ];

        let base_input = |mode: WorldInfoCompilerMode| CompileChatContextInput {
            inline_preset: Some(simple_preset("你是故事旁白。")),
            inline_messages: Some(inline_msgs.clone()),
            user_name: Some("汐月".to_string()),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            max_context: Some(16_384),
            max_response_tokens: Some(1_024),
            world_info_hard_token_cap: Some(4_096),
            world_info_compiler_mode: Some(mode),
            ..Default::default()
        };

        let legacy = harness
            .compiler
            .compile_chat_context(base_input(WorldInfoCompilerMode::Legacy))
            .await
            .expect("legacy compile succeeds");
        let compiled = harness
            .compiler
            .compile_chat_context(base_input(WorldInfoCompilerMode::CompilerLocal))
            .await
            .expect("compiler_local compile succeeds");

        let static_text = join_segment_texts(&compiled, 0..compiled.static_prefix_end_index);
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );

        assert!(
            tail_text.contains("<scene_brief>") && tail_text.contains("</scene_brief>"),
            "expected <scene_brief> in EphemeralTail, got: {tail_text}"
        );
        assert!(
            tail_text.contains("汐月") && tail_text.contains("星象仪"),
            "expected {{{{user}}}} expanded to 汐月 and matched lore in brief: {tail_text}"
        );
        assert!(
            !tail_text.contains("{{user}}"),
            "raw {{{{user}}}} macro must not remain in rendered brief: {tail_text}"
        );
        assert!(
            !static_text.contains("北方盐税法案"),
            "CompilerLocal must not dump blue-light bloat into StaticPrefix"
        );
        assert!(
            compiled.provenance.static_prefix_tokens < legacy.provenance.static_prefix_tokens,
            "CompilerLocal StaticPrefix ({}) should cut Legacy blue-light bloat ({})",
            compiled.provenance.static_prefix_tokens,
            legacy.provenance.static_prefix_tokens
        );
        assert!(
            compiled.provenance.total_tokens < legacy.provenance.total_tokens,
            "CompilerLocal total tokens ({}) should be strictly smaller than Legacy ({})",
            compiled.provenance.total_tokens,
            legacy.provenance.total_tokens
        );
        assert!(
            compiled.provenance.pieces.iter().any(|p| {
                p.identifier == "world_compiler:scene_brief"
                    && p.segment == ProvenanceSegmentKind::EphemeralTail
                    && p.source_kind == ProvenanceSourceKind::WorldinfoL2
                    && p.tokens > 0
            }),
            "expected world_compiler:scene_brief provenance piece: {:?}",
            compiled.provenance.pieces
        );
        let trace = compiled
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        assert!(trace.used_tokens > 0);
        assert!(
            trace
                .diagnostics
                .iter()
                .any(|d| d.starts_with("world_compiler:")),
            "expected world_compiler diagnostic in trace: {:?}",
            trace.diagnostics
        );
        assert!(
            trace.entries.iter().any(|e| e.tier == "world_compiler"),
            "expected world_compiler entry in trace: {:?}",
            trace.entries
        );
    }

    #[tokio::test]
    async fn compiler_local_evaluates_dynamic_ejs_branches_and_rolls_back_empty_branch() {
        let harness = build_test_harness(json!({}), None);
        let book = "SilverDoorBook";
        let door_entry = make_entry(
            book,
            10,
            "银门机关状态",
            &["银门"],
            "<% if (getvar('door_open')) { %>银门已开启，可以通过。<% } else { %>银门紧闭，禁止通过。<% } %>",
            false,
        );
        let rollback_entry = make_entry(
            book,
            11,
            "银门暗槽检测",
            &["银门"],
            "<% setvar('leaked_side_effect', 'bad'); %><% if (getvar('secret_key')) { %>暗槽解锁。<% } %>",
            false,
        );
        harness
            .wi_repo
            .put_book(book, vec![door_entry, rollback_entry])
            .await;

        let compile_with_door = |door_open: bool| CompileChatContextInput {
            inline_preset: Some(simple_preset(&format!(
                "你是旁白。<% setvar('door_open', {door_open}); %>"
            ))),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "我走近银门检查门锁。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        let open_res = harness
            .compiler
            .compile_chat_context(compile_with_door(true))
            .await
            .expect("door_open=true compile");
        let open_tail = join_segment_texts(
            &open_res,
            open_res.history_end_index..open_res.messages.len(),
        );
        assert!(
            open_tail.contains("银门已开启，可以通过。"),
            "door_open=true should inject open branch: {open_tail}"
        );
        assert!(
            !open_tail.contains("银门紧闭"),
            "door_open=true must NEVER leak closed branch: {open_tail}"
        );
        assert!(
            !open_res.next_variables.contains_key("leaked_side_effect"),
            "empty dynamic EJS branch must rollback variable mutations: {:?}",
            open_res.next_variables
        );

        let closed_res = harness
            .compiler
            .compile_chat_context(compile_with_door(false))
            .await
            .expect("door_open=false compile");
        let closed_tail = join_segment_texts(
            &closed_res,
            closed_res.history_end_index..closed_res.messages.len(),
        );
        assert!(
            closed_tail.contains("银门紧闭，禁止通过。"),
            "door_open=false should inject closed branch: {closed_tail}"
        );
        assert!(
            !closed_tail.contains("银门已开启"),
            "door_open=false must NEVER leak open branch: {closed_tail}"
        );
    }

    #[tokio::test]
    async fn compiler_local_enforces_selective_secondary_keys_and_regex_keys() {
        let harness = build_test_harness(json!({}), None);
        let book = "DungeonMechanics";

        let mut lockpick = make_entry(
            book,
            20,
            "开锁术暗门秘诀",
            &["开锁术"],
            "开锁术高阶技法：仅受训者可用秘银细针拨动第三弹子。",
            false,
        );
        lockpick.selective = true;
        lockpick.secondary_keys = vec!["盗贼".to_string()];
        lockpick.selective_logic = SelectiveLogic::AndAny;
        refresh_entry_derived_fields(&mut lockpick, false);

        let regex_door = make_entry(
            book,
            21,
            "三重封印之门",
            &["/第[一二三]道门/"],
            "三重封印由星银符文驱动，穿行其间会直抵观测者密室。",
            false,
        );
        harness
            .wi_repo
            .put_book(book, vec![lockpick, regex_door])
            .await;

        let compile_msg = |user_text: &str| CompileChatContextInput {
            inline_preset: Some(simple_preset("你是地下城主持人。")),
            inline_messages: Some(vec![json!({ "is_user": true, "mes": user_text })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        let missing_secondary = harness
            .compiler
            .compile_chat_context(compile_msg("我尝试使用开锁术打开宝箱。"))
            .await
            .expect("compile without secondary key");
        let missing_tail = join_segment_texts(
            &missing_secondary,
            missing_secondary.history_end_index..missing_secondary.messages.len(),
        );
        assert!(
            !missing_tail.contains("第三弹子"),
            "selective AndAny entry must be blocked when secondary key 盗贼 is missing: {missing_tail}"
        );

        let with_secondary = harness
            .compiler
            .compile_chat_context(compile_msg("作为经验丰富的盗贼，我施展开锁术撬开宝箱。"))
            .await
            .expect("compile with secondary key");
        let with_tail = join_segment_texts(
            &with_secondary,
            with_secondary.history_end_index..with_secondary.messages.len(),
        );
        assert!(
            with_tail.contains("第三弹子"),
            "selective AndAny entry must be admitted when both 开锁术 and 盗贼 are present: {with_tail}"
        );

        let regex_hit = harness
            .compiler
            .compile_chat_context(compile_msg("我推开了第二道门。"))
            .await
            .expect("compile with regex key hit");
        let regex_tail = join_segment_texts(
            &regex_hit,
            regex_hit.history_end_index..regex_hit.messages.len(),
        );
        assert!(
            regex_tail.contains("观测者密室"),
            "regex key /第[一二三]道门/ must match 第二道门: {regex_tail}"
        );

        let regex_miss = harness
            .compiler
            .compile_chat_context(compile_msg("我推开了第四道门。"))
            .await
            .expect("compile with regex key miss");
        let miss_tail = join_segment_texts(
            &regex_miss,
            regex_miss.history_end_index..regex_miss.messages.len(),
        );
        assert!(
            !miss_tail.contains("观测者密室"),
            "regex key /第[一二三]道门/ must not match 第四道门: {miss_tail}"
        );
    }

    #[tokio::test]
    async fn compiler_local_caps_scene_brief_within_tight_remaining_context_budget() {
        let harness = build_test_harness(json!({}), None);
        let book = "DenseArchive";
        let entries: Vec<WorldEntry> = (1..=6)
            .map(|idx| {
                let body = format!(
                    "星港密档第{idx}号：详细记载浮空灯塔阵列的灵能晶体参数、维护班次、应急熔断规程以及星港护卫舰队的巡航航线与补给坐标。"
                )
                .repeat(4);
                make_entry(book, idx, &format!("星港密档{idx}"), &["星港"], &body, false)
            })
            .collect();
        harness.wi_repo.put_book(book, entries).await;

        let make_req = |max_context: usize, max_response: usize| CompileChatContextInput {
            inline_preset: Some(simple_preset("你是星港记录官。")),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "把星港的所有灯塔和护卫舰队资料都告诉我。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            max_context: Some(max_context),
            max_response_tokens: Some(max_response),
            world_info_budget_pct: Some(1.0),
            world_info_hard_token_cap: Some(0),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        let wide = harness
            .compiler
            .compile_chat_context(make_req(8_192, 512))
            .await
            .expect("wide compile");
        let wide_brief_tokens = wide
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .map(|p| p.tokens)
            .unwrap_or(0);
        assert!(
            wide_brief_tokens > 120,
            "baseline wide brief should exceed 120 tokens so tight cap is meaningful, got {wide_brief_tokens}"
        );

        let fixed_used = wide.provenance.static_prefix_tokens + wide.provenance.history_tokens;
        let response_reserve = 80usize;
        let remaining_budget = 100usize;
        let tight_max_context = fixed_used + response_reserve + remaining_budget;

        let tight = harness
            .compiler
            .compile_chat_context(make_req(tight_max_context, response_reserve))
            .await
            .expect("tight compile");
        let tight_trace = tight
            .provenance
            .world_info_trace
            .as_ref()
            .expect("tight world_info_trace");
        assert!(
            tight_trace.effective_token_budget <= remaining_budget,
            "effective_token_budget ({}) must stay <= remaining_budget ({remaining_budget})",
            tight_trace.effective_token_budget
        );
        let tight_brief_tokens = tight
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .map(|p| p.tokens)
            .unwrap_or(0);
        assert!(
            tight_brief_tokens <= remaining_budget,
            "rendered <scene_brief> ({tight_brief_tokens} tok) must stay <= remaining_budget ({remaining_budget})"
        );
        assert!(
            tight_brief_tokens < wide_brief_tokens,
            "tight brief ({tight_brief_tokens}) should shrink vs wide brief ({wide_brief_tokens})"
        );
    }

    #[tokio::test]
    async fn compiler_local_preserves_position_7_named_outlet_in_static_prefix() {
        let harness = build_test_harness(json!({}), None);
        let book = "HudAndWorld";

        let mut hud_outlet = make_entry(
            book,
            1,
            "HUD Outlet",
            &[],
            "[HUD] 玩家={{user}} | 状态=正常",
            true,
        );
        hud_outlet.position = 7;
        hud_outlet.outlet_name = "hud".to_string();
        refresh_entry_derived_fields(&mut hud_outlet, false);

        let tower_entry = make_entry(
            book,
            2,
            "浮空灯塔",
            &["灯塔"],
            "星港外围矗立着三座晶能浮空灯塔。",
            false,
        );
        harness
            .wi_repo
            .put_book(book, vec![hud_outlet, tower_entry])
            .await;

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("系统头。面板：{{outlet::hud}}")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "观察远处的灯塔。"
                })]),
                user_name: Some("汐月".to_string()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("compile with position==7 outlet");

        let static_text = join_segment_texts(&compiled, 0..compiled.static_prefix_end_index);
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );

        assert!(
            static_text.contains("[HUD] 玩家=汐月 | 状态=正常"),
            "position==7 outlet must render in StaticPrefix: {static_text}"
        );
        assert!(
            !static_text.contains("{{outlet::hud}}"),
            "outlet macro placeholder must be resolved in StaticPrefix: {static_text}"
        );
        assert_eq!(
            compiled.world_info.outlets.get("hud").map(String::as_str),
            Some("[HUD] 玩家=汐月 | 状态=正常")
        );
        assert!(
            tail_text.contains("晶能浮空灯塔"),
            "non-outlet lore should still plan into <scene_brief>: {tail_text}"
        );
        assert!(
            !tail_text.contains("[HUD]"),
            "named position==7 outlet must not duplicate into <scene_brief>: {tail_text}"
        );
    }

    #[tokio::test]
    async fn compiler_llm_skips_llm_in_preview_calls_llm_in_commit_and_tracks_sticky_state() {
        let mock_llm = Arc::new(MockReconstructorLlmClient::new(
            json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
        ));
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_llm"
                }
            }),
            Some(mock_llm.clone()),
        );
        // Disable adaptive zero-call sufficiency skip so this single-entry test deterministically
        // verifies preview (0 LLM calls) vs non-preview commit (1 LLM call).
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    adaptive_retrieval_agent_enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("disable adaptive skip for preview/commit LLM call test");

        let book = "StickyBook";
        let mut sticky_entry = make_entry(
            book,
            7,
            "星辰契约",
            &["星辰契约"],
            "星辰契约生效期间，契约者能在暗夜中听见潮汐低语。",
            false,
        );
        sticky_entry.sticky = Some(3);
        refresh_entry_derived_fields(&mut sticky_entry, false);
        harness.wi_repo.put_book(book, vec![sticky_entry]).await;

        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-sticky-1" } }),
            json!({ "is_user": true, "mes": "我立下了星辰契约。" }),
        ];

        // 1. Read-only preview MUST NOT invoke the LLM reconstructor.
        let preview_res = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat1.jsonl".to_string(),
                }),
                stable_chat_id: "chat-sticky-1".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: true,
                ..Default::default()
            })
            .await
            .expect("preview compile");
        assert_eq!(
            mock_llm.call_count(),
            0,
            "read_only_preview must never call WorldCompilerLlmClient"
        );
        assert_eq!(
            preview_res
                .world_info
                .next_timed_state
                .sticky
                .get("StickyBook#7")
                .copied(),
            Some(3),
            "expected sticky_remaining == 3 in next_timed_state: {:?}",
            preview_res.world_info.next_timed_state
        );

        // 2. Non-preview commit compile SHOULD invoke the LLM reconstructor once.
        let _commit_res = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat1.jsonl".to_string(),
                }),
                stable_chat_id: "chat-sticky-1".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await
            .expect("commit compile");
        assert_eq!(
            mock_llm.call_count(),
            1,
            "CompilerLlm non-preview compile must invoke WorldCompilerLlmClient"
        );
    }

    #[tokio::test]
    async fn p1_01_explicit_connection_ref_isolates_routing_from_global_provider_b_and_falls_back_locally_when_routing_missing()
     {
        let global_provider_b_settings = json!({
            "world_info_settings": {
                "world_info_compiler_mode": "compiler_llm"
            },
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_url": "https://global-provider-b.example/v1",
                "custom_api_format": "claude_messages",
                "reverse_proxy": "https://global-proxy-b.example",
                "custom_model_id": "global-model-b",
                "siliconflow_endpoint": "cn",
                "workers_ai_account_id": "global-cf-account-b"
            }
        });
        let chat_repo = Arc::new(RecordingChatCompletionRepo::default());
        let secret_repo: Arc<dyn SecretRepository> =
            Arc::new(TestSecretRepository::with_entries(&[
                (SecretKeys::CUSTOM, Some("secret-conn-a"), "sk-conn-a"),
                (SecretKeys::CUSTOM, None, "sk-global-b"),
            ]));
        let harness = build_test_harness_with_chat_completion(
            global_provider_b_settings,
            None,
            Some((chat_repo.clone(), secret_repo)),
        );
        // Disable adaptive zero-call sufficiency skip so this 1-entry routing isolation test
        // deterministically dispatches 1 reconstructor request through Connection A.
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    adaptive_retrieval_agent_enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("disable adaptive skip for connection isolation test");

        let conn_a = LlmConnectionDefinition {
            schema_version: LLM_CONNECTION_SCHEMA_VERSION,
            kind: LLM_CONNECTION_KIND.to_string(),
            id: LlmConnectionId::parse("conn-a").expect("valid conn id"),
            display_name: "Isolated Connection A".to_string(),
            description: None,
            provider: LlmConnectionProvider {
                chat_completion_source: "custom".to_string(),
                custom_api_format: Some("openai_responses".to_string()),
            },
            endpoint: LlmConnectionEndpoint {
                base_url: Some("https://conn-a.private.example/v1".to_string()),
                source_specific: BTreeMap::new(),
            },
            auth: LlmConnectionAuth {
                secret_ref: Some(LlmConnectionSecretRef {
                    key: SecretKeys::CUSTOM.to_string(),
                    id: "secret-conn-a".to_string(),
                    label_snapshot: Some("Conn A Secret".to_string()),
                }),
            },
            routing: LlmConnectionRouting {
                reverse_proxy: None,
            },
            adapter_hints: LlmConnectionAdapterHints {
                prompt_post_processing: Some("merge".to_string()),
                custom_include_headers: Some("{\"X-Conn\":\"A\"}".to_string()),
                custom_include_body: Some("{\"tenant\":\"conn-a\"}".to_string()),
                custom_exclude_body: Some("[\"frequency_penalty\"]".to_string()),
                claude_prompt_caching: None,
                openai_responses_mode: Some("websocket".to_string()),
            },
            capabilities: LlmConnectionCapabilities::default(),
        };
        harness
            .basic_repos
            .save_connection(&conn_a)
            .await
            .expect("save connection A");

        let book = "ConnectionIsolationBook";
        harness
            .wi_repo
            .put_book(
                book,
                vec![make_entry(
                    book,
                    1,
                    "星港关税司",
                    &["星港"],
                    "星港关税司每逢朔望夜核验商船星图印信。",
                    false,
                )],
            )
            .await;

        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-p1-01" } }),
            json!({ "is_user": true, "mes": "我去星港关税司核验通行证。" }),
        ];

        // 1A: Explicit `connection_ref = "conn-a"` must route strictly through Connection A with
        // ZERO global Provider B endpoint/credential/routing leakage.
        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-p1-01.jsonl".to_string(),
                }),
                stable_chat_id: "chat-p1-01".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                connection_ref: Some("conn-a".to_string()),
                model_id: Some("compiler-model-a".to_string()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await
            .expect("compile with explicit connection A succeeds");

        assert!(
            compiled
                .provenance
                .world_info_trace
                .as_ref()
                .is_some_and(|t| t.diagnostics.iter().any(|d| d.contains("llm=true"))),
            "expected compiler_llm to run against Connection A"
        );

        let recorded = chat_repo.calls.lock().await.clone();
        assert_eq!(
            recorded.len(),
            1,
            "expected exactly 1 reconstructor request routed to Connection A"
        );
        let call = &recorded[0];
        assert_eq!(call.source, ChatCompletionSource::Custom);
        assert_eq!(call.api_key, "sk-conn-a");
        assert_ne!(call.api_key, "sk-global-b");
        assert_eq!(call.base_url, "https://conn-a.private.example/v1");
        assert!(
            !call.base_url.contains("global-provider-b.example")
                && !call.base_url.contains("global-proxy-b.example"),
            "global Provider B endpoint leaked into base_url: {}",
            call.base_url
        );
        assert_eq!(
            call.additional_headers.get("X-Conn").map(String::as_str),
            Some("A")
        );
        assert_eq!(call.payload["chat_completion_source"], "custom");
        assert_eq!(
            call.payload["custom_url"],
            "https://conn-a.private.example/v1"
        );
        assert_eq!(call.payload["custom_api_format"], "openai_responses");
        assert_eq!(call.payload["secret_id"], "secret-conn-a");
        assert!(
            call.payload.get("reverse_proxy").is_none(),
            "global Provider B reverse_proxy must NOT leak into Connection A payload: {}",
            call.payload
        );
        assert_eq!(call.payload["custom_include_headers"], "{\"X-Conn\":\"A\"}");
        assert_eq!(
            call.payload["custom_include_body"],
            "{\"tenant\":\"conn-a\"}"
        );
        assert_eq!(
            call.payload["custom_exclude_body"],
            "[\"frequency_penalty\"]"
        );
        assert_eq!(call.payload["custom_prompt_post_processing"], "merge");
        assert_eq!(call.payload["custom_openai_responses_websocket"], true);
        assert_eq!(call.payload["model"], "compiler-model-a");
        for leaked_key in ["siliconflow_endpoint", "workers_ai_account_id"] {
            assert!(
                call.payload.get(leaked_key).is_none(),
                "global Provider B field `{leaked_key}` leaked into reconstructor payload: {}",
                call.payload
            );
        }

        // 1B: Explicit `connection_ref` with missing/invalid routing MUST fall back to local
        // planner, emit explicit diagnostic, and send ZERO requests to global Provider B.
        chat_repo.calls.lock().await.clear();

        let missing_conn_err = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-p1-01.jsonl".to_string(),
                }),
                stable_chat_id: "chat-p1-01".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                connection_ref: Some("nonexistent-conn".to_string()),
                model_id: Some("compiler-model-a".to_string()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await;
        assert!(
            missing_conn_err.is_err(),
            "unknown explicit connection_ref must fail fast instead of falling back to global B"
        );
        assert!(
            chat_repo.calls.lock().await.is_empty(),
            "unknown explicit connection_ref must send 0 requests to global Provider B"
        );

        let missing_routing_plan = WorldCompilerRuntimePlan {
            compiler_mode: WorldInfoCompilerMode::CompilerLlm,
            effective_read_only_preview: false,
            scoped_books: vec![(WorldBookScope::Global, book.to_string())],
            chat_history: Vec::new(),
            user_input: "我去星港关税司核验通行证。".to_string(),
            active_anchors: Vec::new(),
            forced_refs: HashSet::new(),
            green_light_config: GreenLightConfig::default(),
            scan_context: GreenLightScanContext {
                messages: vec!["我去星港关税司核验通行证。".to_string()],
                total_chat_messages: 1,
                ..Default::default()
            },
            budget_pct: 0.25,
            hard_token_cap: 2048,
            tool_token_overhead: 0,
            resolved_generation_model: Some("compiler-model-a".to_string()),
            explicit_connection_ref: Some("conn-missing-routing".to_string()),
            connection_routing_override: None,
            preloaded_headers: None,
            local_embedding_model:
                tt_ports::repositories::vector_repository::LocalEmbeddingModel::default(),
            auto_vector_index_enabled: true,
            vector_top_k: 32,
            vector_min_score: 0.35,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 2,
            agent_max_total_tokens: 12_000,
            agent_timeout_ms: 12_000,
            agent_model_override: None,
            embedding_source: Default::default(),
            api: None,
            offline_llm_compile_enabled: true,
            session_context: None,
            turn_memory_ticket: None,
        };
        let mut diag_probe = Vec::new();
        assert!(
            harness
                .compiler
                .resolve_world_compiler_llm_client(&missing_routing_plan, &mut diag_probe)
                .await
                .is_none(),
            "explicit connection_ref without routing override must return None"
        );
        assert!(
            diag_probe.iter().any(|d| d
                == "world_compiler: explicit connection routing unavailable; fell back to local planner"),
            "missing routing must record explicit fallback diagnostic: {diag_probe:?}"
        );

        // Also run full `append_compiled_ephemeral_world_info_section` with empty routing map to
        // verify local planner fallback succeeds and sends 0 requests to Provider B.
        let mut empty_routing_plan = missing_routing_plan;
        empty_routing_plan.connection_routing_override = Some(Map::new());
        let mut wi_session = WorldInfoActivationSession::empty(TimedWorldInfoState::default());
        let tpl_session = harness
            .compiler
            .prompt_template_service
            .begin_session(
                crate::services::prompt_template_service::TemplateSessionInit {
                    mode: tt_contracts::prompt_template::TemplateEvalMode::Commit,
                    character: None,
                    chat_messages: Vec::new(),
                    active_world_books: Vec::new(),
                    global_variables: Map::new(),
                    preset_variables: Map::new(),
                    character_variables: Map::new(),
                    local_variables: Map::new(),
                    message_variables: Map::new(),
                    evaluate_ejs: true,
                    materialize_initial_into_local: false,
                    macro_engine: tt_domain::macro_engine::MacroEngine::default(),
                    preset_json: Value::Null,
                    quick_replies_json: Value::Null,
                },
            )
            .await
            .expect("template session");
        let limits = ContextLimits {
            context: 8192,
            response: 512,
            tokenizer_model: "gpt-4o".to_string(),
        };
        let mut assembly = PromptAssemblyState::default();
        let mut tail_sections = Vec::new();
        harness
            .compiler
            .append_compiled_ephemeral_world_info_section(
                empty_routing_plan,
                &mut wi_session,
                &tpl_session,
                &[],
                &limits,
                &mut assembly,
                &mut tail_sections,
            )
            .await
            .expect("local fallback must succeed without error");
        assert!(
            chat_repo.calls.lock().await.is_empty(),
            "missing routing fallback must send ZERO requests to global Provider B"
        );
        assert!(
            tail_sections.iter().any(|s| s.contains("星港关税司")),
            "local planner fallback should still produce budgeted brief: {tail_sections:?}"
        );
        let fallback_res = wi_session.finalize();
        assert!(
            fallback_res.trace.diagnostics.iter().any(|d| d
                == "world_compiler: explicit connection routing unavailable; fell back to local planner"),
            "expected explicit fallback diagnostic in finalized trace: {:?}",
            fallback_res.trace.diagnostics
        );
    }

    #[tokio::test]
    async fn p1_02_zero_budget_short_circuits_dynamic_ejs_llm_and_timed_state() {
        let mock_llm = Arc::new(MockReconstructorLlmClient::new(
            json!({
                "rejected_false_positives": [],
                "selected_world_facts": [],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
        ));
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_llm"
                }
            }),
            Some(mock_llm.clone()),
        );

        let book = "ZeroBudgetTemple";
        let mut dynamic_entry = make_entry(
            book,
            1,
            "零预算神殿机关",
            &["神殿"],
            "<% setvar('zero_budget_ran', 'yes'); %>神殿秘门开启，内部存放星核。",
            false,
        );
        dynamic_entry.sticky = Some(3);
        refresh_entry_derived_fields(&mut dynamic_entry, false);

        let mut constant_entry = make_entry(
            book,
            2,
            "常驻法则",
            &[],
            "<% setvar('zero_const_ran', 'yes'); %>常驻神殿法则。",
            true,
        );
        constant_entry.sticky = Some(2);
        refresh_entry_derived_fields(&mut constant_entry, false);

        harness
            .wi_repo
            .put_book(book, vec![dynamic_entry, constant_entry])
            .await;

        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-zero-budget" } }),
            json!({ "is_user": true, "mes": "我步入神殿深处。" }),
        ];

        // Case A: explicit 0% WorldInfo budget.
        let compiled_pct_zero = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-zero.jsonl".to_string(),
                }),
                stable_chat_id: "chat-zero-budget".to_string(),
                inline_preset: Some(simple_preset("你是神殿守护者。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                world_info_budget_pct: Some(0.0),
                world_info_hard_token_cap: Some(2048),
                ..Default::default()
            })
            .await
            .expect("0% budget compile succeeds");

        assert_eq!(
            mock_llm.call_count(),
            0,
            "0% budget must short-circuit with 0 LLM calls"
        );
        assert!(
            !compiled_pct_zero
                .next_variables
                .contains_key("zero_budget_ran")
                && !compiled_pct_zero
                    .next_variables
                    .contains_key("zero_const_ran"),
            "0% budget must produce 0 dynamic EJS variable writes: {:?}",
            compiled_pct_zero.next_variables
        );
        assert!(
            compiled_pct_zero
                .world_info
                .next_timed_state
                .sticky
                .is_empty(),
            "0% budget must activate 0 sticky timers: {:?}",
            compiled_pct_zero.world_info.next_timed_state
        );
        let tail_a = join_segment_texts(
            &compiled_pct_zero,
            compiled_pct_zero.history_end_index..compiled_pct_zero.messages.len(),
        );
        assert!(
            !tail_a.contains("<scene_brief>"),
            "0% budget must not emit <scene_brief>: {tail_a}"
        );
        let trace_a = compiled_pct_zero
            .provenance
            .world_info_trace
            .as_ref()
            .expect("trace present");
        assert_eq!(trace_a.effective_token_budget, 0);
        assert_eq!(trace_a.used_tokens, 0);

        // Case B: remaining context tokens == 0 due to tight max_context / max_response_tokens.
        let fixed_tokens = compiled_pct_zero.provenance.static_prefix_tokens
            + compiled_pct_zero.provenance.history_tokens;
        let response_reserve = 200;
        let compiled_zero_rem = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-zero.jsonl".to_string(),
                }),
                stable_chat_id: "chat-zero-budget".to_string(),
                inline_preset: Some(simple_preset("你是神殿守护者。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                max_context: Some(fixed_tokens + response_reserve),
                max_response_tokens: Some(response_reserve),
                world_info_budget_pct: Some(0.25),
                world_info_hard_token_cap: Some(2048),
                ..Default::default()
            })
            .await
            .expect("0 remaining context compile succeeds");

        assert_eq!(
            mock_llm.call_count(),
            0,
            "0 remaining context must short-circuit with 0 LLM calls"
        );
        assert!(
            !compiled_zero_rem
                .next_variables
                .contains_key("zero_budget_ran")
                && !compiled_zero_rem
                    .next_variables
                    .contains_key("zero_const_ran"),
            "0 remaining context must produce 0 dynamic EJS variable writes: {:?}",
            compiled_zero_rem.next_variables
        );
        assert!(
            compiled_zero_rem
                .world_info
                .next_timed_state
                .sticky
                .is_empty(),
            "0 remaining context must activate 0 sticky timers: {:?}",
            compiled_zero_rem.world_info.next_timed_state
        );
    }

    #[tokio::test]
    async fn p1_02_evicted_dynamic_ejs_entry_rolls_back_variables_and_skips_timed_state_while_kept_entry_persists()
     {
        let harness = build_test_harness(json!({}), None);
        let book = "EvictDynamicBook";

        let mut kept_entry = make_entry(
            book,
            1,
            "秘库核心守则",
            &["秘库"],
            "<% setvar('kept', 'yes'); %>秘库核心守则：仅持银印者可开启主闸。",
            false,
        );
        kept_entry.display_order = 200;
        kept_entry.sticky = Some(4);
        refresh_entry_derived_fields(&mut kept_entry, false);

        let long_evicted_body = "秘库外围附录详载历代值守名录、灯油配给、石阶修缮账册与备用锁芯编号，用于测试低优动态条目在紧预算下的淘汰回滚机制。".repeat(6);
        let mut evicted_entry = make_entry(
            book,
            2,
            "秘库外围附录",
            &["秘库"],
            &format!("<% setvar('evicted', 'yes'); %>{long_evicted_body}"),
            false,
        );
        evicted_entry.display_order = 10;
        evicted_entry.sticky = Some(3);
        refresh_entry_derived_fields(&mut evicted_entry, false);

        harness
            .wi_repo
            .put_book(book, vec![kept_entry, evicted_entry])
            .await;

        // First measure wide compile to prove both entries normally qualify under generous budget.
        let wide = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是秘库书记官。")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "查询秘库的全部守则与附录。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_budget_pct: Some(0.5),
                world_info_hard_token_cap: Some(4096),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("wide compile succeeds");
        assert_eq!(
            wide.next_variables.get("kept"),
            Some(&json!("yes")),
            "wide compile should evaluate kept dynamic entry"
        );
        assert_eq!(
            wide.next_variables.get("evicted"),
            Some(&json!("yes")),
            "wide compile should evaluate low-priority dynamic entry so tight eviction is meaningful"
        );

        // Tight budget: enough for `<scene_brief>` + `kept_entry` only, forcing `evicted_entry` out.
        let tight = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是秘库书记官。")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "查询秘库的全部守则与附录。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_budget_pct: Some(0.5),
                world_info_hard_token_cap: Some(110),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("tight compile succeeds");

        let tight_tail = join_segment_texts(&tight, tight.history_end_index..tight.messages.len());
        assert!(
            tight_tail.contains("仅持银印者可开启主闸"),
            "high-priority kept dynamic entry must remain in <scene_brief>: {tight_tail}"
        );
        assert!(
            !tight_tail.contains("石阶修缮账册"),
            "low-priority evicted dynamic entry must be dropped from <scene_brief>: {tight_tail}"
        );
        assert_eq!(
            tight.next_variables.get("kept"),
            Some(&json!("yes")),
            "kept dynamic entry variable write must persist: {:?}",
            tight.next_variables
        );
        assert!(
            !tight.next_variables.contains_key("evicted"),
            "budget-evicted dynamic entry variable write MUST be rolled back: {:?}",
            tight.next_variables
        );
        assert_eq!(
            tight
                .world_info
                .next_timed_state
                .sticky
                .get("EvictDynamicBook#1")
                .copied(),
            Some(4),
            "kept entry sticky timer must activate: {:?}",
            tight.world_info.next_timed_state
        );
        assert!(
            !tight
                .world_info
                .next_timed_state
                .sticky
                .contains_key("EvictDynamicBook#2"),
            "budget-evicted entry sticky timer MUST NOT activate: {:?}",
            tight.world_info.next_timed_state
        );
    }

    #[tokio::test]
    async fn p1_03_long_multi_heading_conditional_ejs_blocks_inactive_branches_and_emits_no_duplicate_siblings()
     {
        let harness = build_test_harness(json!({}), None);
        let book = "MultiHeadingEjsBook";

        let ch1_pad =
            "第一章解锁卷宗详述银月议会内部的秘密航道、暗礁坐标与暗号轮换规则。".repeat(8);
        let ch2_pad = "第二章星港密约详述北岸船坞地下密钥室的开启步骤与守卫换班时刻。".repeat(8);
        let ch3_pad = "第三章封锁告示重申在未获议会许可前严禁靠近星港内环与灯塔禁区。".repeat(8);
        let long_conditional = format!(
            "<% if (getvar('unlocked')) {{ %>\n\
             ## 第一章\n\
             ALPHA_CHAPTER_ONE {ch1_pad}\n\n\
             ## 第二章\n\
             BETA_CHAPTER_TWO {ch2_pad}\n\
             <% }} else {{ %>\n\
             ## 第三章\n\
             GAMMA_CHAPTER_THREE {ch3_pad}\n\
             <% }} %>"
        );
        let entry = make_entry(
            book,
            30,
            "星港机密档案",
            &["星港"],
            &long_conditional,
            false,
        );
        harness.wi_repo.put_book(book, vec![entry]).await;

        let compile_unlocked = |unlocked: bool| CompileChatContextInput {
            inline_preset: Some(simple_preset(&format!(
                "你是档案管理员。<% setvar('unlocked', {unlocked}); %>"
            ))),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "请调取星港相关的机密档案。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            max_context: Some(16_384),
            max_response_tokens: Some(512),
            world_info_hard_token_cap: Some(4096),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        let locked = harness
            .compiler
            .compile_chat_context(compile_unlocked(false))
            .await
            .expect("unlocked=false compile succeeds");
        let locked_tail =
            join_segment_texts(&locked, locked.history_end_index..locked.messages.len());
        assert!(
            locked_tail.contains("GAMMA_CHAPTER_THREE"),
            "unlocked=false must render else branch (第三章): {locked_tail}"
        );
        assert!(
            !locked_tail.contains("ALPHA_CHAPTER_ONE")
                && !locked_tail.contains("BETA_CHAPTER_TWO")
                && !locked_tail.contains("第一章")
                && !locked_tail.contains("第二章"),
            "unlocked=false MUST NEVER leak 第一章/第二章 content: {locked_tail}"
        );

        let unlocked = harness
            .compiler
            .compile_chat_context(compile_unlocked(true))
            .await
            .expect("unlocked=true compile succeeds");
        let unlocked_tail = join_segment_texts(
            &unlocked,
            unlocked.history_end_index..unlocked.messages.len(),
        );
        assert!(
            unlocked_tail.contains("ALPHA_CHAPTER_ONE")
                && unlocked_tail.contains("BETA_CHAPTER_TWO"),
            "unlocked=true must render active branch (第一章 & 第二章): {unlocked_tail}"
        );
        assert!(
            !unlocked_tail.contains("GAMMA_CHAPTER_THREE") && !unlocked_tail.contains("第三章"),
            "unlocked=true must not leak inactive else branch (第三章): {unlocked_tail}"
        );
        assert_eq!(
            unlocked_tail.matches("ALPHA_CHAPTER_ONE").count(),
            1,
            "unlocked=true must emit no duplicate sibling units for 第一章: {unlocked_tail}"
        );
        assert_eq!(
            unlocked_tail.matches("BETA_CHAPTER_TWO").count(),
            1,
            "unlocked=true must emit no duplicate sibling units for 第二章: {unlocked_tail}"
        );
    }

    #[tokio::test]
    async fn p1_04_macro_and_world_info_regex_expansion_enforces_real_tokenizer_budget_and_preserves_xml()
     {
        let huge_regex_payload =
            "膨胀后的世界书条文详细记录了炼金熔炉每一级阀门压强曲线与备用冷凝池容积参数。"
                .repeat(12);
        let huge_macro_payload = "宏展开补充条文详述星界航路潮汐表与历年校准偏移量。".repeat(8);
        let settings_with_regex = json!({
            "extension_settings": {
                "regex": [{
                    "id": "p1-04-wi-expand",
                    "scriptName": "WorldInfo Heavy Expander",
                    "findRegex": "EXPAND_WI_PAYLOAD",
                    "replaceString": huge_regex_payload,
                    "trimStrings": [],
                    "placement": [RegexPlacement::WorldInfo.code()],
                    "disabled": false,
                    "markdownOnly": false,
                    "promptOnly": true,
                    "runOnEdit": false,
                    "substituteRegex": 0
                }]
            }
        });
        let harness = build_test_harness(settings_with_regex, None);
        let book = "ExpansionBudgetBook";

        let mut high_priority = make_entry(
            book,
            1,
            "高优简洁法则",
            &["熔炉"],
            "高优法则：熔炉主阀必须在红灯亮起前手动泄压。",
            false,
        );
        high_priority.display_order = 200;
        high_priority.sticky = Some(5);
        refresh_entry_derived_fields(&mut high_priority, false);

        // Short before expansion (~15 tokens), huge after macro + WorldInfo regex expansion (>350 tokens).
        let mut bloated_low_priority = make_entry(
            book,
            2,
            "低优膨胀附注",
            &["熔炉"],
            "附注：{{getvar::mega_macro}} EXPAND_WI_PAYLOAD",
            false,
        );
        bloated_low_priority.display_order = 10;
        bloated_low_priority.sticky = Some(3);
        refresh_entry_derived_fields(&mut bloated_low_priority, false);

        harness
            .wi_repo
            .put_book(book, vec![high_priority, bloated_low_priority])
            .await;

        let budget_cap = 140usize;
        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset(&format!(
                    "你是炼金技师。<% setvar('mega_macro', '{huge_macro_payload}'); %>"
                ))),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "检查炼金熔炉的操作规范。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_budget_pct: Some(0.5),
                world_info_hard_token_cap: Some(budget_cap),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("compile under tight budget with macro+regex expansion succeeds");

        let trace = compiled
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        assert_eq!(trace.effective_token_budget, budget_cap);
        assert!(
            trace.used_tokens <= trace.effective_token_budget,
            "real-tokenizer used_tokens ({}) must stay <= effective_token_budget ({})",
            trace.used_tokens,
            trace.effective_token_budget
        );
        let brief_piece = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .expect("scene_brief provenance piece present");
        assert!(
            brief_piece.tokens <= trace.effective_token_budget,
            "brief provenance tokens ({}) must stay <= budget ({})",
            brief_piece.tokens,
            trace.effective_token_budget
        );

        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("<scene_brief>") && tail_text.contains("</scene_brief>"),
            "XML envelope must stay intact without raw truncation: {tail_text}"
        );
        assert!(
            tail_text.contains("熔炉主阀必须在红灯亮起前手动泄压"),
            "high-priority entry should survive: {tail_text}"
        );
        assert!(
            !tail_text.contains("阀门压强曲线") && !tail_text.contains("星界航路潮汐表"),
            "bloated low-priority entry must be evicted after macro/regex expansion overflow: {tail_text}"
        );
        assert_eq!(
            compiled
                .world_info
                .next_timed_state
                .sticky
                .get("ExpansionBudgetBook#1")
                .copied(),
            Some(5),
            "kept high-priority entry sticky timer should activate"
        );
        assert!(
            !compiled
                .world_info
                .next_timed_state
                .sticky
                .contains_key("ExpansionBudgetBook#2"),
            "evicted bloated entry sticky timer must NOT activate: {:?}",
            compiled.world_info.next_timed_state
        );
    }

    #[tokio::test]
    async fn p1_05_budget_cap_zero_strictly_honors_five_percent_context_budget_without_elastic_expansion()
     {
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_budget": 5,
                    "world_info_budget_cap": 0,
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "FivePercentBook";
        let entries: Vec<WorldEntry> = (1..=8)
            .map(|idx| {
                let body = format!(
                    "白银要塞档案第{idx}卷：详载要塞北门箭塔配兵数量、投石机配重参数、粮仓储备周期、地窖暗渠走向与城墙检修记录。"
                )
                .repeat(4);
                make_entry(book, idx, &format!("要塞档案{idx}"), &["要塞"], &body, false)
            })
            .collect();
        harness.wi_repo.put_book(book, entries).await;

        let max_context = 4_000usize;
        let expected_five_pct = ((max_context as f64) * 0.05).floor() as usize;
        assert_eq!(expected_five_pct, 200);

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是军事参谋。")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "汇报白银要塞的全部防务档案。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(max_context),
                max_response_tokens: Some(400),
                ..Default::default()
            })
            .await
            .expect("compile with budget_cap=0 and 5% budget succeeds");

        let trace = compiled
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        assert_eq!(
            trace.effective_token_budget, expected_five_pct,
            "world_info_budget_cap=0 + world_info_budget=5 must equal floor(context * 0.05) = {expected_five_pct}, not 30% elastic ceiling"
        );
        assert!(
            trace.used_tokens > 0 && trace.used_tokens <= expected_five_pct,
            "actual injected tokens ({}) must be > 0 and <= 5% budget ({expected_five_pct})",
            trace.used_tokens
        );
        let brief_tokens = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .map(|p| p.tokens)
            .unwrap_or(0);
        assert!(
            brief_tokens > 0 && brief_tokens <= expected_five_pct,
            "brief provenance tokens ({brief_tokens}) must stay within 5% budget ({expected_five_pct})"
        );
    }

    #[tokio::test]
    async fn p1_06_warm_turn_compile_chat_context_eliminates_full_book_body_reads_while_preserving_initvar_inject_outlet_and_brief()
     {
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "LargeCorpusBook";
        let mut entries = Vec::<WorldEntry>::new();

        // 45 large unrelated entries (~1.8 KB each => > 80 KB total corpus body).
        for idx in 1..=45i64 {
            let filler = format!(
                "无关档案卷宗编号{idx}：此处记录远方偏僻郡县的农税折算、驿站草料消耗、渡船修缮日志与地方市集度量衡细节，与当前海域探索任务毫无关联。"
            )
            .repeat(12);
            entries.push(make_entry(
                book,
                idx,
                &format!("远方卷宗{idx}"),
                &[&format!("冷门触发词{idx}")],
                &filler,
                false,
            ));
        }

        // 1 target matched entry.
        entries.push(make_entry(
            book,
            100,
            "潮汐圣殿坐标",
            &["潮汐圣殿"],
            "潮汐圣殿隐藏在星港北岸海底裂谷，唯持星纹罗盘者可开启入口。",
            false,
        ));

        // 1 [initvar] entry.
        entries.push(make_entry(
            book,
            101,
            "[initvar]",
            &[],
            r#"{"guild_rank": "S"}"#,
            false,
        ));

        // 1 disabled @INJECT entry.
        let mut inject_entry = make_entry(
            book,
            102,
            "全局契约 @INJECT role=system pos=-1",
            &[],
            "INJECT_SENTINEL_P1_06: 严格保持奇幻叙事口吻。",
            false,
        );
        inject_entry.disabled = true;
        refresh_entry_derived_fields(&mut inject_entry, false);
        entries.push(inject_entry);

        // 1 named position==7 outlet entry referencing the [initvar] variable.
        let mut hud_outlet = make_entry(
            book,
            103,
            "HUD Panel",
            &[],
            "[HUD] 公会评级={{getvar::guild_rank}}",
            true,
        );
        hud_outlet.position = 7;
        hud_outlet.outlet_name = "hud".to_string();
        refresh_entry_derived_fields(&mut hud_outlet, false);
        entries.push(hud_outlet);

        harness.wi_repo.put_book(book, entries).await;
        let total_corpus_bytes = harness.wi_repo.total_book_body_bytes(book).await;
        assert!(
            total_corpus_bytes > 50_000,
            "test corpus should have >50KB of body bytes, got {total_corpus_bytes}"
        );

        let make_req = || CompileChatContextInput {
            inline_preset: Some(simple_preset("系统设定。状态栏：{{outlet::hud}}")),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "我想前往潮汐圣殿寻找星纹罗盘。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            max_context: Some(16_384),
            max_response_tokens: Some(512),
            world_info_hard_token_cap: Some(4096),
            ..Default::default()
        };

        // Cold/warmup turn compiles & caches the book IR.
        let _warmup = harness
            .compiler
            .compile_chat_context(make_req())
            .await
            .expect("warmup compile succeeds");

        // Reset counters before measuring the warm turn.
        harness.wi_repo.reset_counts();

        let warm = harness
            .compiler
            .compile_chat_context(make_req())
            .await
            .expect("warm turn compile succeeds");

        let list_entries_calls = harness.wi_repo.list_entries_calls.load(Ordering::SeqCst);
        let list_entries_for_books_calls = harness
            .wi_repo
            .list_entries_for_books_calls
            .load(Ordering::SeqCst);
        let list_headers_calls = harness
            .wi_repo
            .list_entry_headers_for_books_calls
            .load(Ordering::SeqCst);
        let full_entries_read = harness.wi_repo.full_entries_read.load(Ordering::SeqCst);
        let full_body_bytes_read = harness.wi_repo.full_body_bytes_read.load(Ordering::SeqCst);

        assert_eq!(
            list_entries_calls, 0,
            "warm turn must perform ZERO list_entries calls"
        );
        assert_eq!(
            list_entries_for_books_calls, 0,
            "warm turn must perform ZERO list_entries_for_books calls"
        );
        assert!(
            list_headers_calls <= 1,
            "warm turn must perform at most 1 list_entry_headers_for_books call, got {list_headers_calls}"
        );
        assert!(
            full_entries_read <= 6,
            "warm turn should only hydrate tiny subset of entries (initvar/inject/outlet/verbatim), read {full_entries_read} out of 49"
        );
        assert!(
            full_body_bytes_read * 10 < total_corpus_bytes,
            "warm turn body bytes read ({full_body_bytes_read}) must be far smaller than total corpus ({total_corpus_bytes})"
        );

        // Verify all 4 functional semantics still work end-to-end on the warm turn!
        assert_eq!(
            warm.next_variables.get("guild_rank"),
            Some(&json!("S")),
            "[initvar] variable must materialize on warm turn: {:?}",
            warm.next_variables
        );
        let all_text = join_segment_texts(&warm, 0..warm.messages.len());
        let static_text = join_segment_texts(&warm, 0..warm.static_prefix_end_index);
        let tail_text = join_segment_texts(&warm, warm.history_end_index..warm.messages.len());
        assert!(
            all_text.contains("INJECT_SENTINEL_P1_06"),
            "@INJECT entry must be injected on warm turn: {all_text}"
        );
        assert!(
            static_text.contains("[HUD] 公会评级=S"),
            "named {{{{outlet::hud}}}} with [initvar] must resolve in StaticPrefix: {static_text}"
        );
        assert!(
            tail_text.contains("<scene_brief>") && tail_text.contains("潮汐圣殿"),
            "<scene_brief> must include matched target entry on warm turn: {tail_text}"
        );
    }

    #[tokio::test]
    async fn p2_07_native_scan_window_selective_honors_entry_scan_depth_override_and_scannable_extension_prompts()
     {
        // Global scan_depth = 2, while entry-level scan_depth = 6 reaches back to message #0.
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_depth": 2,
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "NativeScanWindowBook";

        let mut deep_override = make_entry(
            book,
            1,
            "深层盟约条目",
            &["暗语"],
            "深层盟约生效：允许进入星银密室。",
            false,
        );
        deep_override.selective = true;
        deep_override.secondary_keys = vec!["旧盟约".to_string()];
        deep_override.selective_logic = SelectiveLogic::AndAny;
        deep_override.scan_depth = Some(6);
        refresh_entry_derived_fields(&mut deep_override, false);

        let mut shallow_default = make_entry(
            book,
            2,
            "浅层默认条目",
            &["暗语"],
            "浅层默认条款：不应在深度2外触发。",
            false,
        );
        shallow_default.selective = true;
        shallow_default.secondary_keys = vec!["旧盟约".to_string()];
        shallow_default.selective_logic = SelectiveLogic::AndAny;
        shallow_default.scan_depth = None;
        refresh_entry_derived_fields(&mut shallow_default, false);

        let mut ext_and_any = make_entry(
            book,
            3,
            "扩展扫描命中条目",
            &["暗语"],
            "扩展密令通过：已授予临时通行印章。",
            false,
        );
        ext_and_any.selective = true;
        ext_and_any.secondary_keys = vec!["密令令牌".to_string()];
        ext_and_any.selective_logic = SelectiveLogic::AndAny;
        refresh_entry_derived_fields(&mut ext_and_any, false);

        let mut ext_not_any = make_entry(
            book,
            4,
            "扩展扫描阻断条目",
            &["暗语"],
            "禁制未解除警告：不应在禁制解除时出现。",
            false,
        );
        ext_not_any.selective = true;
        ext_not_any.secondary_keys = vec!["禁制解除".to_string()];
        ext_not_any.selective_logic = SelectiveLogic::NotAny;
        refresh_entry_derived_fields(&mut ext_not_any, false);

        let mut ext_unscanned = make_entry(
            book,
            5,
            "不可扫描扩展隔离条目",
            &["暗语"],
            "不可扫描扩展不应触发此密文。",
            false,
        );
        ext_unscanned.selective = true;
        ext_unscanned.secondary_keys = vec!["暗中密钥".to_string()];
        ext_unscanned.selective_logic = SelectiveLogic::AndAny;
        refresh_entry_derived_fields(&mut ext_unscanned, false);

        harness
            .wi_repo
            .put_book(
                book,
                vec![
                    deep_override,
                    shallow_default,
                    ext_and_any,
                    ext_not_any,
                    ext_unscanned,
                ],
            )
            .await;

        let messages = vec![
            json!({ "is_user": true, "mes": "多年前我们曾立下旧盟约。" }),
            json!({ "is_user": false, "mes": "时间流逝，港口风平浪静。" }),
            json!({ "is_user": true, "mes": "今天市场里卖了很多水果。" }),
            json!({ "is_user": false, "mes": "傍晚潮水缓缓退去。" }),
            json!({ "is_user": true, "mes": "我向守卫报出暗语。" }),
        ];

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是守门人。")),
                inline_messages: Some(messages),
                extension_prompts: vec![
                    ExtensionPromptDto {
                        identifier: "ext_scan_allow".to_string(),
                        value: "附加状态：携带密令令牌且已宣告禁制解除。".to_string(),
                        position: 1,
                        depth: 0,
                        role: 0,
                        scan: true,
                    },
                    ExtensionPromptDto {
                        identifier: "ext_scan_off".to_string(),
                        value: "隐藏注释：暗中密钥".to_string(),
                        position: 1,
                        depth: 0,
                        role: 0,
                        scan: false,
                    },
                ],
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_hard_token_cap: Some(4096),
                ..Default::default()
            })
            .await
            .expect("compile with native scan window selective succeeds");

        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("深层盟约生效"),
            "entry-level scan_depth=6 override must find 旧盟约 beyond global depth 2: {tail_text}"
        );
        assert!(
            !tail_text.contains("浅层默认条款"),
            "entry without scan_depth override must respect global depth 2 and miss 旧盟约: {tail_text}"
        );
        assert!(
            tail_text.contains("扩展密令通过"),
            "AND_ANY secondary key in scan:true extension_prompt must trigger admission: {tail_text}"
        );
        assert!(
            !tail_text.contains("禁制未解除警告"),
            "NOT_ANY secondary key in scan:true extension_prompt must block admission: {tail_text}"
        );
        assert!(
            !tail_text.contains("不可扫描扩展不应触发此密文"),
            "extension_prompt with scan:false must not enter WorldInfo scan window: {tail_text}"
        );
    }

    #[tokio::test]
    async fn p2_08_non_idempotent_world_info_regex_applies_exactly_once_to_static_and_dynamic_entries_without_corrupting_xml()
     {
        let settings = json!({
            "world_info_settings": {
                "world_info_compiler_mode": "compiler_local"
            },
            "extension_settings": {
                "regex": [{
                    "id": "p2-08-foo-bang",
                    "scriptName": "Non-Idempotent WorldInfo Foo",
                    "findRegex": "foo",
                    "replaceString": "foo!",
                    "trimStrings": [],
                    "placement": [RegexPlacement::WorldInfo.code()],
                    "disabled": false,
                    "markdownOnly": false,
                    "promptOnly": true,
                    "runOnEdit": false,
                    "substituteRegex": 0
                }]
            }
        });
        let harness = build_test_harness(settings, None);
        let book = "SinglePassRegexBook";

        let static_entry = make_entry(
            book,
            1,
            "静态实验记录",
            &["实验室"],
            "静态样本 foo 记录完毕。",
            false,
        );
        let dynamic_entry = make_entry(
            book,
            2,
            "动态实验记录",
            &["实验室"],
            "<% if (getvar('lab_open')) { %>动态样本 foo 记录完毕。<% } %>",
            false,
        );
        harness
            .wi_repo
            .put_book(book, vec![static_entry, dynamic_entry])
            .await;

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset(
                    "你是实验室主任。<% setvar('lab_open', true); %>",
                )),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "汇报实验室里的静态与动态样本状态。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_hard_token_cap: Some(4096),
                ..Default::default()
            })
            .await
            .expect("single-pass WorldInfo regex compile succeeds");

        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("<scene_brief>") && tail_text.contains("</scene_brief>"),
            "<scene_brief> XML tags must stay intact: {tail_text}"
        );
        assert!(
            tail_text.contains("静态样本 foo! 记录完毕。"),
            "static entry must undergo WorldInfo regex exactly once: {tail_text}"
        );
        assert!(
            tail_text.contains("动态样本 foo! 记录完毕。"),
            "dynamic EJS entry must undergo WorldInfo regex exactly once: {tail_text}"
        );
        assert!(
            !tail_text.contains("foo!!"),
            "non-idempotent WorldInfo regex MUST NEVER run twice (found foo!!): {tail_text}"
        );
    }

    // =========================================================================
    // Codex Round 3 Combination Regression Tests (R2-P1-01..03, R2-P2-01..03)
    // =========================================================================

    #[tokio::test]
    async fn r2_p1_01_slow_llm_reconstructor_does_not_exhaust_template_ejs_budget() {
        let book = "SlowLlmBook";
        let slow_llm = Arc::new(MockReconstructorLlmClient::new_delayed_ok(
            json!({
                "rejected_false_positives": [],
                "selected_world_facts": [format!("{book}#1#u00:core")],
                "selected_characters": [],
                "selected_skills": [],
                "selected_references": [],
                "need_verbatim_spans": [],
                "synthesized_craft_and_rules": null
            })
            .to_string(),
            Duration::from_millis(120),
        ));
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_llm"
                }
            }),
            Some(slow_llm.clone()),
        );
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    adaptive_retrieval_agent_enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("disable adaptive skip for slow LLM budget test");
        // Tighter than the 120ms LLM network delay: only actual template execution time may
        // consume `compile_timeout_budget`, never external LLM wait time.
        harness
            .prompt_template_service
            .set_timeouts(Duration::from_millis(60), Duration::from_millis(60));

        let dynamic_entry = make_entry(
            book,
            1,
            "星穹密殿动态条文",
            &["星穹密殿"],
            "<% setvar('slow_llm_ok', 'yes'); %>星穹密殿动态条文：缓慢 LLM 返回后仍正常求值。",
            false,
        );
        harness.wi_repo.put_book(book, vec![dynamic_entry]).await;
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-r2-p1-01-ok" } }),
            json!({ "is_user": true, "mes": "请查阅星穹密殿的动态条文。" }),
        ];

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-r2-p1-01-ok.jsonl".to_string(),
                }),
                stable_chat_id: "chat-r2-p1-01-ok".to_string(),
                inline_preset: Some(simple_preset("你是星穹档案官。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_hard_token_cap: Some(4096),
                ..Default::default()
            })
            .await
            .expect("slow LLM compile must not exhaust template EJS budget");

        assert_eq!(
            slow_llm.call_count(),
            1,
            "CompilerLlm must invoke the delayed reconstructor LLM once"
        );
        assert_eq!(
            compiled.next_variables.get("slow_llm_ok"),
            Some(&json!("yes")),
            "dynamic EJS variable write must succeed after 120ms LLM wait under 60ms template budget: {:?}",
            compiled.next_variables
        );
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("<scene_brief>")
                && tail_text.contains("星穹密殿动态条文：缓慢 LLM 返回后仍正常求值。"),
            "dynamic EJS entry must render into <scene_brief>: {tail_text}"
        );
        assert!(
            compiled
                .provenance
                .template_trace
                .as_ref()
                .is_none_or(|t| t.errors.is_empty()),
            "template trace must record zero timeout errors: {:?}",
            compiled.provenance.template_trace
        );
    }

    #[tokio::test]
    async fn r2_p1_01_slow_llm_failure_fallback_still_evaluates_dynamic_ejs() {
        let book = "SlowLlmFallbackBook";
        let failing_slow_llm = Arc::new(MockReconstructorLlmClient::new_delayed_err(
            "simulated slow upstream reconstructor failure",
            Duration::from_millis(120),
        ));
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_llm"
                }
            }),
            Some(failing_slow_llm.clone()),
        );
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    adaptive_retrieval_agent_enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("disable adaptive skip for slow failing LLM fallback test");
        harness
            .prompt_template_service
            .set_timeouts(Duration::from_millis(60), Duration::from_millis(60));

        let dynamic_entry = make_entry(
            book,
            1,
            "星穹密殿降级条文",
            &["星穹密殿"],
            "<% setvar('slow_llm_fallback_ok', 'yes'); %>星穹密殿降级条文：LLM 慢失败降级本地规划后仍正常求值。",
            false,
        );
        harness.wi_repo.put_book(book, vec![dynamic_entry]).await;
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-r2-p1-01-err" } }),
            json!({ "is_user": true, "mes": "请查阅星穹密殿的降级条文。" }),
        ];

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-r2-p1-01-err.jsonl".to_string(),
                }),
                stable_chat_id: "chat-r2-p1-01-err".to_string(),
                inline_preset: Some(simple_preset("你是星穹档案官。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_hard_token_cap: Some(4096),
                ..Default::default()
            })
            .await
            .expect("slow failing LLM fallback must still evaluate dynamic EJS");

        assert_eq!(
            failing_slow_llm.call_count(),
            1,
            "CompilerLlm must attempt the delayed reconstructor LLM once before local fallback"
        );
        assert_eq!(
            compiled.next_variables.get("slow_llm_fallback_ok"),
            Some(&json!("yes")),
            "dynamic EJS variable write must succeed after slow LLM failure fallback: {:?}",
            compiled.next_variables
        );
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("<scene_brief>")
                && tail_text.contains("星穹密殿降级条文：LLM 慢失败降级本地规划后仍正常求值。"),
            "fallback local plan must still evaluate dynamic EJS into <scene_brief>: {tail_text}"
        );
        assert!(
            compiled
                .provenance
                .template_trace
                .as_ref()
                .is_none_or(|t| t.errors.is_empty()),
            "template trace must record zero timeout errors on slow LLM fallback: {:?}",
            compiled.provenance.template_trace
        );
    }

    #[tokio::test]
    async fn r2_p1_02_evaluate_ejs_false_blocks_dynamic_branches_while_preserving_static_entries() {
        let settings = json!({
            "world_info_settings": {
                "world_info_compiler_mode": "compiler_local"
            },
            "extension_settings": {
                "regex": [{
                    "id": "r2-p1-02-wi-sigil",
                    "scriptName": "WorldInfo Sigil Rewrite",
                    "findRegex": "RAW_SIGIL",
                    "replaceString": "EXPANDED_SIGIL",
                    "trimStrings": [],
                    "placement": [RegexPlacement::WorldInfo.code()],
                    "disabled": false,
                    "markdownOnly": false,
                    "promptOnly": true,
                    "runOnEdit": false,
                    "substituteRegex": 0
                }]
            }
        });
        let harness = build_test_harness(settings, None);
        let book = "EjsDisabledBook";

        let mut static_entry = make_entry(
            book,
            1,
            "静态神殿铭文",
            &["神殿"],
            "致敬 {{user}}，神殿印记为 RAW_SIGIL。",
            false,
        );
        static_entry.sticky = Some(2);
        refresh_entry_derived_fields(&mut static_entry, false);

        let mut dynamic_entry = make_entry(
            book,
            2,
            "动态条件密文",
            &["神殿"],
            "<% if (getvar('secret_open')) { %>DYNAMIC_TRUE_SECRET<% setvar('dyn_should_not_run', 'yes'); %><% } else { %>DYNAMIC_FALSE_SECRET<% } %>",
            false,
        );
        dynamic_entry.sticky = Some(3);
        refresh_entry_derived_fields(&mut dynamic_entry, false);

        harness
            .wi_repo
            .put_book(book, vec![static_entry, dynamic_entry])
            .await;

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是神殿记述官。")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "读取神殿里的铭文和密文。"
                })]),
                user_name: Some("旅人艾伦".to_string()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                evaluate_ejs: false,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_hard_token_cap: Some(4096),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("compile with evaluate_ejs=false succeeds");

        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("<scene_brief>")
                && tail_text.contains("致敬 旅人艾伦，神殿印记为 EXPANDED_SIGIL。"),
            "static entry must still undergo macro + WorldInfo regex and enter <scene_brief>: {tail_text}"
        );
        assert!(
            !tail_text.contains("DYNAMIC_TRUE_SECRET")
                && !tail_text.contains("DYNAMIC_FALSE_SECRET")
                && !tail_text.contains("<%")
                && !tail_text.contains("%>"),
            "evaluate_ejs=false must strictly block dynamic branches and raw EJS tags: {tail_text}"
        );
        assert!(
            !compiled.next_variables.contains_key("dyn_should_not_run"),
            "blocked dynamic entry must produce zero variable side effects: {:?}",
            compiled.next_variables
        );
        assert_eq!(
            compiled
                .world_info
                .next_timed_state
                .sticky
                .get("EjsDisabledBook#1")
                .copied(),
            Some(2),
            "admitted static entry sticky timer must activate"
        );
        assert!(
            !compiled
                .world_info
                .next_timed_state
                .sticky
                .contains_key("EjsDisabledBook#2"),
            "blocked dynamic EJS entry sticky timer MUST NOT activate: {:?}",
            compiled.world_info.next_timed_state
        );
    }

    #[tokio::test]
    async fn r2_p1_03_named_outlet_and_brief_share_single_world_info_budget() {
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_budget": 5,
                    "world_info_budget_cap": 0,
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "SharedBudgetBook";

        // Named outlet (~80 tokens, non-exempt `ignore_budget == false`) consumes a substantial
        // share of the 200-token total WorldInfo budget before `<scene_brief>` planning runs.
        let hud_body = format!(
            "[HUD] 星港战备总览：{}",
            "外环防御护盾稳定运行、主航道信标频率校准正常、能源堆芯冷却回路处于绿色阈值。"
                .repeat(3)
        );
        let mut hud_outlet = make_entry(book, 1, "HUD Panel", &[], &hud_body, true);
        hud_outlet.position = 7;
        hud_outlet.outlet_name = "hud".to_string();
        hud_outlet.ignore_budget = false;
        refresh_entry_derived_fields(&mut hud_outlet, false);

        // High-priority concise entry fits inside `total_wi_budget - outlet_tokens`.
        let mut high_entry = make_entry(
            book,
            2,
            "星港核心指令",
            &["星港"],
            "星港核心指令：紧急状况下优先启动主闸门拦截协议。",
            false,
        );
        high_entry.display_order = 200;
        high_entry.sticky = Some(5);
        refresh_entry_derived_fields(&mut high_entry, false);

        // Low-priority entry would fit into 200 tokens if outlet were NOT deducted, but overflows
        // the shared 200-token total budget once outlet consumption is subtracted.
        let mut low_entry = make_entry(
            book,
            3,
            "星港旧仓库清单",
            &["星港"],
            &format!(
                "旧仓库清单：{}",
                "北岸三号船坞存放历年备用缆绳、漆桶、铁锚链节与退役巡逻艇检修账目。".repeat(3)
            ),
            false,
        );
        low_entry.display_order = 10;
        low_entry.sticky = Some(3);
        refresh_entry_derived_fields(&mut low_entry, false);

        let mut extra_low_entry = make_entry(
            book,
            4,
            "星港附录档案",
            &["星港"],
            &format!(
                "星港附录：{}",
                "南堤防波石块编号与季风潮位观测年表记录了近五十年的海平面波动细节。".repeat(3)
            ),
            false,
        );
        extra_low_entry.display_order = 5;
        extra_low_entry.sticky = Some(4);
        refresh_entry_derived_fields(&mut extra_low_entry, false);

        harness
            .wi_repo
            .put_book(
                book,
                vec![hud_outlet, high_entry, low_entry, extra_low_entry],
            )
            .await;

        let max_context = 4_000usize;
        let expected_total_wi_budget = ((max_context as f64) * 0.05).floor() as usize;
        assert_eq!(expected_total_wi_budget, 200);

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是星港指挥官。状态栏：{{outlet::hud}}")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "立即汇报星港的全部核心指令、仓库清单与附录档案。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(max_context),
                max_response_tokens: Some(400),
                ..Default::default()
            })
            .await
            .expect("compile with shared outlet + brief WorldInfo budget succeeds");

        let trace = compiled
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        let brief_tokens = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .map(|p| p.tokens)
            .unwrap_or(0);

        assert_eq!(
            trace.effective_token_budget, expected_total_wi_budget,
            "trace.effective_token_budget must reflect total_wi_budget ({expected_total_wi_budget})"
        );
        assert!(
            trace.used_tokens <= trace.effective_token_budget,
            "combined outlet + brief used_tokens ({}) must stay <= total_wi_budget ({})",
            trace.used_tokens,
            trace.effective_token_budget
        );
        assert!(
            brief_tokens > 0 && trace.used_tokens > brief_tokens,
            "trace.used_tokens ({}) must include both outlet and brief_tokens ({brief_tokens})",
            trace.used_tokens
        );
        assert!(
            trace
                .diagnostics
                .iter()
                .any(|d| d.contains("brief_budget=") && d.contains("total_wi_budget=200")),
            "diagnostics must record both brief_budget and total_wi_budget: {:?}",
            trace.diagnostics
        );

        let static_text = join_segment_texts(&compiled, 0..compiled.static_prefix_end_index);
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            static_text.contains("[HUD] 星港战备总览"),
            "named {{{{outlet::hud}}}} must render in StaticPrefix: {static_text}"
        );
        assert!(
            tail_text.contains("星港核心指令：紧急状况下优先启动主闸门拦截协议"),
            "high-priority entry should survive within remaining brief_budget: {tail_text}"
        );
        assert!(
            !tail_text.contains("旧仓库清单") && !tail_text.contains("季风潮位观测年表"),
            "low-priority entries exceeding shared outlet + brief budget must be evicted: {tail_text}"
        );
        assert_eq!(
            compiled
                .world_info
                .next_timed_state
                .sticky
                .get("SharedBudgetBook#2")
                .copied(),
            Some(5),
            "admitted high-priority entry sticky must activate"
        );
        assert!(
            !compiled
                .world_info
                .next_timed_state
                .sticky
                .contains_key("SharedBudgetBook#3")
                && !compiled
                    .world_info
                    .next_timed_state
                    .sticky
                    .contains_key("SharedBudgetBook#4"),
            "evicted low-priority entries MUST NOT activate sticky timers: {:?}",
            compiled.world_info.next_timed_state
        );
    }

    #[tokio::test]
    async fn r2_p2_01_dynamic_ejs_nested_macro_expands_exactly_once() {
        let settings = json!({
            "world_info_settings": {
                "world_info_compiler_mode": "compiler_local"
            },
            "extension_settings": {
                "regex": [{
                    "id": "r2-p2-01-wi-foo",
                    "scriptName": "Non-Idempotent WorldInfo Foo",
                    "findRegex": "foo",
                    "replaceString": "foo!",
                    "trimStrings": [],
                    "placement": [RegexPlacement::WorldInfo.code()],
                    "disabled": false,
                    "markdownOnly": false,
                    "promptOnly": true,
                    "runOnEdit": false,
                    "substituteRegex": 0
                }]
            }
        });
        let harness = build_test_harness(settings, None);
        let book = "NestedMacroBook";

        let static_entry = make_entry(
            book,
            1,
            "静态嵌套宏条目",
            &["档案"],
            "静态记录：{{getvar::nested}} foo。",
            false,
        );
        let dynamic_entry = make_entry(
            book,
            2,
            "动态嵌套宏条目",
            &["档案"],
            "<% /* dynamic */ %>动态记录：{{getvar::nested}} foo。",
            false,
        );
        harness
            .wi_repo
            .put_book(book, vec![static_entry, dynamic_entry])
            .await;

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset(
                    "你是档案管理员。<% setvar('nested', '{{char}}'); %>",
                )),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "查询静态和动态档案记录。"
                })]),
                active_character_name: Some("Seraphina".to_string()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(16_384),
                max_response_tokens: Some(512),
                world_info_hard_token_cap: Some(4096),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("nested macro single-expansion compile succeeds");

        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("静态记录：{{char}} foo!。"),
            "static entry must expand nested macro once (leaving literal {{{{char}}}}) and apply regex once: {tail_text}"
        );
        assert!(
            tail_text.contains("动态记录：{{char}} foo!。"),
            "dynamic EJS entry must expand nested macro strictly once (leaving literal {{{{char}}}}) and apply regex once: {tail_text}"
        );
        assert!(
            !tail_text.contains("Seraphina"),
            "dynamic EJS entry MUST NOT double-expand literal {{{{char}}}} into character name: {tail_text}"
        );
        assert!(
            !tail_text.contains("foo!!"),
            "non-idempotent WorldInfo regex MUST NOT run twice: {tail_text}"
        );
    }

    #[tokio::test]
    async fn r2_p2_02_tokenizer_error_fallback_logs_diagnostic_and_enforces_conservative_budget() {
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "TokenizerFallbackBook";

        let mut high_entry = make_entry(
            book,
            1,
            "高优核心条款",
            &["熔炉"],
            "高优条款：熔炉主阀必须在压力表超过红线时立即开启泄压通道。",
            false,
        );
        high_entry.display_order = 200;
        high_entry.sticky = Some(4);
        refresh_entry_derived_fields(&mut high_entry, false);

        let mut low_entry = make_entry(
            book,
            2,
            "低优补充条款",
            &["熔炉"],
            "补充说明：备用冷凝池每季度需清理一次沉积水垢并核对阀门密封垫圈老化程度。",
            false,
        );
        low_entry.display_order = 10;
        low_entry.sticky = Some(3);
        refresh_entry_derived_fields(&mut low_entry, false);

        harness
            .wi_repo
            .put_book(book, vec![high_entry, low_entry])
            .await;

        let make_req = |hard_cap: usize| CompileChatContextInput {
            inline_preset: Some(simple_preset("你是炼金技师。")),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "汇报熔炉的所有核心条款和补充条款。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            max_context: Some(16_384),
            max_response_tokens: Some(512),
            world_info_budget_pct: Some(0.5),
            world_info_hard_token_cap: Some(hard_cap),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        // Measure exact token count of the two-entry brief when the real tokenizer succeeds.
        let wide_ok = harness
            .compiler
            .compile_chat_context(make_req(2048))
            .await
            .expect("wide baseline compile succeeds");
        let both_tokens = wide_ok
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .map(|p| p.tokens)
            .expect("scene_brief piece present in baseline");
        let conservative_both = both_tokens.saturating_mul(115).div_ceil(100);
        assert!(
            conservative_both > both_tokens + 2,
            "baseline brief ({both_tokens} tok) must have clear 15% margin gap ({conservative_both})"
        );

        // Pick a tight budget where exact counting fits BOTH entries, while the 15% conservative
        // fallback margin forces eviction of the low-priority entry.
        let tight_budget = both_tokens + 2;
        let exact_tight = harness
            .compiler
            .compile_chat_context(make_req(tight_budget))
            .await
            .expect("exact tokenizer tight compile succeeds");
        let exact_tail = join_segment_texts(
            &exact_tight,
            exact_tight.history_end_index..exact_tight.messages.len(),
        );
        assert!(
            exact_tail.contains("熔炉主阀必须在压力表超过红线时立即开启泄压通道")
                && exact_tail.contains("备用冷凝池每季度需清理一次沉积水垢"),
            "with working tokenizer, both entries must fit within tight_budget ({tight_budget}): {exact_tail}"
        );
        assert!(
            !exact_tight
                .provenance
                .world_info_trace
                .as_ref()
                .expect("trace")
                .diagnostics
                .iter()
                .any(|d| d.contains("tokenizer_unavailable_fallback")),
            "working tokenizer must not log tokenizer_unavailable_fallback"
        );

        // Now force tokenizer failure and rerun under the exact same tight budget.
        harness.basic_repos.set_fail_tokenizer(true);
        let fallback_tight = harness
            .compiler
            .compile_chat_context(make_req(tight_budget))
            .await
            .expect("tokenizer fallback compile succeeds safely");

        let trace = fallback_tight
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        assert!(
            trace
                .diagnostics
                .iter()
                .any(|d| d.contains("tokenizer_unavailable_fallback")),
            "tokenizer failure must log tokenizer_unavailable_fallback diagnostic: {:?}",
            trace.diagnostics
        );
        assert_eq!(trace.effective_token_budget, tight_budget);
        assert!(
            trace.used_tokens <= tight_budget,
            "conservative fallback used_tokens ({}) must stay <= tight_budget ({tight_budget})",
            trace.used_tokens
        );

        let fallback_tail = join_segment_texts(
            &fallback_tight,
            fallback_tight.history_end_index..fallback_tight.messages.len(),
        );
        assert!(
            fallback_tail.contains("熔炉主阀必须在压力表超过红线时立即开启泄压通道"),
            "high-priority entry must survive under conservative 15% budget: {fallback_tail}"
        );
        assert!(
            !fallback_tail.contains("备用冷凝池每季度需清理一次沉积水垢"),
            "low-priority entry must be evicted when 15% conservative fallback margin exceeds tight_budget ({tight_budget}): {fallback_tail}"
        );
        assert_eq!(
            fallback_tight
                .world_info
                .next_timed_state
                .sticky
                .get("TokenizerFallbackBook#1")
                .copied(),
            Some(4)
        );
        assert!(
            !fallback_tight
                .world_info
                .next_timed_state
                .sticky
                .contains_key("TokenizerFallbackBook#2"),
            "evicted entry sticky timer must not activate under tokenizer fallback: {:?}",
            fallback_tight.world_info.next_timed_state
        );
    }

    #[tokio::test]
    async fn r2_p2_03_stale_v5_dynamic_ir_recompiles_automatically_in_live_compile_chat_context() {
        const { assert!(WORLD_IR_VERSION >= 6) };

        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "StaleV5LiveBook";
        let raw_content = format!(
            "寒霜秘库位于北境雪原深处。\n\
             <% if (getvar('vault_unlocked')) {{ %>\n\
             ## 秘库内室\n{}秘库内室藏有霜银圣杯「V5_LIVE_BRANCH_A」。\n\
             <% }} else {{ %>\n\
             ## 封锁警报\n{}秘库入口已触发永冻封锁「V5_LIVE_BRANCH_B」。\n\
             <% }} %>",
            "古老冰壁上铭刻着第一纪元的星辰符文与封印阵列。".repeat(3),
            "寒霜守卫会在任何擅闯者踏入石阶时瞬间苏醒并发动攻击。".repeat(3),
        );
        let entry = make_entry(
            book,
            960,
            "寒霜秘库",
            &["寒霜秘库", "秘库"],
            &raw_content,
            false,
        );
        let leaked_v5_summary = "LEAKED_V5_SUMMARY: 秘库内室藏有霜银圣杯「V5_LIVE_BRANCH_A」 / 秘库入口已触发永冻封锁「V5_LIVE_BRANCH_B」";

        harness.wi_repo.put_book(book, vec![entry.clone()]).await;

        // Pre-seed a stale `ir_version = 5` record whose sha/fingerprint/revision all match the
        // live entry so ONLY the IR version bump to `WORLD_IR_VERSION` (6) triggers recompilation.
        let stale_v5_bundle = CompiledEntryBundle {
            entry: CompiledEntryRecord {
                book_name: book.to_string(),
                uid: 960,
                content_sha256: entry.content_sha256.clone(),
                input_fingerprint: compute_entry_compile_fingerprint(&entry),
                ir_version: 5,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                compiler_mode: CompilerSourceMode::LocalHeuristic,
                core_card: leaked_v5_summary.to_string(),
                disambiguation_hints: vec!["霜银圣杯".to_string()],
                guarded_external_predicate: None,
                requires_runtime_eval: true,
                compiled_at_ms: entry.updated_at_ms + 5_000,
            },
            units: vec![CompiledUnit {
                unit_id: format!("{book}#960#u00:core"),
                book_name: book.to_string(),
                uid: 960,
                content_sha256: entry.content_sha256.clone(),
                unit_kind: UnitKind::EntityFacet,
                facet: "core".to_string(),
                domain_slot: "entity:core".to_string(),
                exclusive_group: String::new(),
                title: "寒霜秘库 · 秘库内室".to_string(),
                compact_text: leaked_v5_summary.to_string(),
                activation_condition: "提及寒霜秘库时触发".to_string(),
                termination_condition: String::new(),
                trigger_intents: vec!["寒霜秘库".to_string(), "霜银圣杯".to_string()],
                byte_start: 0,
                byte_end: raw_content.len(),
                token_count: entry.token_count,
                requires_runtime_eval: false,
            }],
            triples: Vec::new(),
        };
        let stale_manifest = CompiledBookManifest {
            book_name: book.to_string(),
            book_revision: 1,
            book_role: "lore".to_string(),
            domain_summary: "旧版 v5 缓存".to_string(),
            skill_slots: Vec::new(),
            entity_count: 1,
            compiled_entry_count: 1,
            updated_at_ms: entry.updated_at_ms + 5_000,
        };
        harness
            .compiler_repo
            .upsert_compiled_book_bundles(vec![stale_v5_bundle], Some(stale_manifest))
            .await
            .expect("seed stale v5 IR");

        let make_req = |vault_unlocked: bool| CompileChatContextInput {
            inline_preset: Some(simple_preset(&format!(
                "你是秘库书记官。<% setvar('vault_unlocked', {vault_unlocked}); %>"
            ))),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "寒霜秘库现在是什么状态？"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            max_context: Some(16_384),
            max_response_tokens: Some(512),
            world_info_hard_token_cap: Some(4096),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        let locked = harness
            .compiler
            .compile_chat_context(make_req(false))
            .await
            .expect("live compile with stale v5 IR succeeds");

        let persisted = harness
            .compiler_repo
            .list_compiled_entries(&[book.to_string()])
            .await
            .expect("list persisted entries");
        assert_eq!(persisted.len(), 1);
        assert_eq!(
            persisted[0].ir_version, WORLD_IR_VERSION,
            "stale v5 IR must automatically recompile to WORLD_IR_VERSION ({WORLD_IR_VERSION})"
        );
        assert!(
            persisted[0].requires_runtime_eval,
            "recompiled dynamic EJS entry must preserve requires_runtime_eval=true"
        );
        assert!(
            !persisted[0].core_card.contains("LEAKED_V5_SUMMARY")
                && !persisted[0].core_card.contains("V5_LIVE_BRANCH_A")
                && !persisted[0].core_card.contains("V5_LIVE_BRANCH_B"),
            "recompiled v6 core_card must eliminate stale v5 leaked branch summaries: {}",
            persisted[0].core_card
        );

        let locked_tail =
            join_segment_texts(&locked, locked.history_end_index..locked.messages.len());
        assert!(
            locked_tail.contains("V5_LIVE_BRANCH_B"),
            "vault_unlocked=false must render live else branch: {locked_tail}"
        );
        assert!(
            !locked_tail.contains("V5_LIVE_BRANCH_A") && !locked_tail.contains("LEAKED_V5_SUMMARY"),
            "vault_unlocked=false must never leak stale v5 summary or inactive branch: {locked_tail}"
        );

        let unlocked = harness
            .compiler
            .compile_chat_context(make_req(true))
            .await
            .expect("second live compile with vault_unlocked=true succeeds");
        let unlocked_tail = join_segment_texts(
            &unlocked,
            unlocked.history_end_index..unlocked.messages.len(),
        );
        assert!(
            unlocked_tail.contains("V5_LIVE_BRANCH_A"),
            "vault_unlocked=true must render live then branch: {unlocked_tail}"
        );
        assert!(
            !unlocked_tail.contains("V5_LIVE_BRANCH_B")
                && !unlocked_tail.contains("LEAKED_V5_SUMMARY"),
            "vault_unlocked=true must never leak stale v5 summary or inactive else branch: {unlocked_tail}"
        );
    }

    #[tokio::test]
    async fn r3_p1_01_exempt_outlet_near_safety_ceiling_caps_compiler_brief_and_rolls_back_evicted_dynamic()
     {
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_budget": 25,
                    "world_info_budget_cap": 1000,
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "SafetyCeilingOutletBook";
        let max_context = 4_000usize;
        let expected_safety_ceiling = ((max_context as f64) * 0.50).floor() as usize;
        assert_eq!(expected_safety_ceiling, 2_000);

        // Build a large `ignore_budget = true` named outlet consuming ~1_900 tokens, leaving
        // ~100 tokens below the 50% `safety_ceiling` (2_000) while `total_wi_budget` is 1_000
        // and `remaining_context_tokens` is > 1_500.
        let mut protocol_body = String::from("[PROTOCOL] 星港战时应急总纲：");
        while estimate_tokens_fast(&protocol_body) < 1_890 {
            protocol_body.push_str("外环防御护盾与主航道拦截阵列按红级响应序列维持满载运转。");
        }
        let outlet_tokens = estimate_tokens_fast(&protocol_body);
        assert!(
            (1_890..=1_920).contains(&outlet_tokens),
            "exempt outlet should sit just below safety_ceiling (2_000), got {outlet_tokens}"
        );
        let expected_remaining_safety = expected_safety_ceiling - outlet_tokens;

        let mut exempt_outlet = make_entry(book, 1, "Mega Protocol", &[], &protocol_body, true);
        exempt_outlet.position = 7;
        exempt_outlet.outlet_name = "protocol".to_string();
        exempt_outlet.ignore_budget = true;
        refresh_entry_derived_fields(&mut exempt_outlet, false);

        // High-priority concise static entry fits comfortably inside the remaining safety headroom.
        let mut static_entry = make_entry(
            book,
            2,
            "星港铁律",
            &["星港"],
            "星港铁律：护盾失压时立刻封锁主闸门。",
            false,
        );
        static_entry.display_order = 200;
        static_entry.sticky = Some(5);
        refresh_entry_derived_fields(&mut static_entry, false);

        // Lower-priority dynamic EJS entry (with `setvar` + `sticky`) easily fits into the
        // 1_000-token `total_wi_budget` if `safety_ceiling` were ignored, but overflows the
        // remaining safety headroom and MUST be evicted with full transaction rollback.
        let dynamic_body = format!(
            "<% setvar('r3_p1_01_evicted_flag', 'leaked'); %>星港动态补给清单：{}",
            "二号干船坞储备应急冷却液、高能电容模块与外舱装甲焊接备件并逐小时巡检压力阀。"
                .repeat(4)
        );
        let mut dynamic_entry =
            make_entry(book, 3, "星港动态补给", &["星港"], &dynamic_body, false);
        dynamic_entry.display_order = 10;
        dynamic_entry.sticky = Some(4);
        refresh_entry_derived_fields(&mut dynamic_entry, false);

        harness
            .wi_repo
            .put_book(book, vec![exempt_outlet, static_entry, dynamic_entry])
            .await;

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是星港防务官。协议：{{outlet::protocol}}")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "立即汇报星港铁律以及星港动态补给清单。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(max_context),
                max_response_tokens: Some(400),
                ..Default::default()
            })
            .await
            .expect("compile with large exempt outlet near safety_ceiling succeeds");

        let trace = compiled
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        let brief_tokens = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .map(|p| p.tokens)
            .unwrap_or(0);

        let safety_cap = trace.safety_ceiling.max(trace.effective_token_budget);
        assert_eq!(trace.safety_ceiling, expected_safety_ceiling);
        assert!(
            trace.used_tokens <= safety_cap,
            "world_info_trace.used_tokens ({}) must stay <= safety_ceiling.max(effective_token_budget) ({safety_cap})",
            trace.used_tokens
        );
        assert!(
            brief_tokens > 0 && brief_tokens <= expected_remaining_safety,
            "scene_brief tokens ({brief_tokens}) must fit strictly within remaining safety headroom ({expected_remaining_safety})"
        );
        assert!(
            trace
                .diagnostics
                .iter()
                .any(|d| d.contains(&format!("brief_budget={expected_remaining_safety}"))),
            "diagnostics must show brief_budget capped to remaining safety headroom ({expected_remaining_safety}): {:?}",
            trace.diagnostics
        );

        let static_text = join_segment_texts(&compiled, 0..compiled.static_prefix_end_index);
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            static_text.contains("[PROTOCOL] 星港战时应急总纲"),
            "exempt named outlet must render in StaticPrefix: {static_text}"
        );
        assert!(
            tail_text.contains("星港铁律：护盾失压时立刻封锁主闸门"),
            "high-priority static entry must survive inside remaining safety headroom: {tail_text}"
        );
        assert!(
            !tail_text.contains("星港动态补给清单")
                && !tail_text.contains("二号干船坞储备应急冷却液"),
            "dynamic EJS entry exceeding remaining safety headroom must be evicted: {tail_text}"
        );
        assert!(
            !compiled
                .next_variables
                .contains_key("r3_p1_01_evicted_flag"),
            "evicted dynamic EJS entry MUST roll back all setvar writes: {:?}",
            compiled.next_variables
        );
        assert_eq!(
            compiled
                .world_info
                .next_timed_state
                .sticky
                .get("SafetyCeilingOutletBook#2")
                .copied(),
            Some(5),
            "admitted static entry sticky timer must activate"
        );
        assert!(
            !compiled
                .world_info
                .next_timed_state
                .sticky
                .contains_key("SafetyCeilingOutletBook#3"),
            "evicted dynamic entry MUST NOT activate next_timed_state.sticky: {:?}",
            compiled.world_info.next_timed_state
        );
    }

    #[tokio::test]
    async fn r3_p2_01_tokenizer_ok_with_fallback_true_logs_diagnostic_and_enforces_conservative_margin()
     {
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "TokenizerOkFallbackBook";

        let mut high_entry = make_entry(
            book,
            1,
            "反应堆核心准则",
            &["反应堆"],
            "核心准则：反应堆堆芯温度超过警戒线时必须立即插入全部控制棒。",
            false,
        );
        high_entry.display_order = 200;
        high_entry.sticky = Some(5);
        refresh_entry_derived_fields(&mut high_entry, false);

        let mut low_entry = make_entry(
            book,
            2,
            "反应堆例行巡检",
            &["反应堆"],
            "例行巡检：冷却塔外环管路每两周检查一次焊缝疲劳并登记压力表校准数值。",
            false,
        );
        low_entry.display_order = 10;
        low_entry.sticky = Some(3);
        refresh_entry_derived_fields(&mut low_entry, false);

        harness
            .wi_repo
            .put_book(book, vec![high_entry, low_entry])
            .await;

        let make_req = |hard_cap: usize| CompileChatContextInput {
            inline_preset: Some(simple_preset("你是反应堆值班工程师。")),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "汇报反应堆的核心准则与例行巡检要求。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            max_context: Some(16_384),
            max_response_tokens: Some(512),
            world_info_budget_pct: Some(0.5),
            world_info_hard_token_cap: Some(hard_cap),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        // Measure exact brief token count with `fallback == false`.
        let wide_ok = harness
            .compiler
            .compile_chat_context(make_req(2048))
            .await
            .expect("wide baseline compile succeeds");
        let both_tokens = wide_ok
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .map(|p| p.tokens)
            .expect("scene_brief piece present in baseline");
        let conservative_both = both_tokens.saturating_mul(115).div_ceil(100);
        assert!(
            conservative_both > both_tokens + 2,
            "baseline brief ({both_tokens} tok) must have clear 15% margin gap ({conservative_both})"
        );

        // Pick a tight budget where exact `count` fits (`both_tokens <= tight_budget`) while
        // the 15% conservative fallback margin overflows (`ceil(both_tokens * 1.15) > tight_budget`).
        let tight_budget = both_tokens + 2;
        assert!(tight_budget < conservative_both);

        let exact_tight = harness
            .compiler
            .compile_chat_context(make_req(tight_budget))
            .await
            .expect("exact tokenizer tight compile succeeds");
        let exact_tail = join_segment_texts(
            &exact_tight,
            exact_tight.history_end_index..exact_tight.messages.len(),
        );
        assert!(
            exact_tail.contains("反应堆堆芯温度超过警戒线时必须立即插入全部控制棒")
                && exact_tail.contains("冷却塔外环管路每两周检查一次焊缝疲劳"),
            "with fallback=false, both entries must fit within tight_budget ({tight_budget}): {exact_tail}"
        );
        assert!(
            !exact_tight
                .provenance
                .world_info_trace
                .as_ref()
                .expect("trace")
                .diagnostics
                .iter()
                .any(|d| d.contains("tokenizer_unavailable_fallback")),
            "exact tokenizer (fallback=false) must not log tokenizer_unavailable_fallback"
        );

        // Switch tokenizer mock to succeed with `Ok(..., fallback: true)` (fail_tokenizer stays false).
        harness.basic_repos.set_fallback_tokenizer(true);
        let (_, direct_fallback) = harness
            .compiler
            .count_tokens_detailed("gpt-4o", "反应堆测试")
            .await;
        assert!(
            direct_fallback,
            "count_tokens_detailed must propagate Ok(res.fallback == true)"
        );

        let fallback_ok_tight = harness
            .compiler
            .compile_chat_context(make_req(tight_budget))
            .await
            .expect("tokenizer Ok(fallback=true) tight compile succeeds");

        let trace = fallback_ok_tight
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        assert!(
            trace
                .diagnostics
                .iter()
                .any(|d| d.contains("tokenizer_unavailable_fallback")),
            "tokenizer Ok(fallback=true) must log tokenizer_unavailable_fallback diagnostic: {:?}",
            trace.diagnostics
        );
        assert_eq!(trace.effective_token_budget, tight_budget);
        assert!(
            trace.used_tokens <= tight_budget,
            "conservative 15% fallback margin must keep used_tokens ({}) <= tight_budget ({tight_budget})",
            trace.used_tokens
        );

        let fallback_tail = join_segment_texts(
            &fallback_ok_tight,
            fallback_ok_tight.history_end_index..fallback_ok_tight.messages.len(),
        );
        assert!(
            fallback_tail.contains("反应堆堆芯温度超过警戒线时必须立即插入全部控制棒"),
            "high-priority entry must survive under conservative 15% fallback margin: {fallback_tail}"
        );
        assert!(
            !fallback_tail.contains("冷却塔外环管路每两周检查一次焊缝疲劳"),
            "low-priority entry must be evicted when Ok(fallback=true) applies 15% conservative margin over tight_budget ({tight_budget}): {fallback_tail}"
        );
        assert_eq!(
            fallback_ok_tight
                .world_info
                .next_timed_state
                .sticky
                .get("TokenizerOkFallbackBook#1")
                .copied(),
            Some(5)
        );
        assert!(
            !fallback_ok_tight
                .world_info
                .next_timed_state
                .sticky
                .contains_key("TokenizerOkFallbackBook#2"),
            "evicted entry sticky timer must not activate when Ok(fallback=true) triggers shrink: {:?}",
            fallback_ok_tight.world_info.next_timed_state
        );
    }

    fn build_long_chat_history_messages(
        turns: usize,
        filler_repeats: usize,
        final_user_msg: &str,
    ) -> (Vec<Value>, usize) {
        let mut messages = Vec::with_capacity(turns * 2 + 1);
        let mut raw_history_tokens = 0usize;
        for turn in 1..=turns {
            let user_text = format!(
                "回合 #{turn} 玩家行动：沿着雾气弥漫的石阶巡视旧城墙、检查哨塔补给账册并向守卫打听商队行踪。"
            )
            .repeat(filler_repeats);
            let assistant_text = format!(
                "回合 #{turn} 旁白记录：城墙火把在夜风中摇曳，守卫核对通行印鉴后详细汇报了南门货车、城防换岗与仓库库存情况。"
            )
            .repeat(filler_repeats);
            raw_history_tokens += estimate_tokens_fast(&user_text);
            raw_history_tokens += estimate_tokens_fast(&assistant_text);
            messages.push(json!({ "is_user": true, "mes": user_text }));
            messages.push(json!({ "is_user": false, "mes": assistant_text }));
        }
        raw_history_tokens += estimate_tokens_fast(final_user_msg);
        messages.push(json!({ "is_user": true, "mes": final_user_msg }));
        (messages, raw_history_tokens)
    }

    async fn assert_long_chat_joint_budget_activation_matrix(
        max_context: usize,
        max_response_tokens: usize,
        turns: usize,
        filler_repeats: usize,
    ) {
        use tt_contracts::context_compiler::ForcedWorldInfoEntryDto;

        let final_user_msg = "查看银门。";
        let (messages, raw_history_tokens) =
            build_long_chat_history_messages(turns, filler_repeats, final_user_msg);
        assert!(
            raw_history_tokens > max_context,
            "test fixture untrimmed history ({raw_history_tokens} tok) must strictly exceed window ({max_context} tok)"
        );

        let scenarios: [(&str, WorldEntry, Vec<ForcedWorldInfoEntryDto>); 3] = [
            (
                "green_light_keyword",
                make_entry(
                    "SilverGateGreenBook",
                    1,
                    "银门密令-绿灯",
                    &["银门"],
                    "银门开启的唯一口令是紫藤花。",
                    false,
                ),
                Vec::new(),
            ),
            (
                "blue_light_constant",
                make_entry(
                    "SilverGateBlueBook",
                    2,
                    "银门密令-蓝灯",
                    &[],
                    "银门开启的唯一口令是紫藤花。",
                    true,
                ),
                Vec::new(),
            ),
            (
                "forced_activation",
                make_entry(
                    "SilverGateForcedBook",
                    3,
                    "银门密令-强制激活",
                    &["绝不会出现的触发词"],
                    "银门开启的唯一口令是紫藤花。",
                    false,
                ),
                vec![ForcedWorldInfoEntryDto {
                    world: "SilverGateForcedBook".to_string(),
                    uid: "3".to_string(),
                }],
            ),
        ];

        for (label, entry, forced_refs) in scenarios {
            let book = entry.book_name.clone();
            let harness = build_test_harness(json!({}), None);
            harness.wi_repo.put_book(&book, vec![entry]).await;

            let compiled = harness
                .compiler
                .compile_chat_context(CompileChatContextInput {
                    inline_preset: Some(simple_preset("你是守门史官。")),
                    inline_messages: Some(messages.clone()),
                    extra_world_books: vec![(WorldBookScope::Global, book.clone())],
                    forced_world_info_refs: forced_refs,
                    include_world_info: true,
                    max_context: Some(max_context),
                    max_response_tokens: Some(max_response_tokens),
                    world_info_budget_pct: Some(0.25),
                    world_info_hard_token_cap: Some(2048),
                    world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                    ..Default::default()
                })
                .await
                .unwrap_or_else(|err| {
                    panic!(
                        "[{label}] compile_chat_context must succeed in {max_context} window: {err}"
                    )
                });

            let history_text = join_segment_texts(
                &compiled,
                compiled.static_prefix_end_index..compiled.history_end_index,
            );
            let tail_text = join_segment_texts(
                &compiled,
                compiled.history_end_index..compiled.messages.len(),
            );

            assert!(
                tail_text.contains("<scene_brief>") && tail_text.contains("紫藤花"),
                "[{label}] <scene_brief> must inject 紫藤花 even when untrimmed history exceeds {max_context} tok; tail={tail_text}"
            );
            assert!(
                history_text.contains(final_user_msg),
                "[{label}] latest user message `{final_user_msg}` must be preserved in Segment 2"
            );
            assert!(
                !history_text.contains("回合 #1 "),
                "[{label}] oldest history turn #1 must be evicted to respect {max_context} window"
            );
            assert!(
                compiled.provenance.total_tokens + max_response_tokens <= max_context,
                "[{label}] final total_tokens ({}) + response ({max_response_tokens}) must stay <= {max_context}",
                compiled.provenance.total_tokens
            );

            let trace = compiled
                .provenance
                .world_info_trace
                .as_ref()
                .expect("world_info_trace present");
            assert!(
                trace
                    .diagnostics
                    .iter()
                    .any(|d| d.starts_with("world_compiler:") && d.contains("joint_available=")),
                "[{label}] world_compiler diagnostic must record joint_available=: {:?}",
                trace.diagnostics
            );
            assert!(
                !trace
                    .diagnostics
                    .iter()
                    .any(|d| d.starts_with("world_compiler:") && d.contains("joint_available=0 ")),
                "[{label}] joint_available must be non-zero in {max_context} window: {:?}",
                trace.diagnostics
            );
        }
    }

    #[tokio::test]
    async fn joint_budget_2k_window_20_turns_preserves_world_info_and_latest_turn_within_budget() {
        assert_long_chat_joint_budget_activation_matrix(2_048, 256, 20, 2).await;
    }

    #[tokio::test]
    async fn joint_budget_8k_window_80_turns_preserves_green_blue_and_forced_world_info() {
        assert_long_chat_joint_budget_activation_matrix(8_192, 512, 80, 2).await;
    }

    #[tokio::test]
    async fn joint_budget_oversized_latest_user_turn_never_evicts_latest_or_errors() {
        let harness = build_test_harness(json!({}), None);
        let book = "SilverGateLargeLatest";
        harness
            .wi_repo
            .put_book(
                book,
                vec![make_entry(
                    book,
                    1,
                    "银门密令",
                    &["银门"],
                    "银门开启的唯一口令是紫藤花。",
                    false,
                )],
            )
            .await;

        // Build 10 old turns + one huge ~1,100-token latest user turn inside a 2,048 window.
        let latest_turn = format!(
            "查看银门。以下是我在旧塔逐层记录的符文拓片细节与长篇勘察日志：{}",
            "东侧回廊石壁刻有星辰刻度与旧王朝历法符号，地面残存银灰粉末与焦痕。".repeat(28)
        );
        let latest_tokens = estimate_tokens_fast(&latest_turn);
        assert!(
            (900..1_400).contains(&latest_tokens),
            "latest turn should occupy ~1,000-1,300 tokens, got {latest_tokens}"
        );
        let (messages, raw_history_tokens) = build_long_chat_history_messages(10, 2, &latest_turn);
        assert!(raw_history_tokens > 2_048);

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是守门史官。")),
                inline_messages: Some(messages),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(2_048),
                max_response_tokens: Some(256),
                world_info_budget_pct: Some(0.25),
                world_info_hard_token_cap: Some(2048),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("oversized latest turn must not cause ValidationError");

        let history_text = join_segment_texts(
            &compiled,
            compiled.static_prefix_end_index..compiled.history_end_index,
        );
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            history_text.contains("查看银门。以下是我在旧塔逐层记录的符文拓片细节"),
            "huge latest user turn must be preserved without eviction"
        );
        assert!(
            !history_text.contains("回合 #1 "),
            "oldest history turn must be evicted"
        );
        assert!(
            tail_text.contains("紫藤花"),
            "world info must still inject into safe headroom beyond huge latest turn: {tail_text}"
        );
        assert!(
            compiled.provenance.total_tokens + 256 <= 2_048,
            "final total_tokens ({}) + response (256) must stay <= 2048",
            compiled.provenance.total_tokens
        );
    }

    #[tokio::test]
    async fn joint_budget_reserves_post_wi_dynamic_injects_anchors_and_gen_prompts_preserving_latest_turn()
     {
        use tt_domain::models::chat_state::{PersistentInject, SceneWorkingSet};

        let harness = build_test_harness(json!({}), None);
        let book = "CodexP101PostWiBook";

        // Multiple sizeable matched entries so WorldCompiler would eagerly consume whatever
        // headroom it is given; without reserving post-WI tail overheads first, the brief would
        // overshoot `max_prompt_tokens` and force `enforce_history_token_budget` to evict the
        // latest user turn.
        let mut entries: Vec<WorldEntry> = (1..=6)
            .map(|idx| {
                let mut e = make_entry(
                    book,
                    idx,
                    &format!("银门密卷第{idx}篇"),
                    &["银门"],
                    &format!(
                        "银门密卷第{idx}篇：唯独紫藤花纹印信可解除第{idx}重星银锁链，{}",
                        "北塔守望者需在午夜钟声响起前核验潮汐刻度、铭文拓片与密道风压。".repeat(3)
                    ),
                    false,
                );
                e.display_order = 200 - idx * 10;
                refresh_entry_derived_fields(&mut e, false);
                e
            })
            .collect();

        // Also include a disabled WorldInfo `@INJECT pos=-1` entry to verify its tokens are
        // reserved before WorldCompiler runs and its final message order stays after `<scene_brief>`.
        let mut wi_inject = make_entry(
            book,
            99,
            "后置契约 @INJECT role=system pos=-1",
            &[],
            "WI_INJECT_SENTINEL_P1_01：严格保持古典叙事腔调并避免剧透后续章节。",
            false,
        );
        wi_inject.disabled = true;
        refresh_entry_derived_fields(&mut wi_inject, false);
        entries.push(wi_inject);
        harness.wi_repo.put_book(book, entries).await;

        let stable_chat_id = "chat-codex-p1-01-post-wi";
        let state_id = "state-p1-01-v1";
        let workspace_key = chat_workspace_key("character", stable_chat_id);

        let mut branch_state = ChatStateVersion::empty_root(workspace_key, 1_700_000_000_000);
        branch_state.state_id = state_id.to_string();
        branch_state.scene_working_set = SceneWorkingSet {
            active_anchors: vec![
                "ANCHOR_P1_01_LOCATION：银月塔顶星象回廊（暴雨夜）".to_string(),
                "ANCHOR_P1_01_OBJECTIVE：验证银门第二道暗锁并保存火种".to_string(),
            ],
            persistent_injects: vec![PersistentInject {
                id: "dyn_rule_p1_01".to_string(),
                content:
                    "DYN_INJECT_P1_01：本场景禁止跳过守门人盘问流程，且必须描述潮声与灯火变化。"
                        .repeat(2),
                priority: 10,
                role: "system".to_string(),
                static_prefix: false,
            }],
            ..Default::default()
        };
        harness.basic_repos.put_chat_state(branch_state).await;

        // 20 old turns far exceeding the tight 1,280-token window, followed by a substantial
        // latest user turn (~260 tokens) carrying the branch state pointer.
        let latest_user_text = format!(
            "LATEST_USER_TURN_P1_01：我举起银灯走近银门，逐一核对门楣上残存的星象刻痕与守门人留下的暗语提示：{}",
            "左侧浮雕描绘潮汐退去后的古港石阶，右侧浮雕则铭刻着紫藤花徽记与三枚倒悬星辰。"
                .repeat(5)
        );
        let (mut messages, raw_history_tokens) =
            build_long_chat_history_messages(20, 2, &latest_user_text);
        assert!(
            raw_history_tokens > 2_000,
            "20-turn untrimmed history should exceed tight window, got {raw_history_tokens}"
        );
        if let Some(last) = messages.last_mut() {
            last["extra"] = json!({
                "tauritavern": {
                    "stateId": state_id
                }
            });
        }

        // Preset with both StaticPrefix main prompt and an EphemeralTail preset prompt after chatHistory.
        let preset_with_tail = json!({
            "prompts": [
                {
                    "identifier": "main",
                    "name": "Main System",
                    "role": "system",
                    "content": "你是银月塔守门史官，负责精确维系世界观连贯性与场景细节。",
                    "enabled": true
                },
                { "identifier": "chatHistory", "marker": true, "enabled": true },
                {
                    "identifier": "tail_style_guard",
                    "name": "Tail Style Guard",
                    "role": "system",
                    "content": "PRESET_TAIL_P1_01：回复前确认当前场景锚点并维持紧凑节奏。",
                    "enabled": true
                }
            ],
            "prompt_order": [{
                "character_id": 100001,
                "order": [
                    { "identifier": "main", "enabled": true },
                    { "identifier": "chatHistory", "enabled": true },
                    { "identifier": "tail_style_guard", "enabled": true }
                ]
            }]
        });

        let max_context = 1_280usize;
        let max_response_tokens = 128usize;
        let tool_token_overhead = 64usize;

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                stable_chat_id: stable_chat_id.to_string(),
                inline_preset: Some(preset_with_tail),
                inline_messages: Some(messages),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(max_context),
                max_response_tokens: Some(max_response_tokens),
                tool_token_overhead,
                world_info_budget_pct: Some(1.0),
                world_info_hard_token_cap: Some(2_048),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                prompt_bias: Some("GEN_PROMPT_BIAS_P1_01：星灯微颤，".to_string()),
                ..Default::default()
            })
            .await
            .expect("tight window with post-WI dynamic injects, anchors, preset_tail and gen prompt must succeed");

        // 1. Hard context budget invariant holds strictly.
        assert!(
            compiled.provenance.total_tokens + max_response_tokens + tool_token_overhead
                <= compiled.context_limits.context,
            "total_tokens ({}) + response ({max_response_tokens}) + tool_overhead ({tool_token_overhead}) must stay <= context ({})",
            compiled.provenance.total_tokens,
            compiled.context_limits.context
        );

        // 2. Latest user turn is intact while oldest history turns were evicted.
        let history_text = join_segment_texts(
            &compiled,
            compiled.static_prefix_end_index..compiled.history_end_index,
        );
        assert!(
            history_text.contains("LATEST_USER_TURN_P1_01"),
            "latest user turn MUST be preserved without eviction: {history_text}"
        );
        assert!(
            !history_text.contains("回合 #1 "),
            "oldest history turn #1 must be evicted to respect tight window"
        );

        // 3. Dynamic @INJECT, <scene_anchors>, preset_tail, WI @INJECT, and gen prompt all survive.
        let tail_text = join_segment_texts(
            &compiled,
            compiled.history_end_index..compiled.messages.len(),
        );
        assert!(
            tail_text.contains("DYN_INJECT_P1_01"),
            "dynamic persistent @INJECT must be preserved in EphemeralTail: {tail_text}"
        );
        assert!(
            tail_text.contains("<scene_anchors>")
                && tail_text.contains("ANCHOR_P1_01_LOCATION")
                && tail_text.contains("ANCHOR_P1_01_OBJECTIVE"),
            "<scene_anchors> must be preserved in EphemeralTail: {tail_text}"
        );
        assert!(
            tail_text.contains("PRESET_TAIL_P1_01"),
            "preset_tail prompt must be preserved in EphemeralTail: {tail_text}"
        );
        assert!(
            tail_text.contains("WI_INJECT_SENTINEL_P1_01"),
            "WorldInfo @INJECT must be preserved in EphemeralTail: {tail_text}"
        );
        assert!(
            tail_text.contains("GEN_PROMPT_BIAS_P1_01"),
            "generation-mode prompt_bias must be preserved in EphemeralTail: {tail_text}"
        );

        // 4. `<scene_brief>` injects within remaining exact budget at start of Segment 3, and all
        //    provenance piece `message_index` pointers stay accurately remapped!
        assert!(
            tail_text.contains("<scene_brief>") && tail_text.contains("银门密卷"),
            "<scene_brief> must inject matched WorldInfo within exact remaining budget: {tail_text}"
        );
        let brief_piece = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .expect("world_compiler:scene_brief provenance piece present");
        assert!(brief_piece.tokens > 0);
        assert_eq!(brief_piece.segment, ProvenanceSegmentKind::EphemeralTail);
        let brief_msg_idx = brief_piece
            .message_index
            .expect("scene_brief piece has message_index");
        assert_eq!(
            brief_msg_idx, compiled.history_end_index,
            "scene_brief should be placed cleanly at the start of EphemeralTail"
        );
        let brief_msg_text = join_segment_texts(&compiled, brief_msg_idx..brief_msg_idx + 1);
        assert!(
            brief_msg_text.contains("<scene_brief>")
                && !brief_msg_text.contains("DYN_INJECT_P1_01"),
            "scene_brief must occupy its own standalone System message: {brief_msg_text}"
        );

        // Verify post-brief tail pieces were remapped past `brief_msg_idx` to their true messages.
        let dyn_piece = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "dyn_rule_p1_01")
            .expect("dyn_rule_p1_01 piece present");
        let dyn_idx = dyn_piece
            .message_index
            .expect("dyn piece has message_index");
        assert!(dyn_idx > brief_msg_idx);
        assert!(
            join_segment_texts(&compiled, dyn_idx..dyn_idx + 1).contains("DYN_INJECT_P1_01"),
            "dyn_rule_p1_01 piece message_index must match actual message"
        );
        let bias_piece = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "promptBias")
            .expect("promptBias piece present");
        let bias_idx = bias_piece
            .message_index
            .expect("promptBias piece has message_index");
        assert_eq!(bias_idx, compiled.messages.len() - 1);
        assert!(
            join_segment_texts(&compiled, bias_idx..bias_idx + 1).contains("GEN_PROMPT_BIAS_P1_01"),
            "promptBias piece message_index must point to final bias message"
        );
    }

    #[tokio::test]
    async fn joint_budget_tight_window_preserves_latest_atomic_tool_turn_and_never_evicts_it_for_world_info()
     {
        use tt_domain::models::agent::AgentModelRole;
        use tt_domain::models::chat_state::{PersistentInject, SceneWorkingSet};

        let harness = build_test_harness(json!({}), None);
        let book = "CodexP101ToolTurnBook";

        let entries: Vec<WorldEntry> = (1..=6)
            .map(|idx| {
                let mut e = make_entry(
                    book,
                    idx,
                    &format!("星图档案第{idx}卷"),
                    &["星图"],
                    &format!(
                        "星图档案第{idx}卷：详述紫藤航道第{idx}号浮标坐标、暗流频率与夜航灯语，{}",
                        "观测站会在每个朔望夜校准浑天仪偏角并封存星盘原始观测日志。".repeat(3)
                    ),
                    false,
                );
                e.display_order = 200 - idx * 10;
                refresh_entry_derived_fields(&mut e, false);
                e
            })
            .collect();
        harness.wi_repo.put_book(book, entries).await;

        let stable_chat_id = "chat-codex-p1-01-tool-turn";
        let state_id = "state-p1-01-tool-v1";
        let workspace_key = chat_workspace_key("character", stable_chat_id);
        let mut branch_state = ChatStateVersion::empty_root(workspace_key, 1_700_000_000_000);
        branch_state.state_id = state_id.to_string();
        branch_state.scene_working_set = SceneWorkingSet {
            persistent_injects: vec![PersistentInject {
                id: "dyn_tool_rule".to_string(),
                content: "DYN_TOOL_INJECT：请结合工具返回的星盘读数作答，严禁捏造未检出坐标。"
                    .repeat(2),
                priority: 5,
                role: "system".to_string(),
                static_prefix: false,
            }],
            ..Default::default()
        };
        harness.basic_repos.put_chat_state(branch_state).await;

        // Build 12 old turns + a user question mentioning "星图" + a latest atomic
        // Assistant(ToolCall) + Tool(ToolResult) pair!
        let (mut messages, _) =
            build_long_chat_history_messages(12, 2, "请调用工具核查当前星图坐标与暗流读数。");
        let tool_call_msg = json!({
            "role": "assistant",
            "is_user": false,
            "mes": "正在检索星图观测站最新遥测数据……",
            "tool_calls": [{
                "id": "call_star_map_latest",
                "type": "function",
                "function": {
                    "name": "query_star_map",
                    "arguments": "{\"sector\":\"violet_channel\",\"precision\":\"high\"}"
                }
            }]
        });
        let tool_result_payload = format!(
            "TOOL_RESULT_SENTINEL_LATEST：星盘遥测返回有效航标读数：{}",
            "北纬三十二度东经一百一十四度，暗流速率三点六节，主灯塔信号稳定。".repeat(4)
        );
        let tool_result_msg = json!({
            "role": "tool",
            "tool_call_id": "call_star_map_latest",
            "name": "query_star_map",
            "mes": tool_result_payload,
            "extra": {
                "tauritavern": {
                    "stateId": state_id
                }
            }
        });
        messages.push(tool_call_msg);
        messages.push(tool_result_msg);

        let make_req = |max_context: usize, max_response: usize, tool_overhead: usize| {
            CompileChatContextInput {
                stable_chat_id: stable_chat_id.to_string(),
                inline_preset: Some(simple_preset(
                    "你是星港领航官，必须基于工具结果给出精确航线判断。",
                )),
                inline_messages: Some(messages.clone()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                max_context: Some(max_context),
                max_response_tokens: Some(max_response),
                tool_token_overhead: tool_overhead,
                world_info_budget_pct: Some(1.0),
                world_info_hard_token_cap: Some(2_048),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            }
        };

        let assert_latest_tool_turn_intact = |compiled: &CompiledContext, label: &str| {
            let history_msgs =
                &compiled.messages[compiled.static_prefix_end_index..compiled.history_end_index];
            let call_pos = history_msgs.iter().position(|m| {
                m.role == AgentModelRole::Assistant
                    && m.parts.iter().any(|p| match p {
                        AgentModelContentPart::ToolCall { call } => {
                            call.call_id == "call_star_map_latest"
                        }
                        _ => false,
                    })
            });
            let res_pos = history_msgs.iter().position(|m| {
                m.role == AgentModelRole::Tool
                    && m.parts.iter().any(|p| match p {
                        AgentModelContentPart::ToolResult { result } => {
                            result.call_id == "call_star_map_latest"
                                && result.content.contains("TOOL_RESULT_SENTINEL_LATEST")
                        }
                        _ => false,
                    })
            });
            let (Some(c_idx), Some(r_idx)) = (call_pos, res_pos) else {
                panic!(
                    "[{label}] latest atomic ToolCall+ToolResult turn must remain intact in History; history_msgs={history_msgs:?}"
                );
            };
            assert_eq!(
                r_idx,
                c_idx + 1,
                "[{label}] ToolResult must stay immediately adjacent to its matching ToolCall"
            );
        };

        // Case A: Tight window with headroom for static + latest atomic tool turn + dynamic inject
        //         + budgeted WorldInfo brief.
        let tight_context = 1_100usize;
        let response_reserve = 128usize;
        let tool_overhead = 64usize;
        let tight = harness
            .compiler
            .compile_chat_context(make_req(tight_context, response_reserve, tool_overhead))
            .await
            .expect("tight window with latest atomic tool turn and dynamic inject must succeed");

        assert_latest_tool_turn_intact(&tight, "tight_with_wi");
        assert!(
            tight.provenance.total_tokens + response_reserve + tool_overhead <= tight_context,
            "final total_tokens ({}) + response ({response_reserve}) + tool_overhead ({tool_overhead}) must stay <= {tight_context}",
            tight.provenance.total_tokens
        );
        let tight_tail = join_segment_texts(&tight, tight.history_end_index..tight.messages.len());
        assert!(
            tight_tail.contains("DYN_TOOL_INJECT"),
            "dynamic @INJECT must stay preserved: {tight_tail}"
        );
        assert!(
            tight_tail.contains("<scene_brief>") && tight_tail.contains("星图档案"),
            "WorldInfo should still inject into exact remaining headroom: {tight_tail}"
        );

        // Measure exact fixed + latest atomic tool turn tokens from `tight` provenance so Case B
        // and Case C hit the exact boundary mathematically.
        let fixed_static_tokens = tight.provenance.static_prefix_tokens;
        let fixed_dyn_inject_tokens = tight
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "dyn_tool_rule")
            .map(|p| p.tokens)
            .expect("dyn_tool_rule piece present");
        let latest_tool_turn_tokens: usize = tight
            .provenance
            .pieces
            .iter()
            .filter(|p| {
                p.message_index.is_some_and(|idx| {
                    idx >= tight.static_prefix_end_index
                        && idx < tight.history_end_index
                        && (tight.messages[idx].role == AgentModelRole::Tool
                            || tight.messages[idx]
                                .parts
                                .iter()
                                .any(|part| matches!(part, AgentModelContentPart::ToolCall { .. })))
                })
            })
            .map(|p| p.tokens)
            .sum();
        assert!(latest_tool_turn_tokens > 100);

        // Case B: Fixed content + latest atomic tool turn fills the ENTIRE prompt window exactly
        //         (zero tokens left for WorldInfo). WorldInfo MUST yield to 0 instead of
        //         displacing the latest atomic tool turn!
        let exact_full_context = fixed_static_tokens
            + fixed_dyn_inject_tokens
            + latest_tool_turn_tokens
            + response_reserve
            + tool_overhead;
        let full = harness
            .compiler
            .compile_chat_context(make_req(exact_full_context, response_reserve, tool_overhead))
            .await
            .expect("window filled exactly by fixed content + latest tool turn must succeed by yielding WI to 0");

        assert_latest_tool_turn_intact(&full, "exact_full_yields_wi");
        assert!(
            full.provenance.total_tokens + response_reserve + tool_overhead <= exact_full_context,
            "final total_tokens ({}) + response ({response_reserve}) + tool_overhead ({tool_overhead}) must stay <= {exact_full_context}",
            full.provenance.total_tokens
        );
        let full_tail = join_segment_texts(&full, full.history_end_index..full.messages.len());
        assert!(
            full_tail.contains("DYN_TOOL_INJECT"),
            "dynamic @INJECT must remain intact when window is full: {full_tail}"
        );
        assert!(
            !full_tail.contains("<scene_brief>"),
            "WorldInfo must yield to 0 rather than displacing latest atomic tool turn: {full_tail}"
        );
        assert!(
            full.provenance
                .pieces
                .iter()
                .all(|p| p.identifier != "world_compiler:scene_brief"),
            "no world_compiler:scene_brief piece should remain when window is saturated"
        );
        let full_trace = full
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        assert_eq!(
            full_trace.used_tokens, 0,
            "WorldInfo used_tokens must yield to 0 when fixed + latest tool turn saturates window"
        );

        // Case C: Fixed non-evictable content alone exceeds `max_prompt_tokens` => explicit ValidationError.
        let fixed_only = fixed_static_tokens + fixed_dyn_inject_tokens;
        let overflowing_context = fixed_only.saturating_sub(1) + response_reserve + tool_overhead;
        let err = harness
            .compiler
            .compile_chat_context(make_req(
                overflowing_context,
                response_reserve,
                tool_overhead,
            ))
            .await
            .expect_err("fixed non-evictable content exceeding window must return ValidationError");
        assert!(
            matches!(err, ApplicationError::ValidationError(_)),
            "expected ApplicationError::ValidationError for fixed overflow, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn joint_budget_depth0_preset_never_steals_latest_user_turn_protection_vs_wi_off() {
        let harness = build_test_harness(json!({}), None);
        let book = "CodexR2P1Depth0UserBook";

        let entries: Vec<WorldEntry> = (1..=8)
            .map(|idx| {
                let mut e = make_entry(
                    book,
                    idx,
                    &format!("银门潮汐法典第{idx}卷"),
                    &["银门"],
                    &format!(
                        "银门潮汐法典第{idx}卷：凡持紫藤花纹印信者可开启北塔第{idx}重暗锁，{}",
                        "守门人须于午夜钟响前逐项校验星象刻度、风压指针与石阶铭文拓片。".repeat(4)
                    ),
                    false,
                );
                e.display_order = 300 - idx * 10;
                refresh_entry_derived_fields(&mut e, false);
                e
            })
            .collect();
        harness.wi_repo.put_book(book, entries).await;

        // Preset with a `depth=0` in-chat system prompt (`injection_position: 1, injection_depth: 0`)
        // appended at the very tail of Segment 2 AFTER the latest user message.
        let preset_with_depth0 = json!({
            "prompts": [
                {
                    "identifier": "main",
                    "name": "Main System",
                    "role": "system",
                    "content": "你是银月塔守门史官。",
                    "enabled": true
                },
                { "identifier": "chatHistory", "marker": true, "enabled": true },
                {
                    "identifier": "depth0_system_guard",
                    "name": "Depth 0 System Guard",
                    "role": "system",
                    "injection_position": 1,
                    "injection_depth": 0,
                    "injection_order": 100,
                    "content": "DEPTH0_PRESET_GUARD：请直接回应用户最新提问。",
                    "enabled": true
                }
            ],
            "prompt_order": [{
                "character_id": 100001,
                "order": [
                    { "identifier": "main", "enabled": true },
                    { "identifier": "chatHistory", "enabled": true },
                    { "identifier": "depth0_system_guard", "enabled": true }
                ]
            }]
        });

        // Substantial latest user message (~600 tok) after many old turns (~2,000+ tok).
        let latest_user = format!(
            "LATEST_USER_SENTINEL_R2_P1：我手提银灯走向银门，逐行核对门扉上的古潮汐刻痕：{}",
            "北塔第三廊道石壁记录着旧历法潮位表、紫藤徽记以及风压机关校准口诀。".repeat(16)
        );
        let latest_tokens = estimate_tokens_fast(&latest_user);
        assert!(
            (480..750).contains(&latest_tokens),
            "expected ~600-token latest user turn, got {latest_tokens}"
        );
        let (messages, raw_history_tokens) = build_long_chat_history_messages(14, 2, &latest_user);
        assert!(raw_history_tokens > 2_000);

        // Tight window reproducing Codex P1-R2-01 counterexample (~1,000 prompt tokens).
        let max_context = 1_120usize;
        let max_response_tokens = 120usize;

        let build_req = |include_world_info: bool| CompileChatContextInput {
            inline_preset: Some(preset_with_depth0.clone()),
            inline_messages: Some(messages.clone()),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info,
            max_context: Some(max_context),
            max_response_tokens: Some(max_response_tokens),
            world_info_budget_pct: Some(1.0),
            world_info_hard_token_cap: Some(2_048),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        let wi_off = harness
            .compiler
            .compile_chat_context(build_req(false))
            .await
            .expect("WI-off baseline compile succeeds");
        let wi_on = harness
            .compiler
            .compile_chat_context(build_req(true))
            .await
            .expect("WI-on compile with depth=0 preset succeeds");

        let history_off = join_segment_texts(
            &wi_off,
            wi_off.static_prefix_end_index..wi_off.history_end_index,
        );
        let history_on = join_segment_texts(
            &wi_on,
            wi_on.static_prefix_end_index..wi_on.history_end_index,
        );
        let tail_on = join_segment_texts(&wi_on, wi_on.history_end_index..wi_on.messages.len());

        assert!(
            history_off.contains("LATEST_USER_SENTINEL_R2_P1"),
            "WI-off baseline preserves latest user turn"
        );
        assert!(
            history_on.contains("LATEST_USER_SENTINEL_R2_P1"),
            "WI-on MUST preserve latest user turn (never worse than WI-off): {history_on}"
        );
        assert!(
            history_on.contains("DEPTH0_PRESET_GUARD"),
            "depth=0 preset should also be preserved within joint budget: {history_on}"
        );
        assert!(
            tail_on.contains("<scene_brief>") && tail_on.contains("银门潮汐法典"),
            "WorldInfo should still fit inside remaining headroom beyond protected tail: {tail_on}"
        );
        assert!(
            wi_off.provenance.total_tokens + max_response_tokens <= max_context,
            "WI-off total_tokens ({}) + response ({max_response_tokens}) must stay <= {max_context}",
            wi_off.provenance.total_tokens
        );
        assert!(
            wi_on.provenance.total_tokens + max_response_tokens <= max_context,
            "WI-on total_tokens ({}) + response ({max_response_tokens}) must stay <= {max_context}",
            wi_on.provenance.total_tokens
        );

        // Zero-headroom boundary: window fits ONLY static + latest_user + depth=0 preset.
        // WI-on must yield to 0 and match WI-off without ever displacing the latest user turn.
        let protected_tail_plus_static = wi_on.provenance.static_prefix_tokens
            + wi_on
                .provenance
                .pieces
                .iter()
                .filter(|p| {
                    p.message_index.is_some_and(|idx| {
                        idx >= wi_on.static_prefix_end_index && idx < wi_on.history_end_index
                    }) && (p.identifier == "depth0_system_guard"
                        || join_segment_texts(
                            &wi_on,
                            p.message_index.unwrap()..p.message_index.unwrap() + 1,
                        )
                        .contains("LATEST_USER_SENTINEL_R2_P1"))
                })
                .map(|p| p.tokens)
                .sum::<usize>();
        let exact_tight_ctx = protected_tail_plus_static + max_response_tokens;
        let build_exact_req = |include_world_info: bool| CompileChatContextInput {
            max_context: Some(exact_tight_ctx),
            ..build_req(include_world_info)
        };
        let exact_off = harness
            .compiler
            .compile_chat_context(build_exact_req(false))
            .await
            .expect("zero-headroom WI-off succeeds");
        let exact_on = harness
            .compiler
            .compile_chat_context(build_exact_req(true))
            .await
            .expect("zero-headroom WI-on succeeds");
        assert!(
            join_segment_texts(
                &exact_off,
                exact_off.static_prefix_end_index..exact_off.history_end_index,
            )
            .contains("LATEST_USER_SENTINEL_R2_P1")
        );
        let exact_history_on = join_segment_texts(
            &exact_on,
            exact_on.static_prefix_end_index..exact_on.history_end_index,
        );
        assert!(
            exact_history_on.contains("LATEST_USER_SENTINEL_R2_P1")
                && exact_history_on.contains("DEPTH0_PRESET_GUARD"),
            "zero-headroom WI-on must preserve both latest user turn and depth=0 preset: {exact_history_on}"
        );
        assert_eq!(
            exact_on
                .provenance
                .world_info_trace
                .as_ref()
                .expect("trace")
                .used_tokens,
            0,
            "zero-headroom WI-on must yield WI budget to 0"
        );
        assert!(exact_on.provenance.total_tokens + max_response_tokens <= exact_tight_ctx);
    }

    #[tokio::test]
    async fn joint_budget_depth0_preset_never_steals_latest_atomic_tool_turn_protection_vs_wi_off()
    {
        use tt_domain::models::agent::AgentModelRole;

        let harness = build_test_harness(json!({}), None);
        let book = "CodexR2P1Depth0ToolBook";

        let entries: Vec<WorldEntry> = (1..=8)
            .map(|idx| {
                let mut e = make_entry(
                    book,
                    idx,
                    &format!("星图航标卷第{idx}篇"),
                    &["星图"],
                    &format!(
                        "星图航标卷第{idx}篇：记录紫藤航道第{idx}号灯塔暗流参数与浑天仪偏角，{}",
                        "观测站会在每个朔望夜校准雷达波段并封存航标遥测日志。".repeat(4)
                    ),
                    false,
                );
                e.display_order = 300 - idx * 10;
                refresh_entry_derived_fields(&mut e, false);
                e
            })
            .collect();
        harness.wi_repo.put_book(book, entries).await;

        let preset_with_depth0 = json!({
            "prompts": [
                {
                    "identifier": "main",
                    "name": "Main System",
                    "role": "system",
                    "content": "你是星港领航官，必须基于工具结果给出精确航线判断。",
                    "enabled": true
                },
                { "identifier": "chatHistory", "marker": true, "enabled": true },
                {
                    "identifier": "depth0_tool_guard",
                    "name": "Depth 0 Tool Guard",
                    "role": "system",
                    "injection_position": 1,
                    "injection_depth": 0,
                    "injection_order": 100,
                    "content": "DEPTH0_TOOL_GUARD：请紧扣工具返回值回答。",
                    "enabled": true
                }
            ],
            "prompt_order": [{
                "character_id": 100001,
                "order": [
                    { "identifier": "main", "enabled": true },
                    { "identifier": "chatHistory", "enabled": true },
                    { "identifier": "depth0_tool_guard", "enabled": true }
                ]
            }]
        });

        let (mut messages, _) =
            build_long_chat_history_messages(12, 2, "请调用工具查询星图航标最新暗流读数。");
        let tool_call_msg = json!({
            "role": "assistant",
            "is_user": false,
            "mes": "正在检索星图观测站最新遥测数据……",
            "tool_calls": [{
                "id": "call_r2_depth0_latest",
                "type": "function",
                "function": {
                    "name": "query_star_map",
                    "arguments": "{\"sector\":\"violet_channel\",\"precision\":\"high\"}"
                }
            }]
        });
        let tool_result_msg = json!({
            "role": "tool",
            "tool_call_id": "call_r2_depth0_latest",
            "name": "query_star_map",
            "mes": format!(
                "TOOL_RESULT_R2_DEPTH0_LATEST：星盘遥测返回有效航标读数：{}",
                "北纬三十二度东经一百一十四度，暗流速率三点六节，主灯塔频率恒定。".repeat(12)
            )
        });
        messages.push(tool_call_msg);
        messages.push(tool_result_msg);

        let max_context = 1_120usize;
        let max_response_tokens = 120usize;
        let tool_token_overhead = 64usize;

        let build_req = |include_world_info: bool| CompileChatContextInput {
            inline_preset: Some(preset_with_depth0.clone()),
            inline_messages: Some(messages.clone()),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info,
            max_context: Some(max_context),
            max_response_tokens: Some(max_response_tokens),
            tool_token_overhead,
            world_info_budget_pct: Some(1.0),
            world_info_hard_token_cap: Some(2_048),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };

        let assert_atomic_tool_turn_preserved = |compiled: &CompiledContext, label: &str| {
            let history_msgs =
                &compiled.messages[compiled.static_prefix_end_index..compiled.history_end_index];
            let call_pos = history_msgs.iter().position(|m| {
                m.role == AgentModelRole::Assistant
                    && m.parts.iter().any(|p| match p {
                        AgentModelContentPart::ToolCall { call } => {
                            call.call_id == "call_r2_depth0_latest"
                        }
                        _ => false,
                    })
            });
            let res_pos = history_msgs.iter().position(|m| {
                m.role == AgentModelRole::Tool
                    && m.parts.iter().any(|p| match p {
                        AgentModelContentPart::ToolResult { result } => {
                            result.call_id == "call_r2_depth0_latest"
                                && result.content.contains("TOOL_RESULT_R2_DEPTH0_LATEST")
                        }
                        _ => false,
                    })
            });
            let (Some(c_idx), Some(r_idx)) = (call_pos, res_pos) else {
                panic!(
                    "[{label}] latest atomic ToolCall+ToolResult turn MUST be preserved; history_msgs={history_msgs:?}"
                );
            };
            assert_eq!(
                r_idx,
                c_idx + 1,
                "[{label}] ToolResult must stay immediately adjacent to matching ToolCall"
            );
            assert!(
                compiled.provenance.total_tokens + max_response_tokens + tool_token_overhead
                    <= max_context,
                "[{label}] total_tokens ({}) + response ({max_response_tokens}) + tool ({tool_token_overhead}) must stay <= {max_context}",
                compiled.provenance.total_tokens
            );
        };

        let wi_off = harness
            .compiler
            .compile_chat_context(build_req(false))
            .await
            .expect("WI-off baseline compile succeeds");
        let wi_on = harness
            .compiler
            .compile_chat_context(build_req(true))
            .await
            .expect("WI-on compile with depth=0 preset and atomic tool turn succeeds");

        assert_atomic_tool_turn_preserved(&wi_off, "wi_off_depth0_tool");
        assert_atomic_tool_turn_preserved(&wi_on, "wi_on_depth0_tool");

        let history_on = join_segment_texts(
            &wi_on,
            wi_on.static_prefix_end_index..wi_on.history_end_index,
        );
        assert!(
            history_on.contains("DEPTH0_TOOL_GUARD"),
            "depth=0 preset should survive alongside atomic tool turn: {history_on}"
        );
        let tail_on = join_segment_texts(&wi_on, wi_on.history_end_index..wi_on.messages.len());
        assert!(
            tail_on.contains("<scene_brief>") && tail_on.contains("星图航标卷"),
            "WorldInfo should inject into safe headroom without displacing atomic tool turn: {tail_on}"
        );
    }

    #[tokio::test]
    async fn compiler_mode_enabled_generate_before_and_after_execute_once_without_duplicating_in_scene_brief()
     {
        use tt_contracts::context_compiler::ForcedWorldInfoEntryDto;

        let harness = build_test_harness(json!({}), None);
        let book = "CodexR2P2GenerateOnceBook";

        // 1. Enabled `[GENERATE:BEFORE]` entry + `forced_refs` + counting dynamic EJS + sticky.
        let mut gen_before = make_entry(
            book,
            10,
            "[GENERATE:BEFORE] 开场校验契约",
            &["银门"],
            "<% setvar('gen_runs', Number(getvar('gen_runs') || 0) + 1); %>GEN_BEFORE_UNIQUE_SENTINEL：先验开场约束。",
            false,
        );
        gen_before.sticky = Some(2);
        refresh_entry_derived_fields(&mut gen_before, false);

        // 2. Enabled `[GENERATE:AFTER]` entry + compact blue-light turn contract + counting dynamic EJS.
        let mut gen_after = make_entry(
            book,
            11,
            "[GENERATE:AFTER] 紧凑蓝灯旅行日志契约",
            &[],
            "<% setvar('after_runs', Number(getvar('after_runs') || 0) + 1); %>每次回复必须以【旅行日志】开头，先标注日期与风向，再继续正文叙述。",
            true,
        );
        refresh_entry_derived_fields(&mut gen_after, false);

        // 3. Disabled `@INJECT` entry: must keep exact original injection semantics.
        let mut disabled_inject = make_entry(
            book,
            12,
            "后置记录 @INJECT role=system pos=-1",
            &[],
            "DISABLED_AT_INJECT_SENTINEL：保持客观档案风格。",
            false,
        );
        disabled_inject.disabled = true;
        refresh_entry_derived_fields(&mut disabled_inject, false);

        // 4. Ordinary green-light entry to confirm `<scene_brief>` IS still generated.
        let mut regular_lore = make_entry(
            book,
            13,
            "银门开启密令",
            &["银门"],
            "银门开启的唯一口令是紫藤花，北塔守望者负责核验印信。",
            false,
        );
        refresh_entry_derived_fields(&mut regular_lore, false);

        harness
            .wi_repo
            .put_book(
                book,
                vec![gen_before, gen_after, disabled_inject, regular_lore],
            )
            .await;

        let compiled = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是守门史官。")),
                inline_messages: Some(vec![
                    json!({ "is_user": true, "mes": "请说明银门的开启方式。" }),
                ]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                forced_world_info_refs: vec![ForcedWorldInfoEntryDto {
                    world: book.to_string(),
                    uid: "10".to_string(),
                }],
                include_world_info: true,
                evaluate_ejs: true,
                max_context: Some(8_192),
                max_response_tokens: Some(512),
                world_info_budget_pct: Some(0.25),
                world_info_hard_token_cap: Some(2_048),
                world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
                ..Default::default()
            })
            .await
            .expect("compile_chat_context with enabled GENERATE shortcuts succeeds");

        let full_prompt = join_segment_texts(&compiled, 0..compiled.messages.len());
        let brief_piece = compiled
            .provenance
            .pieces
            .iter()
            .find(|p| p.identifier == "world_compiler:scene_brief")
            .expect("ordinary matched lore must produce <scene_brief>");
        let brief_idx = brief_piece
            .message_index
            .expect("scene_brief has message_index");
        let brief_text = join_segment_texts(&compiled, brief_idx..brief_idx + 1);

        // Enabled `[GENERATE:BEFORE]` and `[GENERATE:AFTER]` each appear EXACTLY ONCE in the
        // entire prompt and NEVER duplicate into `<scene_brief>`.
        assert_eq!(
            full_prompt.matches("GEN_BEFORE_UNIQUE_SENTINEL").count(),
            1,
            "enabled [GENERATE:BEFORE] must appear exactly once in full prompt: {full_prompt}"
        );
        assert_eq!(
            full_prompt
                .matches("每次回复必须以【旅行日志】开头")
                .count(),
            1,
            "enabled [GENERATE:AFTER] compact blue-light contract must appear exactly once in full prompt: {full_prompt}"
        );
        assert!(
            brief_text.contains("<scene_brief>") && brief_text.contains("紫藤花"),
            "ordinary matched lore must still be compiled into <scene_brief>: {brief_text}"
        );
        assert!(
            !brief_text.contains("GEN_BEFORE_UNIQUE_SENTINEL"),
            "enabled [GENERATE:BEFORE] must NOT duplicate into <scene_brief>: {brief_text}"
        );
        assert!(
            !brief_text.contains("每次回复必须以【旅行日志】开头"),
            "enabled [GENERATE:AFTER] must NOT duplicate into <scene_brief>: {brief_text}"
        );
        assert!(
            !brief_text.contains("DISABLED_AT_INJECT_SENTINEL"),
            "disabled @INJECT must NOT appear in <scene_brief>: {brief_text}"
        );

        // Dynamic EJS counters execute strictly ONCE across the entire compilation turn!
        assert_eq!(
            compiled.next_variables.get("gen_runs"),
            Some(&json!(1)),
            "enabled [GENERATE:BEFORE] dynamic EJS must evaluate strictly once, got: {:?}",
            compiled.next_variables
        );
        assert_eq!(
            compiled.next_variables.get("after_runs"),
            Some(&json!(1)),
            "enabled [GENERATE:AFTER] dynamic EJS must evaluate strictly once, got: {:?}",
            compiled.next_variables
        );

        // Disabled `@INJECT` still injects normally and is NOT tracked as an enabled activation.
        assert_eq!(
            full_prompt.matches("DISABLED_AT_INJECT_SENTINEL").count(),
            1,
            "disabled @INJECT must still inject once with original semantics: {full_prompt}"
        );
        assert!(
            !compiled
                .world_info
                .activated_refs
                .contains(&format!("worldinfo:{book}#12")),
            "disabled @INJECT must not be recorded into activated_refs"
        );

        // Enabled `[GENERATE:BEFORE]` activation & timed state stay consistent.
        assert!(
            compiled
                .world_info
                .activated_refs
                .contains(&format!("worldinfo:{book}#10")),
            "enabled [GENERATE:BEFORE] must be recorded in activated_refs: {:?}",
            compiled.world_info.activated_refs
        );
        assert_eq!(
            compiled
                .next_scene_working_set
                .timed_world_info
                .sticky
                .get(&format!("{book}#10")),
            Some(&2),
            "enabled [GENERATE:BEFORE] sticky timer must advance consistently: {:?}",
            compiled.next_scene_working_set.timed_world_info
        );
    }

    #[tokio::test]
    async fn reclaimed_scene_brief_rolls_back_activations_sticky_cooldown_and_ejs_side_effects() {
        use std::collections::BTreeMap;
        use tt_contracts::observability::ProvenancePieceDto;
        use tt_domain::models::agent::{AgentModelMessage, AgentModelRole};
        use tt_domain::models::chat_state::{SceneWorkingSet, TimedWorldInfoState};
        use tt_domain::models::preset::PresetDocument;

        let harness = build_test_harness(json!({}), None);
        let book = "CodexR2P2ReclaimRollbackBook";

        // 1. Pre-existing enabled `[GENERATE:BEFORE]` entry whose side effect runs BEFORE the
        //    WorldCompiler checkpoint and MUST survive when `scene_brief` is reclaimed.
        let mut pre_gen_entry = make_entry(
            book,
            1,
            "[GENERATE:BEFORE] 先验保留变量",
            &[],
            "<% setvar('pre_gen_kept', 'still_here'); %>PRE_GEN_KEPT_BANNER",
            false,
        );
        refresh_entry_derived_fields(&mut pre_gen_entry, false);

        // 2. Dynamic EJS WorldInfo entry with `sticky: Some(3)` and `cooldown: Some(2)` compiled
        //    into `world_compiler:scene_brief`, then reclaimed by `enforce_history_token_budget`.
        let mut timed_ejs_entry = make_entry(
            book,
            2,
            "星银密令动态条目",
            &["银门"],
            &format!(
                "<% setvar('reclaimed_ejs_var', 'must_rollback'); %>星银密令：开启银门必须使用紫藤印信并核验潮汐刻痕，{}",
                "北塔星象回廊在每个朔望夜记录风压指针与暗锁序列。".repeat(4)
            ),
            false,
        );
        timed_ejs_entry.sticky = Some(3);
        timed_ejs_entry.cooldown = Some(2);
        refresh_entry_derived_fields(&mut timed_ejs_entry, false);

        harness
            .wi_repo
            .put_book(book, vec![pre_gen_entry.clone(), timed_ejs_entry.clone()])
            .await;

        let headers = Arc::new(vec![
            WorldEntryHeader::from_entry(&pre_gen_entry),
            WorldEntryHeader::from_entry(&timed_ejs_entry),
        ]);

        let prev_timed_state = TimedWorldInfoState {
            sticky: BTreeMap::from([("PrevBook#77".to_string(), 2)]),
            cooldown: BTreeMap::from([("PrevBook#88".to_string(), 3)]),
        };
        let mut effective_state =
            ChatStateVersion::empty_root("character:reclaim-test".to_string(), 1_700_000_000_000);
        effective_state.scene_working_set = SceneWorkingSet {
            timed_world_info: prev_timed_state,
            ..Default::default()
        };

        let raw_messages = vec![json!({
            "is_user": true,
            "mes": "LATEST_USER_PROTECTED：请说明银门与紫藤印信的细节。"
        })];
        let request = CompileChatContextInput {
            include_world_info: true,
            evaluate_ejs: true,
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            world_info_budget_pct: Some(0.5),
            world_info_hard_token_cap: Some(2_048),
            world_info_compiler_mode: Some(WorldInfoCompilerMode::CompilerLocal),
            ..Default::default()
        };
        let preset_doc =
            PresetDocument::from_value(&simple_preset("你是守门史官。")).expect("valid preset doc");
        let wide_limits = ContextLimits {
            context: 8_192,
            response: 512,
            tokenizer_model: "gpt-4o".to_string(),
        };

        let template_session = harness
            .compiler
            .begin_chat_template_session(
                &request,
                false,
                None,
                raw_messages.clone(),
                vec![book.to_string()],
                &effective_state,
                ChatVariableSnapshots {
                    global_variables: Map::new(),
                    preset_variables: Map::new(),
                    character_variables: Map::new(),
                    message_variables: Map::new(),
                },
                false,
                tt_domain::macro_engine::MacroEngine::default(),
                &preset_doc,
                Some(Arc::clone(&headers)),
            )
            .await
            .expect("begin_chat_template_session succeeds");

        let mut world_info_session = harness
            .compiler
            .begin_world_info_for_chat(
                &request,
                false,
                &serde_json::Map::new(),
                vec![(WorldBookScope::Global, book.to_string())],
                &raw_messages,
                None,
                &ResolvedCardFields::default(),
                &effective_state,
                &wide_limits,
                42,
                &template_session,
                &[],
                &LoadedWorldInfoSettings::default(),
                &tt_domain::models::settings::WorldCompilerSettings::default(),
                WorldInfoCompilerMode::CompilerLocal,
                true,
                Some(headers),
                None,
            )
            .await
            .expect("begin_world_info_for_chat succeeds");

        // Build minimal StaticPrefix + History (latest protected Chat turn) assembly.
        let mut assembly = PromptAssemblyState::default();
        assembly.messages.push(AgentModelMessage {
            role: AgentModelRole::System,
            parts: vec![AgentModelContentPart::Text {
                text: "你是守门史官。".to_string(),
            }],
            provider_metadata: Value::Null,
        });
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::Preset,
            identifier: "main".to_string(),
            label: "Main".to_string(),
            tokens: 20,
            cache_pinned: true,
            message_index: Some(0),
        });
        assembly.static_prefix_end_index = 1;
        assembly.static_prefix_tokens = 20;

        assembly.messages.push(AgentModelMessage {
            role: AgentModelRole::User,
            parts: vec![AgentModelContentPart::Text {
                text: "LATEST_USER_PROTECTED：请说明银门与紫藤印信的细节。".to_string(),
            }],
            provider_metadata: Value::Null,
        });
        assembly.pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::History,
            source_kind: ProvenanceSourceKind::Chat,
            identifier: "chat:0".to_string(),
            label: "Latest User".to_string(),
            tokens: 80,
            cache_pinned: true,
            message_index: Some(1),
        });
        assembly.history_end_index = 2;
        assembly.history_tokens = 80;

        // Execute pre-compiler `[GENERATE:BEFORE]` before capturing the WorldCompiler checkpoint.
        let pre_refs = world_info_session.activated_refs().clone();
        let inject_outcome = harness
            .compiler
            .apply_world_info_injects_with_activated_refs(
                true,
                &[book.to_string()],
                &pre_refs,
                &template_session,
                &[],
                &wide_limits,
                42,
                &mut assembly,
            )
            .await
            .expect("pre-compiler inject succeeds");
        world_info_session.record_pre_executed_generate_inject_refs(
            &inject_outcome.injected_enabled_generate_entries,
        );

        // Capture checkpoint right before compiling `<scene_brief>`, then compile with wide window
        // so the dynamic EJS entry with sticky/cooldown IS genuinely evaluated & inserted.
        let wi_ejs_checkpoint = template_session.checkpoint();
        let pending_commit = harness
            .compiler
            .insert_compiled_ephemeral_world_info_message(
                &mut world_info_session,
                &template_session,
                &[],
                &wide_limits,
                inject_outcome.executed_refs,
                &mut assembly,
            )
            .await
            .expect("insert_compiled_ephemeral_world_info_message succeeds");

        let pending_commit = pending_commit.expect("pending compiler commit returned");
        assert!(
            pending_commit.brief_tokens > 0
                && pending_commit
                    .admitted_entry_keys
                    .contains(&(book.to_string(), 2)),
            "scene_brief must initially admit timed_ejs_entry before budget reclaim"
        );
        assert_eq!(
            template_session
                .macro_engine_snapshot()
                .render("{{getvar::reclaimed_ejs_var}}", 1024)
                .expect("macro render")
                .as_ref(),
            "must_rollback",
            "dynamic EJS side effect must have executed prior to reclaim rollback"
        );

        // Tighten `context_limits` so `static + latest_chat` fits exactly, forcing
        // `enforce_history_token_budget` Stage 2 to reclaim `world_compiler:scene_brief`.
        let tight_prompt_cap = assembly.static_prefix_tokens + assembly.history_tokens;
        assert!(
            tight_prompt_cap
                < assembly.static_prefix_tokens
                    + assembly.history_tokens
                    + assembly.ephemeral_tail_tokens
        );
        let tight_limits = ContextLimits {
            context: tight_prompt_cap + 64,
            response: 64,
            tokenizer_model: "gpt-4o".to_string(),
        };
        let budget_outcome = enforce_history_token_budget(&mut assembly, &tight_limits, 0)
            .expect("Stage 2 reclaim keeps latest user turn within tight budget");
        assert!(
            budget_outcome.reclaimed_world_compiler_scene_brief,
            "Stage 2 must reclaim world_compiler:scene_brief"
        );
        assert_eq!(
            budget_outcome.reclaimed_scene_brief_tokens,
            pending_commit.brief_tokens
        );

        // Run the exact production finalization & rollback path.
        let world_info = finalize_compiler_world_info_after_budget(
            world_info_session,
            Some(pending_commit),
            wi_ejs_checkpoint,
            &template_session,
            budget_outcome,
        );
        let (finalized_tpl, _tpl_trace) = template_session.finalize().into_trace();
        let mut next_scene_working_set = effective_state.scene_working_set.clone();
        next_scene_working_set.timed_world_info = world_info.next_timed_state.clone();

        // 1. Prompt & provenance no longer contain `<scene_brief>`, while latest Chat turn survives.
        let final_text: String = assembly
            .messages
            .iter()
            .map(messages::message_plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !final_text.contains("<scene_brief>") && !final_text.contains("星银密令"),
            "final prompt must not contain reclaimed scene_brief: {final_text}"
        );
        assert!(
            final_text.contains("LATEST_USER_PROTECTED"),
            "latest protected user turn must remain intact: {final_text}"
        );
        assert!(
            assembly
                .pieces
                .iter()
                .all(|p| p.identifier != "world_compiler:scene_brief"),
            "reclaimed scene_brief provenance piece must be removed"
        );

        // 2. WorldInfo activation trace & `used_tokens` reflect complete rollback.
        assert_eq!(
            world_info.trace.used_tokens, 0,
            "used_tokens must be 0 after reclaiming scene_brief"
        );
        assert!(
            !world_info
                .activated_refs
                .contains(&format!("worldinfo:{book}#2")),
            "reclaimed entry must NOT appear in world_info.activated_refs: {:?}",
            world_info.activated_refs
        );
        assert!(
            world_info
                .activated_refs
                .contains(&format!("worldinfo:{book}#1")),
            "pre-executed [GENERATE:BEFORE] that remained in prompt stays tracked: {:?}",
            world_info.activated_refs
        );

        // 3. Timed state: reclaimed entry starts NO sticky/cooldown timers while pre-existing
        //    timers still decrement normally.
        assert!(
            !next_scene_working_set
                .timed_world_info
                .sticky
                .contains_key(&format!("{book}#2")),
            "reclaimed entry MUST NOT advance sticky state: {:?}",
            next_scene_working_set.timed_world_info
        );
        assert!(
            !next_scene_working_set
                .timed_world_info
                .cooldown
                .contains_key(&format!("{book}#2")),
            "reclaimed entry MUST NOT advance cooldown state: {:?}",
            next_scene_working_set.timed_world_info
        );
        assert_eq!(
            next_scene_working_set
                .timed_world_info
                .sticky
                .get("PrevBook#77"),
            Some(&1)
        );
        assert_eq!(
            next_scene_working_set
                .timed_world_info
                .cooldown
                .get("PrevBook#88"),
            Some(&2)
        );

        // 4. Dynamic EJS variable write from reclaimed scene_brief is completely rolled back,
        //    while pre-checkpoint variable write from kept `[GENERATE:BEFORE]` survives!
        assert!(
            !finalized_tpl
                .local_variables
                .contains_key("reclaimed_ejs_var"),
            "reclaimed scene_brief dynamic EJS variable write MUST be rolled back: {:?}",
            finalized_tpl.local_variables
        );
        assert_eq!(
            finalized_tpl.local_variables.get("pre_gen_kept"),
            Some(&json!("still_here")),
            "pre-checkpoint [GENERATE:BEFORE] variable write MUST survive rollback: {:?}",
            finalized_tpl.local_variables
        );
    }

    #[tokio::test]
    async fn world_compiler_mode_precedence_request_over_native_plugin_over_legacy_settings() {
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_local"
                }
            }),
            None,
        );
        let book = "ModePrecedenceBook";
        harness
            .wi_repo
            .put_book(
                book,
                vec![make_entry(
                    book,
                    1,
                    "星港塔楼",
                    &["星港"],
                    "星港塔楼在雾夜亮起琥珀导航灯。",
                    false,
                )],
            )
            .await;

        let make_req = |override_mode: Option<WorldInfoCompilerMode>| CompileChatContextInput {
            inline_preset: Some(simple_preset("你是旁白。")),
            inline_messages: Some(vec![json!({
                "is_user": true,
                "mes": "我望向远处的星港塔楼。"
            })]),
            extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
            include_world_info: true,
            world_info_compiler_mode: override_mode,
            ..Default::default()
        };

        // 1. Native `mode: None` (default) falls back to legacy settings.json (`compiler_local`).
        let fallback_compiled = harness
            .compiler
            .compile_chat_context(make_req(None))
            .await
            .expect("fallback compile succeeds");
        let fallback_tail = join_segment_texts(
            &fallback_compiled,
            fallback_compiled.history_end_index..fallback_compiled.messages.len(),
        );
        assert!(
            fallback_tail.contains("<scene_brief>"),
            "native mode=None should fall back to settings.json compiler_local: {fallback_tail}"
        );

        // 2. Native `mode: Some("   ")` (whitespace) also falls back to settings.json.
        let mut ws_settings = TauriTavernSettings::default();
        ws_settings.world_compiler.mode = Some("   ".to_string());
        harness
            .settings_repo
            .save_tauritavern_settings(&ws_settings)
            .await
            .expect("save whitespace mode");
        let ws_compiled = harness
            .compiler
            .compile_chat_context(make_req(None))
            .await
            .expect("whitespace mode compile succeeds");
        assert!(
            join_segment_texts(
                &ws_compiled,
                ws_compiled.history_end_index..ws_compiled.messages.len(),
            )
            .contains("<scene_brief>"),
            "whitespace native mode should fall back to settings.json compiler_local"
        );

        // 3. Native `mode: Some("legacy")` overrides settings.json `compiler_local`.
        let mut native_legacy = TauriTavernSettings::default();
        native_legacy.world_compiler.mode = Some("legacy".to_string());
        harness
            .settings_repo
            .save_tauritavern_settings(&native_legacy)
            .await
            .expect("save native legacy mode");
        let legacy_compiled = harness
            .compiler
            .compile_chat_context(make_req(None))
            .await
            .expect("native legacy compile succeeds");
        let legacy_full = join_segment_texts(&legacy_compiled, 0..legacy_compiled.messages.len());
        assert!(
            !legacy_full.contains("<scene_brief>"),
            "native mode=legacy must override settings.json compiler_local: {legacy_full}"
        );
        assert!(
            legacy_full.contains("琥珀导航灯"),
            "legacy mode should still inject matched entry normally: {legacy_full}"
        );

        // 4. Explicit `request.world_info_compiler_mode` wins over native `mode: Some("legacy")`.
        let req_override = harness
            .compiler
            .compile_chat_context(make_req(Some(WorldInfoCompilerMode::CompilerLocal)))
            .await
            .expect("request override compile succeeds");
        assert!(
            join_segment_texts(
                &req_override,
                req_override.history_end_index..req_override.messages.len(),
            )
            .contains("<scene_brief>"),
            "explicit request.world_info_compiler_mode must win over native plugin mode"
        );

        // 5. Native `mode: Some("compiler_local")` overrides legacy settings.json `legacy`.
        let harness_legacy_json = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "legacy"
                }
            }),
            None,
        );
        harness_legacy_json
            .wi_repo
            .put_book(
                book,
                vec![make_entry(
                    book,
                    1,
                    "星港塔楼",
                    &["星港"],
                    "星港塔楼在雾夜亮起琥珀导航灯。",
                    false,
                )],
            )
            .await;
        let mut native_local = TauriTavernSettings::default();
        native_local.world_compiler.mode = Some("compiler_local".to_string());
        harness_legacy_json
            .settings_repo
            .save_tauritavern_settings(&native_local)
            .await
            .expect("save native compiler_local mode");
        let native_wins = harness_legacy_json
            .compiler
            .compile_chat_context(make_req(None))
            .await
            .expect("native compiler_local over legacy settings.json succeeds");
        assert!(
            join_segment_texts(
                &native_wins,
                native_wins.history_end_index..native_wins.messages.len(),
            )
            .contains("<scene_brief>"),
            "native plugin compiler_local must override legacy settings.json"
        );
    }

    #[tokio::test]
    async fn world_compiler_settings_propagate_embedding_model_knobs_and_agent_model_override() {
        use tt_contracts::context_compiler::CompilationMode;
        use tt_ports::repositories::vector_repository::{
            LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, VectorMatch,
            VectorRecord, VectorRepository, VectorScope,
        };

        struct RecordingLocalEmbeddingRepo {
            models: Mutex<Vec<LocalEmbeddingModel>>,
        }

        #[async_trait]
        impl LocalEmbeddingRepository for RecordingLocalEmbeddingRepo {
            async fn embed(
                &self,
                request: LocalEmbeddingRequest,
            ) -> Result<Vec<Vec<f32>>, DomainError> {
                self.models.lock().await.push(request.model);
                Ok(vec![vec![1.0, 0.0, 0.0, 0.0]; request.texts.len()])
            }
        }

        #[derive(Default)]
        struct RecordingVectorRepo {
            scopes: Mutex<Vec<VectorScope>>,
            records: Mutex<HashMap<String, Vec<VectorRecord>>>,
        }

        #[async_trait]
        impl VectorRepository for RecordingVectorRepo {
            async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
                self.scopes.lock().await.push(scope.clone());
                let key = format!("{}|{}|{}", scope.collection_id, scope.source, scope.profile);
                Ok(self
                    .records
                    .lock()
                    .await
                    .get(&key)
                    .map(|rows| rows.iter().map(|r| r.metadata.hash).collect())
                    .unwrap_or_default())
            }

            async fn upsert(
                &self,
                scope: &VectorScope,
                records: Vec<VectorRecord>,
            ) -> Result<(), DomainError> {
                self.scopes.lock().await.push(scope.clone());
                let key = format!("{}|{}|{}", scope.collection_id, scope.source, scope.profile);
                self.records.lock().await.insert(key, records);
                Ok(())
            }

            async fn delete_hashes(
                &self,
                scope: &VectorScope,
                _hashes: &[i64],
            ) -> Result<(), DomainError> {
                self.scopes.lock().await.push(scope.clone());
                Ok(())
            }

            async fn query(
                &self,
                scope: &VectorScope,
                _embedding: Vec<f32>,
                limit: usize,
            ) -> Result<Vec<VectorMatch>, DomainError> {
                self.scopes.lock().await.push(scope.clone());
                let key = format!("{}|{}|{}", scope.collection_id, scope.source, scope.profile);
                let out = self
                    .records
                    .lock()
                    .await
                    .get(&key)
                    .map(|rows| {
                        rows.iter()
                            .take(limit)
                            .map(|r| VectorMatch {
                                metadata: r.metadata.clone(),
                                score: 0.85,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(out)
            }

            async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
                Ok(())
            }

            async fn purge_all(&self) -> Result<(), DomainError> {
                Ok(())
            }
        }

        let noop = Arc::new(NoopDeps);
        let wi_repo = Arc::new(TestWorldInfoRepo::default());
        let compiler_repo = Arc::new(TestWorldCompilerRepo::default());
        let settings_repo = Arc::new(TestSettingsRepo::new(json!({
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_url": "https://active-provider.example/v1",
                "custom_model_id": "writer-default-model"
            }
        })));
        let basic_repos = Arc::new(TestBasicRepos::default());
        let chat_repo = Arc::new(RecordingChatCompletionRepo::default());
        let secret_repo: Arc<dyn SecretRepository> =
            Arc::new(TestSecretRepository::with_entries(&[
                (SecretKeys::CUSTOM, None, "sk-active-secret"),
                (
                    SecretKeys::CUSTOM,
                    Some("secret-conn-override"),
                    "sk-conn-override",
                ),
            ]));

        let embed_recorder = Arc::new(RecordingLocalEmbeddingRepo {
            models: Mutex::new(Vec::new()),
        });
        let vector_recorder = Arc::new(RecordingVectorRepo::default());
        let embedding_service = Arc::new(EmbeddingService::new(
            noop.clone(),
            embed_recorder.clone(),
            noop.clone(),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
                .expect("ignored ios policy"),
        ));
        let tokenization_service = Arc::new(TokenizationService::new(basic_repos.clone()));
        let world_info_engine = Arc::new(WorldInfoEngineService::new(
            wi_repo.clone(),
            vector_recorder.clone(),
            embedding_service.clone(),
            tokenization_service.clone(),
        ));
        let world_compiler = Arc::new(
            WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
                .with_vector_recall(vector_recorder.clone(), embedding_service),
        );
        let chat_state_service = Arc::new(ChatStateService::new(
            basic_repos.clone(),
            settings_repo.clone(),
        ));
        let regex_service = Arc::new(RegexService::new(
            settings_repo.clone(),
            basic_repos.clone(),
            basic_repos.clone(),
        ));
        let prompt_template_service = Arc::new(
            PromptTemplateService::new(
                Arc::new(TestEjsEvaluator),
                chat_state_service.clone(),
                wi_repo.clone(),
                basic_repos.clone(),
                basic_repos.clone(),
                noop.clone(),
            )
            .with_context_repositories(basic_repos.clone(), settings_repo.clone()),
        );
        let llm_connection_service = Arc::new(LlmConnectionService::new(
            basic_repos.clone(),
            settings_repo.clone(),
        ));
        let chat_service = Arc::new(ChatCompletionService::new(
            chat_repo.clone(),
            Arc::new(PassThroughWireCodec),
            secret_repo,
            settings_repo.clone(),
            Arc::new(NoopPromptCacheRepo),
            Arc::new(GenerationRuntime::new(None, false)),
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
                .expect("ignored ios policy"),
        ));

        let compiler = ContextCompilerService::new(
            world_info_engine,
            chat_state_service,
            prompt_template_service,
            regex_service,
            basic_repos.clone(),
            basic_repos.clone(),
            noop,
            basic_repos.clone(),
            settings_repo.clone(),
            tokenization_service,
            llm_connection_service,
        )
        .with_world_compiler(world_compiler)
        .with_world_compiler_chat_completion(chat_service);

        let book = "SettingsPropagationBook";
        wi_repo
            .put_book(
                book,
                vec![make_entry(
                    book,
                    1,
                    "星轨星盘",
                    &["星盘"],
                    "星轨星盘用于校准深空跃迁航道。",
                    false,
                )],
            )
            .await;

        *basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-wc-settings" } }),
            json!({ "is_user": true, "mes": "检查星轨星盘状态。" }),
        ];

        // Configure all WorldCompilerSettings fields including HarrierOss270M,
        // out-of-range values to verify clamping, and agent_model_override.
        let native_settings = TauriTavernSettings {
            world_compiler: WorldCompilerSettings {
                mode: Some("compiler_llm".to_string()),
                auto_vector_index_enabled: true,
                local_embedding_model: LocalEmbeddingModel::HarrierOss270M.id().to_string(),
                adaptive_retrieval_agent_enabled: false,
                offline_llm_compile_enabled: true,
                agent_max_steps: 9,             // clamps to 4
                agent_max_total_tokens: 99_999, // preserve explicit large budgets
                agent_timeout_ms: 99_999,       // clamps to 60_000
                vector_top_k: 200,              // clamps to 128
                vector_min_score: 0.99,         // clamps to 0.90
                agent_model_override: Some("  deepseek-flash  ".to_string()),
                embedding_source: tt_domain::models::settings::WorldCompilerEmbeddingSource::Local,
                api: None,
            },
            ..Default::default()
        };
        settings_repo
            .save_tauritavern_settings(&native_settings)
            .await
            .expect("save native settings");

        // A. Active-connection path: verify agent_model_override wins over writer model &
        //    all clamped knobs + HarrierOss270M appear in diagnostics and vector scopes.
        let compiled_active = compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-wc-settings.jsonl".to_string(),
                }),
                stable_chat_id: "chat-wc-settings".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                model_id: Some("writer-expensive-model".to_string()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await
            .expect("active-connection compile succeeds");

        let trace_active = compiled_active
            .provenance
            .world_info_trace
            .as_ref()
            .expect("world_info_trace present");
        assert!(
            trace_active.diagnostics.iter().any(|d| {
                d == "world_compiler: using configured agent_model_override=deepseek-flash"
            }),
            "expected agent_model_override diagnostic in active path: {:?}",
            trace_active.diagnostics
        );
        assert!(
            trace_active.diagnostics.iter().any(|d| {
                d.contains("embedding_model=microsoft/harrier-oss-v1-270m")
                    && d.contains("auto_vec=true")
                    && d.contains("vec_top_k=128")
                    && d.contains("vec_min_score=0.90")
                    && d.contains("adaptive_agent=false")
                    && d.contains("agent_max_steps=4")
                    && d.contains("agent_max_total_tokens=99999")
                    && d.contains("agent_timeout_ms=60000")
                    && d.contains("agent_steps=")
                    && d.contains("agent_tools=")
                    && d.contains("agent_discovered=")
                    && d.contains("agent_skipped_sufficient=")
                    && d.contains("agent_zero_hit_rescue=")
                    && d.contains("agent_budget_capped=")
                    && d.contains("agent_prompt_tok=")
                    && d.contains("agent_completion_tok=")
                    && d.contains("llm_ms=")
                    && d.contains("bg_vec_sync=[")
            }),
            "expected forwarded & clamped WorldCompilerSettings + full telemetry in diagnostics: {:?}",
            trace_active.diagnostics
        );
        {
            let calls = chat_repo.calls.lock().await;
            assert_eq!(
                calls.len(),
                1,
                "expected 1 compiler LLM call in active path"
            );
            assert_eq!(
                calls[0].payload["model"], "deepseek-flash",
                "agent_model_override must override writer model in active-connection path"
            );
        }

        // B. Explicit-connection (`connection_ref`) path: verify agent_model_override ALSO wins!
        chat_repo.calls.lock().await.clear();
        let conn_override = LlmConnectionDefinition {
            schema_version: LLM_CONNECTION_SCHEMA_VERSION,
            kind: LLM_CONNECTION_KIND.to_string(),
            id: LlmConnectionId::parse("conn-override").expect("valid conn id"),
            display_name: "Override Conn".to_string(),
            description: None,
            provider: LlmConnectionProvider {
                chat_completion_source: "custom".to_string(),
                custom_api_format: Some("openai_responses".to_string()),
            },
            endpoint: LlmConnectionEndpoint {
                base_url: Some("https://conn-override.example/v1".to_string()),
                source_specific: BTreeMap::new(),
            },
            auth: LlmConnectionAuth {
                secret_ref: Some(LlmConnectionSecretRef {
                    key: SecretKeys::CUSTOM.to_string(),
                    id: "secret-conn-override".to_string(),
                    label_snapshot: None,
                }),
            },
            routing: LlmConnectionRouting {
                reverse_proxy: None,
            },
            adapter_hints: LlmConnectionAdapterHints::default(),
            capabilities: LlmConnectionCapabilities::default(),
        };
        basic_repos
            .save_connection(&conn_override)
            .await
            .expect("save override connection");

        let compiled_explicit = compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-wc-settings.jsonl".to_string(),
                }),
                stable_chat_id: "chat-wc-settings".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                connection_ref: Some("conn-override".to_string()),
                model_id: Some("writer-conn-model".to_string()),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await
            .expect("explicit-connection compile succeeds");
        assert!(
            compiled_explicit
                .provenance
                .world_info_trace
                .as_ref()
                .is_some_and(|t| t.diagnostics.iter().any(|d| {
                    d == "world_compiler: using configured agent_model_override=deepseek-flash"
                })),
            "expected agent_model_override diagnostic in explicit-connection path"
        );
        {
            let calls = chat_repo.calls.lock().await;
            assert_eq!(
                calls.len(),
                1,
                "expected 1 compiler LLM call in explicit-connection path"
            );
            assert_eq!(
                calls[0].payload["model"], "deepseek-flash",
                "agent_model_override must override writer model in explicit-connection path"
            );
            assert_eq!(calls[0].base_url, "https://conn-override.example/v1");
        }

        // C. Verify unified LocalEmbeddingModel propagation into WorldInfoEngineService
        //    (Legacy Agent mode hybrid recall path) uses HarrierOss270M, NOT Qwen default!
        vector_recorder.scopes.lock().await.clear();
        embed_recorder.models.lock().await.clear();
        let _compiled_legacy_agent = compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是旁白。")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "深空航道该如何校准？"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                compilation_mode: CompilationMode::Agent,
                include_world_info: true,
                world_info_compiler_mode: Some(WorldInfoCompilerMode::Legacy),
                ..Default::default()
            })
            .await
            .expect("legacy agent compile succeeds");
        {
            let scopes = vector_recorder.scopes.lock().await;
            assert!(
                scopes.iter().any(|s| s
                    .profile
                    .contains(LocalEmbeddingModel::HarrierOss270M.profile())),
                "Legacy Agent WorldInfoActivationRequest must query vector scope with HarrierOss270M profile, got: {scopes:?}"
            );
            assert!(
                scopes.iter().all(|s| !s
                    .profile
                    .contains(LocalEmbeddingModel::Qwen3Embedding06B.profile())),
                "Legacy Agent WorldInfoActivationRequest must NOT fall back to hardcoded Qwen default: {scopes:?}"
            );
        }

        // D. Verify NaN vector_min_score falls back to 0.35 and low bounds clamp cleanly
        //    (vec_top_k=8, agent_max_steps=1, agent_max_total_tokens=2000, agent_timeout_ms=2000).
        let clamped_low_settings = TauriTavernSettings {
            world_compiler: WorldCompilerSettings {
                mode: Some("compiler_local".to_string()),
                auto_vector_index_enabled: false,
                local_embedding_model: "unknown/invalid-model".to_string(),
                adaptive_retrieval_agent_enabled: true,
                offline_llm_compile_enabled: false,
                agent_max_steps: 0,          // clamps to 1
                agent_max_total_tokens: 500, // clamps to 2_000
                agent_timeout_ms: 500,       // clamps to 2_000
                vector_top_k: 2,             // clamps to 8
                vector_min_score: f32::NAN,  // falls back to 0.35
                agent_model_override: None,
                embedding_source: tt_domain::models::settings::WorldCompilerEmbeddingSource::Local,
                api: None,
            },
            ..Default::default()
        };
        settings_repo
            .save_tauritavern_settings(&clamped_low_settings)
            .await
            .expect("save low-clamped settings");
        let compiled_low = compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是旁白。")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "检查星盘。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                ..Default::default()
            })
            .await
            .expect("clamped-low compile succeeds");
        let low_trace = compiled_low
            .provenance
            .world_info_trace
            .as_ref()
            .expect("low trace present");
        assert!(
            low_trace.diagnostics.iter().any(|d| {
                d.contains("embedding_model=Qwen/Qwen3-Embedding-0.6B")
                    && d.contains("auto_vec=false")
                    && d.contains("vec_top_k=8")
                    && d.contains("vec_min_score=0.35")
                    && d.contains("adaptive_agent=true")
                    && d.contains("agent_max_steps=1")
                    && d.contains("agent_max_total_tokens=2000")
                    && d.contains("agent_timeout_ms=2000")
                    && d.contains("agent_steps=0")
                    && d.contains("agent_tools=0")
                    && d.contains("agent_discovered=0")
                    && d.contains("agent_skipped_sufficient=false")
                    && d.contains("agent_zero_hit_rescue=false")
                    && d.contains("agent_budget_capped=false")
                    && d.contains("agent_prompt_tok=0")
                    && d.contains("agent_completion_tok=0")
                    && d.contains("llm_ms=0")
                    && d.contains("bg_vec_sync=[]")
            }),
            "expected invalid model fallback + low clamps + zeroed telemetry in diagnostics: {:?}",
            low_trace.diagnostics
        );

        // E. Verify in-range vNext.9 production knobs (`agent_max_steps = 4`,
        //    `agent_max_total_tokens = 16000`, `agent_timeout_ms = 15000`) pass through verbatim.
        let exact_vnext9_settings = TauriTavernSettings {
            world_compiler: WorldCompilerSettings {
                mode: Some("compiler_local".to_string()),
                auto_vector_index_enabled: false,
                local_embedding_model: LocalEmbeddingModel::Qwen3Embedding06B.id().to_string(),
                adaptive_retrieval_agent_enabled: true,
                offline_llm_compile_enabled: true,
                agent_max_steps: 4,
                agent_max_total_tokens: 16_000,
                agent_timeout_ms: 15_000,
                vector_top_k: 48,
                vector_min_score: 0.40,
                agent_model_override: None,
                embedding_source: Default::default(),
                api: None,
            },
            ..Default::default()
        };
        settings_repo
            .save_tauritavern_settings(&exact_vnext9_settings)
            .await
            .expect("save exact vNext.9 settings");
        let compiled_exact = compiler
            .compile_chat_context(CompileChatContextInput {
                inline_preset: Some(simple_preset("你是旁白。")),
                inline_messages: Some(vec![json!({
                    "is_user": true,
                    "mes": "检查星盘。"
                })]),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                ..Default::default()
            })
            .await
            .expect("exact vNext.9 compile succeeds");
        let exact_trace = compiled_exact
            .provenance
            .world_info_trace
            .as_ref()
            .expect("exact trace present");
        assert!(
            exact_trace.diagnostics.iter().any(|d| {
                d.contains("adaptive_agent=true")
                    && d.contains("agent_max_steps=4")
                    && d.contains("agent_max_total_tokens=16000")
                    && d.contains("agent_timeout_ms=15000")
                    && d.contains("vec_top_k=48")
                    && d.contains("vec_min_score=0.40")
            }),
            "expected in-range vNext.9 knobs to pass through verbatim: {:?}",
            exact_trace.diagnostics
        );
    }

    #[tokio::test]
    async fn vnext13_offline_llm_compile_plumbing_and_conditional_edge_evaluation_through_context_compiler()
     {
        struct ConditionalAndCompileMockLlm {
            status_for_e1: Mutex<String>,
            agent_calls: AtomicUsize,
            compile_calls: AtomicUsize,
        }

        #[async_trait]
        impl WorldCompilerLlmClient for ConditionalAndCompileMockLlm {
            async fn complete(
                &self,
                req: CompilerLlmRequest,
            ) -> Result<CompilerLlmResponse, ApplicationError> {
                if req.user_prompt.contains("CANDIDATES (") {
                    self.agent_calls.fetch_add(1, Ordering::SeqCst);
                    let status = self.status_for_e1.lock().await.clone();
                    let first_unit_id = req
                        .user_prompt
                        .lines()
                        .find_map(|line| {
                            let rest = line.strip_prefix('[')?;
                            let end = rest.find(']')?;
                            Some(rest[..end].to_string())
                        })
                        .unwrap_or_default();
                    let body = json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [first_unit_id],
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": [first_unit_id],
                        "lookup_queries": [],
                        "conditional_edge_decisions": [
                            { "edge_id": "E1", "status": status, "reason": "context_compiler_test" }
                        ],
                        "synthesized_craft_and_rules": null
                    });
                    return Ok(CompilerLlmResponse {
                        text: body.to_string(),
                        prompt_tokens: 150,
                        completion_tokens: 45,
                    });
                }

                // Background offline LLM semantic compile request: return valid minimal compiler JSON.
                self.compile_calls.fetch_add(1, Ordering::SeqCst);
                let compile_json = json!({
                    "role_kind": "declarative_entity",
                    "core_card": "银月短刃：仅在满月之夜触发月蚀仪式。",
                    "disambiguation_hints": ["银月短刃", "满月"],
                    "units": [
                        {
                            "title": "银月短刃",
                            "unit_kind": "entity_facet",
                            "facet": "core",
                            "domain_slot": "entity:core",
                            "compact_text": "银月短刃（CTX_DAGGER_01）只有在满月之夜才会触发【月蚀仪式】。",
                            "activation_condition": "When 银月短刃 is present in scene",
                            "trigger_intents": ["银月短刃"]
                        }
                    ],
                    "triples": [],
                    "dependencies": [
                        {
                            "target_mention": "月蚀仪式",
                            "relation": "triggers",
                            "polarity": "positive",
                            "activation_confidence": 0.95,
                            "activation_condition": "只有在满月之夜"
                        }
                    ]
                });
                Ok(CompilerLlmResponse {
                    text: compile_json.to_string(),
                    prompt_tokens: 200,
                    completion_tokens: 80,
                })
            }
        }

        let book = "V13ContextCompilerBook";
        let mock_llm = Arc::new(ConditionalAndCompileMockLlm {
            status_for_e1: Mutex::new("unsatisfied".to_string()),
            agent_calls: AtomicUsize::new(0),
            compile_calls: AtomicUsize::new(0),
        });
        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_llm"
                }
            }),
            Some(mock_llm.clone()),
        );

        // Long foreground entry (> 220 tokens) so `maybe_schedule_background_llm_compile` finds
        // an eligible `LocalHeuristic` upgrade candidate when `offline_llm_compile_enabled = true`.
        let long_dagger_body = format!(
            "银月短刃（CTX_DAGGER_01）是银月议会以星铁打造的祭仪短刀。银月短刃只有在满月之夜才会触发【月蚀仪式】。\n{}",
            "这柄短刃平时收藏在静谧礼拜堂的黑曜石陈列盒中，护手雕有双翼弯月徽记，刃身镌刻古老历法刻度，守夜学者定期使用松节油保养以维持光泽。".repeat(8)
        );
        let dagger = make_entry(book, 1, "银月短刃", &["银月短刃"], &long_dagger_body, false);
        assert!(
            dagger.token_count > 220,
            "fixture must exceed 220-token LLM upgrade threshold, got {}",
            dagger.token_count
        );
        let eclipse = make_entry(
            book,
            2,
            "月蚀仪式",
            &["月蚀仪式"],
            "月蚀仪式（CTX_ECLIPSE_02）会立刻唤醒受术者体内的【赤月血脉】。",
            false,
        );
        let bloodline = make_entry(
            book,
            3,
            "赤月血脉",
            &["赤月血脉"],
            "赤月血脉（CTX_BLOODLINE_03）赋予红月凝滞之力。",
            false,
        );
        harness
            .wi_repo
            .put_book(book, vec![dagger, eclipse, bloodline])
            .await;

        // Part A: `offline_llm_compile_enabled = false`, new moon (`E1: unsatisfied`).
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-v13-cond-a" } }),
            json!({ "is_user": true, "mes": "今天是新月，不是满月。我拿起银月短刃。" }),
        ];
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    mode: Some("compiler_llm".to_string()),
                    auto_vector_index_enabled: false,
                    adaptive_retrieval_agent_enabled: true,
                    offline_llm_compile_enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("save settings with offline_llm_compile_enabled=false");

        let compiled_unsat = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-v13-cond-a.jsonl".to_string(),
                }),
                stable_chat_id: "chat-v13-cond-a".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await
            .expect("Part A compile succeeds");

        assert_eq!(
            mock_llm.agent_calls.load(Ordering::SeqCst),
            1,
            "Part A must invoke Agent once to adjudicate conditional edge E1"
        );
        let tail_unsat = join_segment_texts(
            &compiled_unsat,
            compiled_unsat.history_end_index..compiled_unsat.messages.len(),
        );
        assert!(
            tail_unsat.contains("CTX_DAGGER_01"),
            "Part A must keep source unit:\n{tail_unsat}"
        );
        assert!(
            !tail_unsat.contains("CTX_ECLIPSE_02") && !tail_unsat.contains("CTX_BLOODLINE_03"),
            "Part A unsatisfied E1 must block downstream:\n{tail_unsat}"
        );
        let trace_a = compiled_unsat
            .provenance
            .world_info_trace
            .as_ref()
            .expect("Part A trace present");
        assert!(
            trace_a.diagnostics.iter().any(|d| {
                d.contains("llm=true")
                    && d.contains("offline_llm_compile=false")
                    && d.contains("cond_eval=1")
                    && d.contains("cond_unsat=1")
                    && d.contains("bg_llm_compile=[]")
            }),
            "Part A must record llm=true, offline_llm_compile=false, cond_unsat=1, empty bg_llm_compile: {:?}",
            trace_a.diagnostics
        );
        assert_eq!(
            mock_llm.compile_calls.load(Ordering::SeqCst),
            0,
            "offline_llm_compile_enabled=false must never spawn background LLM compile"
        );

        // Part B: `offline_llm_compile_enabled = true`, full moon (`E1: satisfied`).
        *mock_llm.status_for_e1.lock().await = "satisfied".to_string();
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-v13-cond-b" } }),
            json!({ "is_user": true, "mes": "今晚是满月之夜。我拿起银月短刃。" }),
        ];
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    mode: Some("compiler_llm".to_string()),
                    auto_vector_index_enabled: false,
                    adaptive_retrieval_agent_enabled: true,
                    offline_llm_compile_enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("save settings with offline_llm_compile_enabled=true");

        let compiled_sat = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-v13-cond-b.jsonl".to_string(),
                }),
                stable_chat_id: "chat-v13-cond-b".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await
            .expect("Part B compile succeeds");

        assert_eq!(
            mock_llm.agent_calls.load(Ordering::SeqCst),
            2,
            "Part B must invoke Agent once (total 2 agent calls)"
        );
        let tail_sat = join_segment_texts(
            &compiled_sat,
            compiled_sat.history_end_index..compiled_sat.messages.len(),
        );
        for expected in ["CTX_DAGGER_01", "CTX_ECLIPSE_02", "CTX_BLOODLINE_03"] {
            assert!(
                tail_sat.contains(expected),
                "Part B satisfied E1 must deliver full chain `{expected}`:\n{tail_sat}"
            );
        }
        let trace_b = compiled_sat
            .provenance
            .world_info_trace
            .as_ref()
            .expect("Part B trace present");
        assert!(
            trace_b.diagnostics.iter().any(|d| {
                d.contains("llm=true")
                    && d.contains("offline_llm_compile=true")
                    && d.contains("cond_eval=1")
                    && d.contains("cond_sat=1")
                    && d.contains(&format!("bg_llm_compile=[{book}]"))
            }),
            "Part B must queue background LLM compile and report cond_sat=1: {:?}",
            trace_b.diagnostics
        );

        // Wait briefly for the spawned background LLM compile task to finish upgrading uid 1.
        for _ in 0..40 {
            if mock_llm.compile_calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            mock_llm.compile_calls.load(Ordering::SeqCst) >= 1,
            "background LLM compile task must execute offline LLM upgrade"
        );
    }

    #[tokio::test]
    async fn default_compiler_llm_chat_background_invalid_json_governs_untriggered_entry_without_blocking_or_agent_budget_leak()
     {
        use crate::services::world_compiler_service::{
            BackgroundLlmGovernanceConfig, CompilerLlmRequest, CompilerLlmResponse,
        };
        use std::sync::atomic::AtomicI64;

        struct ChatBgInvalidJsonMockLlm {
            route: std::sync::Mutex<String>,
            invalid_uids: std::sync::Mutex<HashSet<i64>>,
            compile_calls_by_uid: std::sync::Mutex<HashMap<i64, usize>>,
            agent_calls: AtomicUsize,
        }

        #[async_trait]
        impl WorldCompilerLlmClient for ChatBgInvalidJsonMockLlm {
            async fn complete(
                &self,
                req: CompilerLlmRequest,
            ) -> Result<CompilerLlmResponse, ApplicationError> {
                if req.system_prompt.contains("offline WorldInfo IR compiler") {
                    let parsed: Value =
                        serde_json::from_str(&req.user_prompt).unwrap_or(Value::Null);
                    let uid = parsed["uid"].as_i64().unwrap_or(-1);
                    *self
                        .compile_calls_by_uid
                        .lock()
                        .unwrap()
                        .entry(uid)
                        .or_default() += 1;
                    if self.invalid_uids.lock().unwrap().contains(&uid) {
                        return Ok(CompilerLlmResponse {
                            text: "invalid-json SECRET_CHAT_BODY_991 sk-live-secret-do-not-log"
                                .to_string(),
                            prompt_tokens: 506,
                            completion_tokens: 18,
                        });
                    }
                    let unit_id = parsed["units"][0]["unit_id"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    return Ok(CompilerLlmResponse {
                        text: json!({
                            "core_card": format!("核心摘要#{uid}"),
                            "units": [{
                                "unit_id": unit_id,
                                "title": format!("条目#{uid}"),
                                "compact_text": "已离线语义编译。"
                            }],
                            "triples": [],
                            "dependencies": []
                        })
                        .to_string(),
                        prompt_tokens: 506,
                        completion_tokens: 40,
                    });
                }

                self.agent_calls.fetch_add(1, Ordering::SeqCst);
                Ok(CompilerLlmResponse {
                    text: json!({
                        "action": "finish",
                        "selected_world_facts": [],
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": []
                    })
                    .to_string(),
                    prompt_tokens: 120,
                    completion_tokens: 24,
                })
            }

            async fn route_identity(&self) -> String {
                self.route.lock().unwrap().clone()
            }
        }

        let mock_llm = Arc::new(ChatBgInvalidJsonMockLlm {
            route: std::sync::Mutex::new("chat-route-alpha".to_string()),
            invalid_uids: std::sync::Mutex::new([1].into_iter().collect()),
            compile_calls_by_uid: std::sync::Mutex::new(HashMap::new()),
            agent_calls: AtomicUsize::new(0),
        });
        let clock_ms = Arc::new(AtomicI64::new(2_000_000));
        let clock_clone = Arc::clone(&clock_ms);

        let mut harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_llm"
                }
            }),
            Some(mock_llm.clone()),
        );
        let governed_wc = Arc::new(
            WorldCompilerService::new(harness.wi_repo.clone(), harness.compiler_repo.clone())
                .with_background_llm_governance_and_clock(
                    BackgroundLlmGovernanceConfig {
                        max_entry_attempts: 3,
                        base_backoff_ms: 60_000,
                        max_backoff_ms: 300_000,
                        ..Default::default()
                    },
                    Arc::new(move || clock_clone.load(Ordering::SeqCst)),
                ),
        );
        harness.world_compiler = governed_wc.clone();
        harness.compiler = harness.compiler.with_world_compiler(governed_wc);

        // Default CompilerLlm settings (offline_llm_compile_enabled defaults to true).
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    mode: Some("compiler_llm".to_string()),
                    auto_vector_index_enabled: false,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("save default compiler_llm settings");

        // Untriggered ~506-token foreground entry (keyword "深海遗迹" never appears in chat).
        let book = "未触发五百Token治理书";
        let untriggered_body = "深海遗迹是沉没于极北海渊下的古文明观测站，内部记载潮汐历法、秘银星轨与远古守望者规约，正文刻意保持在五百 token 左右。".repeat(14);
        let entry_506 = make_entry(book, 1, "深海遗迹", &["深海遗迹"], &untriggered_body, false);
        assert!(
            entry_506.token_count >= 450,
            "expected ~506-token untriggered entry, got {}",
            entry_506.token_count
        );
        harness
            .wi_repo
            .put_book(book, vec![entry_506.clone()])
            .await;

        // 3 consecutive normal chat turns with non-matching casual text: MUST incur 1/0/0 calls!
        let mut per_turn_bg_calls = Vec::new();
        for turn in 0..3 {
            clock_ms.store(2_000_000 + turn * 5_000, Ordering::SeqCst);
            *harness.basic_repos.persisted_chat.lock().await = vec![
                json!({ "chat_metadata": { "integrity": format!("chat-bg-gov-{turn}") } }),
                json!({ "is_user": true, "mes": "今天天气真好，我们去集市买点面包吧。" }),
            ];
            let before = *mock_llm
                .compile_calls_by_uid
                .lock()
                .unwrap()
                .get(&1)
                .unwrap_or(&0);
            let compiled = harness
                .compiler
                .compile_chat_context(CompileChatContextInput {
                    chat_ref: Some(AgentChatRef::Character {
                        character_id: "Alice".to_string(),
                        file_name: format!("chat-bg-gov-{turn}.jsonl"),
                    }),
                    stable_chat_id: format!("chat-bg-gov-{turn}"),
                    inline_preset: Some(simple_preset("你是旁白。")),
                    extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                    include_world_info: true,
                    read_only_preview: false,
                    ..Default::default()
                })
                .await
                .expect("chat compile succeeds without blocking");
            harness
                .world_compiler
                .wait_for_background_llm_compiles()
                .await;
            let after = *mock_llm
                .compile_calls_by_uid
                .lock()
                .unwrap()
                .get(&1)
                .unwrap_or(&0);
            per_turn_bg_calls.push(after - before);

            let trace = compiled
                .provenance
                .world_info_trace
                .as_ref()
                .expect("trace present");
            // Background governance must never leak raw body/secrets into diagnostics,
            // nor charge online Agent token counters.
            for diag in &trace.diagnostics {
                assert!(
                    !diag.contains("SECRET_CHAT_BODY_991") && !diag.contains("sk-live-secret"),
                    "chat diagnostics leaked body/secret: {diag}"
                );
            }
            assert!(
                trace
                    .diagnostics
                    .iter()
                    .any(|d| d.contains("agent_prompt_tok=0")
                        && d.contains("agent_completion_tok=0")),
                "background offline LLM compile tokens MUST NOT charge online Agent budget: {:?}",
                trace.diagnostics
            );
        }
        assert_eq!(
            per_turn_bg_calls,
            vec![1, 0, 0],
            "reproduced 506-token invalid-json entry must drop from 1/1/1 to 1/0/0"
        );

        // Read-only preview MUST remain completely unaffected and incur 0 background calls.
        let before_preview = *mock_llm
            .compile_calls_by_uid
            .lock()
            .unwrap()
            .get(&1)
            .unwrap_or(&0);
        let preview = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-bg-gov-preview.jsonl".to_string(),
                }),
                stable_chat_id: "chat-bg-gov-preview".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: true,
                ..Default::default()
            })
            .await
            .expect("read_only_preview succeeds");
        harness
            .world_compiler
            .wait_for_background_llm_compiles()
            .await;
        assert_eq!(
            *mock_llm
                .compile_calls_by_uid
                .lock()
                .unwrap()
                .get(&1)
                .unwrap_or(&0),
            before_preview
        );
        assert!(
            preview
                .provenance
                .world_info_trace
                .as_ref()
                .is_some_and(|t| t
                    .diagnostics
                    .iter()
                    .any(|d| d.contains("read_only_preview")))
        );

        // Adding a sibling untriggered entry uid=2 in the same book schedules the book, upgrades
        // uid=2, and NEVER bypasses uid=1's cooldown!
        let sibling_2 = make_entry(
            book,
            2,
            "苍穹星图",
            &["苍穹星图"],
            &format!("苍穹星图记录极光与星潮。{untriggered_body}"),
            false,
        );
        harness
            .wi_repo
            .put_book(book, vec![entry_506, sibling_2])
            .await;
        clock_ms.store(2_000_000 + 15_000, Ordering::SeqCst);
        let _ = harness
            .compiler
            .compile_chat_context(CompileChatContextInput {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat-bg-gov-sib.jsonl".to_string(),
                }),
                stable_chat_id: "chat-bg-gov-sib".to_string(),
                inline_preset: Some(simple_preset("你是旁白。")),
                extra_world_books: vec![(WorldBookScope::Global, book.to_string())],
                include_world_info: true,
                read_only_preview: false,
                ..Default::default()
            })
            .await
            .expect("sibling chat compile succeeds");
        harness
            .world_compiler
            .wait_for_background_llm_compiles()
            .await;
        assert_eq!(
            *mock_llm
                .compile_calls_by_uid
                .lock()
                .unwrap()
                .get(&1)
                .unwrap_or(&0),
            1,
            "uid=1 MUST NOT be called when sibling uid=2 triggers same-book scheduling"
        );
        assert_eq!(
            *mock_llm
                .compile_calls_by_uid
                .lock()
                .unwrap()
                .get(&2)
                .unwrap_or(&0),
            1,
            "sibling uid=2 MUST upgrade normally"
        );

        let snap = harness.world_compiler.background_llm_governance_snapshot();
        assert_eq!(snap.total_llm_calls, 2);
        assert_eq!(snap.total_succeeded_entries, 1);
        assert_eq!(snap.total_failed_entries, 1);
        assert_eq!(snap.reported_prompt_tokens, 1012);
        assert_eq!(snap.reported_completion_tokens, 58);
        assert!(!snap.accounting_has_estimates);
    }

    #[tokio::test]
    async fn compile_chat_context_cross_turn_memory_stable_prefix_conditional_flip_and_isolation() {
        use crate::services::world_compiler_service::{CompilerLlmRequest, CompilerLlmResponse};
        use tt_domain::models::world_info::WorldEntry;

        struct CrossTurnScriptedLlm {
            route: std::sync::Mutex<String>,
            fail_next: std::sync::Mutex<bool>,
            decision_status: std::sync::Mutex<String>,
            captured_prompts: std::sync::Mutex<Vec<CompilerLlmRequest>>,
        }

        #[async_trait]
        impl WorldCompilerLlmClient for CrossTurnScriptedLlm {
            async fn complete(
                &self,
                req: CompilerLlmRequest,
            ) -> Result<CompilerLlmResponse, ApplicationError> {
                if req.system_prompt.contains("offline WorldInfo IR compiler") {
                    return Ok(CompilerLlmResponse {
                        text: "{}".to_string(),
                        prompt_tokens: 100,
                        completion_tokens: 10,
                    });
                }
                self.captured_prompts.lock().unwrap().push(req.clone());
                if *self.fail_next.lock().unwrap() {
                    return Err(ApplicationError::Transient(
                        "simulated upstream timeout".to_string(),
                    ));
                }
                // Extract the first presented candidate unit_id from `CANDIDATES (...)` (`[unit_id] #1 ...`).
                let first_unit_id = req
                    .user_prompt
                    .lines()
                    .find_map(|line| {
                        let rest = line.strip_prefix('[')?;
                        let (id, tail) = rest.split_once("] #1 ")?;
                        (!tail.is_empty()).then(|| id.to_string())
                    })
                    .unwrap_or_default();
                let has_e1 = req.user_prompt.contains("id=E1");
                let status = self.decision_status.lock().unwrap().clone();
                let cond_decisions = if has_e1 {
                    json!([{ "edge_id": "E1", "status": status, "reason": "按本轮实时上下文裁决" }])
                } else {
                    json!([])
                };
                let selected = if first_unit_id.is_empty() {
                    json!([])
                } else {
                    json!([first_unit_id])
                };
                Ok(CompilerLlmResponse {
                    text: json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": selected,
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": [],
                        "lookup_queries": [],
                        "conditional_edge_decisions": cond_decisions,
                        "synthesized_craft_and_rules": null
                    })
                    .to_string(),
                    prompt_tokens: 520,
                    completion_tokens: 55,
                })
            }

            async fn route_identity(&self) -> String {
                self.route.lock().unwrap().clone()
            }
        }

        let llm = Arc::new(CrossTurnScriptedLlm {
            route: std::sync::Mutex::new("route-alpha".to_string()),
            fail_next: std::sync::Mutex::new(false),
            decision_status: std::sync::Mutex::new("unsatisfied".to_string()),
            captured_prompts: std::sync::Mutex::new(Vec::new()),
        });

        let harness = build_test_harness(
            json!({
                "world_info_settings": {
                    "world_info_compiler_mode": "compiler_llm"
                }
            }),
            Some(llm.clone()),
        );
        harness
            .settings_repo
            .save_tauritavern_settings(&TauriTavernSettings {
                world_compiler: WorldCompilerSettings {
                    mode: Some("compiler_llm".to_string()),
                    auto_vector_index_enabled: false,
                    offline_llm_compile_enabled: false,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 3,
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("save compiler_llm settings");

        let book = "跨回合场景记忆测试书";
        let make_chain_entry = |uid: i64, comment: &str, keys: &[&str], content: &str| {
            let mut e: WorldEntry = make_entry(book, uid, comment, keys, content, false);
            e.prevent_recursion = true;
            if (2..=4).contains(&uid) {
                e.exclude_recursion = true;
            }
            e
        };
        let hop1 = make_chain_entry(
            1,
            "滴血银匕",
            &["银匕首"],
            "滴血银匕：一柄仪祭短刃，刃身中央有一道血槽；每当凹槽沾染鲜血时，立刻唤醒月蚀仪式（HOP1_SILVER_DAGGER）。",
        );
        let hop2 = make_chain_entry(
            2,
            "月蚀仪式",
            &["月蚀仪式"],
            "月蚀仪式：禁忌共鸣术式，三息内强制唤醒赤月血脉（HOP2_ECLIPSE_RITUAL）。",
        );
        let hop3 = make_chain_entry(
            3,
            "赤月血脉",
            &["赤月血脉"],
            "赤月血脉：守夜人后裔血统，必然引动血脉觉醒检定（HOP3_CRIMSON_BLOODLINE）。",
        );
        let hop4 = make_chain_entry(
            4,
            "血脉觉醒检定",
            &["血脉觉醒检定"],
            "血脉觉醒检定｜玩法判定规则：检定公式 2d6 + 意志 >= 9，失败陷入红月狂化（HOP4_AWAKENING_CHECK）。",
        );
        let tavern = make_chain_entry(
            5,
            "旧港口酒馆",
            &["旧港口酒馆", "热麦酒"],
            "旧港口酒馆：雾港石阶尽头的老木屋，招牌热麦酒 3 铜币（SIMPLE_TAVERN_FACT）。",
        );
        let dyn_entry = make_chain_entry(
            6,
            "动态天气石",
            &["银匕首"],
            "<% if (getvar('rain')) { %>暴雨<% } else { %>晴朗<% } %> 动态天气石（DYN_STONE_6）。",
        );
        harness
            .wi_repo
            .put_book(
                book,
                vec![
                    hop1.clone(),
                    hop2.clone(),
                    hop3.clone(),
                    hop4.clone(),
                    tavern.clone(),
                    dyn_entry.clone(),
                ],
            )
            .await;

        let brief_text = |ctx: &CompiledContext| -> String {
            ctx.messages
                .iter()
                .map(super::messages::message_plain_text)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let diags = |ctx: &CompiledContext| -> Vec<String> {
            ctx.provenance
                .world_info_trace
                .as_ref()
                .map(|t| t.diagnostics.clone())
                .unwrap_or_default()
        };

        // Helper boxing each compile call so sequential `.await` calls in tests never bloat one
        // single debug-mode async stack frame.
        fn run_compile<'a>(
            compiler: &'a ContextCompilerService,
            input: CompileChatContextInput,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<CompiledContext, ApplicationError>> + 'a>,
        > {
            Box::pin(compiler.compile_chat_context(input))
        }

        // 1. Forward continuous turns: Turn 1 observe (`unsatisfied` -> 1/4) -> Turn 2 blood trigger
        //    (`satisfied` -> 4/4). Verifies stable prefix, non-binding scene hint, dynamic exclusion,
        //    and fresh condition re-evaluation without caching `unsatisfied`.
        let chat_a = AgentChatRef::Character {
            character_id: "Alice".to_string(),
            file_name: "chat-cross-turn-a.jsonl".to_string(),
        };
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "我隔着玻璃柜远观那柄银匕首。" }),
        ];
        {
            let t1 = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("Turn 1 succeeds");
            let t1_text = brief_text(&t1);
            assert!(t1_text.contains("HOP1_SILVER_DAGGER"));
            assert!(!t1_text.contains("HOP2_ECLIPSE_RITUAL"));
            assert!(
                diags(&t1).iter().any(
                    |d| d.contains("planner turn_memory: status=miss reason=no_prior_snapshot")
                ),
                "Turn 1 diagnostics: {:?}",
                diags(&t1)
            );
        }
        let t1_prompt = llm
            .captured_prompts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .user_prompt
            .clone();
        assert!(
            t1_prompt.find("BOOKS:").unwrap() < t1_prompt.find("CANDIDATES (").unwrap()
                && t1_prompt.find("CANDIDATES (").unwrap() < t1_prompt.find("USER:").unwrap(),
            "stable prefix must place BOOKS + CANDIDATES before USER:\n{t1_prompt}"
        );
        assert!(!t1_prompt.contains("PREV_SCENE_HINT"));

        // Turn 2: immediate continuation (assistant reply + new user blood-trigger turn).
        *llm.decision_status.lock().unwrap() = "satisfied".to_string();
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
        ];
        {
            let t2 = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("Turn 2 succeeds");
            let t2_text = brief_text(&t2);
            for marker in [
                "HOP1_SILVER_DAGGER",
                "HOP2_ECLIPSE_RITUAL",
                "HOP3_CRIMSON_BLOODLINE",
                "HOP4_AWAKENING_CHECK",
            ] {
                assert!(
                    t2_text.contains(marker),
                    "Turn 2 must freshly recall full 4/4 chain ({marker}):\n{t2_text}"
                );
            }
            assert!(
                diags(&t2).iter().any(|d| d
                    .contains("planner turn_memory: status=hit reason=continued_turn")
                    && d.contains("reused_units=1")
                    && d.contains("scene_hint_units=1")
                    && !d.contains("common_prefix_chars=0")),
                "Turn 2 must hit turn memory with reused unit, scene hint & common prefix: {:?}",
                diags(&t2)
            );
        }
        let t2_prompt = llm
            .captured_prompts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .user_prompt
            .clone();
        assert!(
            t2_prompt.contains("PREV_SCENE_HINT (non-binding cue") && t2_prompt.contains(": #1\n"),
            "Turn 2 must include non-binding #1 scene hint (excluding dynamic uid=6):\n{t2_prompt}"
        );
        assert!(
            t2_prompt.find("USER:").unwrap() < t2_prompt.find("PREV_SCENE_HINT").unwrap(),
            "PREV_SCENE_HINT must sit AFTER USER so BOOKS+CANDIDATES prefix stays stable"
        );
        // Verify real byte-identical shared prefix between Turn 1 and Turn 2 prompts.
        let shared_prefix_chars = t1_prompt
            .chars()
            .zip(t2_prompt.chars())
            .take_while(|(a, b)| a == b)
            .count();
        assert!(
            shared_prefix_chars >= t1_prompt.find("USER:").unwrap().min(100),
            "Turn 1 & Turn 2 prompts must share a substantial byte-identical prefix (got {shared_prefix_chars})"
        );

        // 2. Duplicate reroll of Turn 2 (identical messages) -> MUST MISS (`duplicate_turn`).
        {
            let t2_reroll = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("Turn 2 reroll succeeds");
            assert!(
                diags(&t2_reroll)
                    .iter()
                    .any(|d| d.contains("planner turn_memory: status=miss reason=duplicate_turn")),
                "Duplicate reroll must NOT reuse Turn 2 snapshot: {:?}",
                diags(&t2_reroll)
            );
        }

        // 3. Reverse continuous turn on Turn 3: Turn 2 had 4/4 (`satisfied`) -> Turn 3 puts dagger
        //    away and merely observes (`unsatisfied`) -> MUST hit Turn 2, NOT leak hop2..hop4!
        *llm.decision_status.lock().unwrap() = "unsatisfied".to_string();
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
            json!({ "is_user": false, "mes": "暗红月环散去后你擦干了匕首。" }),
            json!({ "is_user": true, "mes": "我把擦净的银匕首放回柜子，只静静看着它。" }),
        ];
        {
            let t3_rev = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("Turn 3 reverse succeeds");
            let t3_text = brief_text(&t3_rev);
            assert!(t3_text.contains("HOP1_SILVER_DAGGER"));
            assert!(
                !t3_text.contains("HOP2_ECLIPSE_RITUAL")
                    && !t3_text.contains("HOP3_CRIMSON_BLOODLINE")
                    && !t3_text.contains("HOP4_AWAKENING_CHECK"),
                "Reverse turn unsatisfied must NOT leak Turn 2 downstream:\n{t3_text}"
            );
            assert!(
                diags(&t3_rev).iter().any(|d| d
                    .contains("planner turn_memory: status=hit reason=continued_turn")
                    && !d.contains("scene_hint_units=0")),
                "Turn 3 reverse must hit Turn 2 with non-empty legal-candidate intersection hint while leaking zero hop2..4: {:?}",
                diags(&t3_rev)
            );
        }

        // 4. Isolation checks: different chat, different speaker, different route, different
        //    `cache_scope_suffix` -> ALL MISS!
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-b" } }),
            json!({ "is_user": true, "mes": "我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
            json!({ "is_user": false, "mes": "暗红月环散去后你擦干了匕首。" }),
            json!({ "is_user": true, "mes": "我把擦净的银匕首放回柜子，只静静看着它。" }),
            json!({ "is_user": false, "mes": "展柜重新锁上。" }),
            json!({ "is_user": true, "mes": "我再次望向银匕首。" }),
        ];
        {
            let other_chat = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(AgentChatRef::Character {
                        character_id: "Alice".to_string(),
                        file_name: "chat-cross-turn-b.jsonl".to_string(),
                    }),
                    stable_chat_id: "chat-cross-turn-b".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("Chat B succeeds");
            assert!(
                diags(&other_chat).iter().any(
                    |d| d.contains("planner turn_memory: status=miss reason=no_prior_snapshot")
                ),
                "Different stable_chat_id must be isolated: {:?}",
                diags(&other_chat)
            );
        }

        // Route, speaker, and `cache_scope_suffix` isolation on Chat A -> ALL MISS!
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
            json!({ "is_user": false, "mes": "暗红月环散去后你擦干了匕首。" }),
            json!({ "is_user": true, "mes": "我把擦净的银匕首放回柜子，只静静看着它。" }),
            json!({ "is_user": false, "mes": "展柜重新锁上。" }),
            json!({ "is_user": true, "mes": "我顺便检查银匕首的纹路。" }),
        ];
        *llm.route.lock().unwrap() = "route-beta".to_string();
        {
            let route_switch = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("route switch succeeds");
            assert!(
                diags(&route_switch).iter().any(
                    |d| d.contains("planner turn_memory: status=miss reason=no_prior_snapshot")
                ),
                "Switching LLM route must isolate turn memory: {:?}",
                diags(&route_switch)
            );
        }
        *llm.route.lock().unwrap() = "route-alpha".to_string();

        {
            let speaker_switch = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    active_character_name: Some("BobSpeaker".to_string()),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("speaker switch succeeds");
            assert!(
                diags(&speaker_switch).iter().any(
                    |d| d.contains("planner turn_memory: status=miss reason=no_prior_snapshot")
                ),
                "Switching speaker must isolate turn memory: {:?}",
                diags(&speaker_switch)
            );
        }

        {
            let suffix_switch = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    cache_scope_suffix: Some("branch-alt".to_string()),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("cache_scope_suffix switch succeeds");
            assert!(
                diags(&suffix_switch).iter().any(
                    |d| d.contains("planner turn_memory: status=miss reason=no_prior_snapshot")
                ),
                "Different cache_scope_suffix must isolate turn memory: {:?}",
                diags(&suffix_switch)
            );
        }

        // 5. History edit (modifying an earlier turn's text while keeping same turn count) ->
        //    MUST MISS (`history_mismatch`), never guessing by length!
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "【已编辑】我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
            json!({ "is_user": false, "mes": "暗红月环散去后你擦干了匕首。" }),
            json!({ "is_user": true, "mes": "我把擦净的银匕首放回柜子，只静静看着它。" }),
            json!({ "is_user": false, "mes": "展柜重新锁上。" }),
            json!({ "is_user": true, "mes": "我再次端详银匕首。" }),
        ];
        {
            let edited_hist = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("edited history succeeds");
            assert!(
                diags(&edited_hist)
                    .iter()
                    .any(|d| d.contains("planner turn_memory: status=miss reason=history_mismatch")),
                "Editing prior history text must fail continuation digest check: {:?}",
                diags(&edited_hist)
            );
        }

        // 6. Book edit -> MUST MISS (`corpus_changed`) and reflect updated content!
        let mut hop1_v2 = hop1.clone();
        hop1_v2.content = "滴血银匕（改版V2）：一柄仪祭短刃，刃身中央有一道血槽；每当凹槽沾染鲜血时，立刻唤醒月蚀仪式（HOP1_SILVER_DAGGER_V2）。".to_string();
        harness
            .wi_repo
            .put_book(book, vec![hop1_v2, hop2, hop3, hop4, tavern, dyn_entry])
            .await;
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "【已编辑】我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
            json!({ "is_user": false, "mes": "暗红月环散去后你擦干了匕首。" }),
            json!({ "is_user": true, "mes": "我把擦净的银匕首放回柜子，只静静看着它。" }),
            json!({ "is_user": false, "mes": "展柜重新锁上。" }),
            json!({ "is_user": true, "mes": "我再次端详银匕首。" }),
            json!({ "is_user": false, "mes": "你记下了它的新铭文。" }),
            json!({ "is_user": true, "mes": "我继续核对银匕首。" }),
        ];
        {
            let book_edited = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("book edited turn succeeds");
            assert!(
                diags(&book_edited)
                    .iter()
                    .any(|d| d.contains("planner turn_memory: status=miss reason=corpus_changed")),
                "Editing mounted book must invalidate prior snapshot: {:?}",
                diags(&book_edited)
            );
            assert!(brief_text(&book_edited).contains("HOP1_SILVER_DAGGER_V2"));
        }

        // 7. Topic pivot -> MUST MISS (`topic_pivot`) and emit zero PREV_SCENE_HINT!
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "【已编辑】我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
            json!({ "is_user": false, "mes": "暗红月环散去后你擦干了匕首。" }),
            json!({ "is_user": true, "mes": "我把擦净的银匕首放回柜子，只静静看着它。" }),
            json!({ "is_user": false, "mes": "展柜重新锁上。" }),
            json!({ "is_user": true, "mes": "我再次端详银匕首。" }),
            json!({ "is_user": false, "mes": "你记下了它的新铭文。" }),
            json!({ "is_user": true, "mes": "我继续核对银匕首。" }),
            json!({ "is_user": false, "mes": "展柜渐渐远去。" }),
            json!({ "is_user": true, "mes": "算了，换个话题，我去旧港口酒馆点一杯热麦酒，顺便问老板娘关于银匕首的传闻。" }),
        ];
        {
            let pivoted = run_compile(
                &harness.compiler,
                CompileChatContextInput {
                    chat_ref: Some(chat_a.clone()),
                    stable_chat_id: "chat-cross-turn-a".to_string(),
                    inline_preset: Some(simple_preset("你是GM。")),
                    extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                    include_world_info: true,
                    ..Default::default()
                },
            )
            .await
            .expect("topic pivot succeeds");
            assert!(
                diags(&pivoted)
                    .iter()
                    .any(|d| d.contains("planner turn_memory: status=miss reason=topic_pivot")),
                "Topic pivot must skip cross-turn scene memory: {:?}",
                diags(&pivoted)
            );
        }
        assert!(
            !llm.captured_prompts
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .user_prompt
                .contains("PREV_SCENE_HINT")
        );

        // 8. Preview / inline / swipe / up_to_message_count / LLM failure MUST NEVER hit or
        //    commit snapshots!
        let snap_before_blocked = harness.world_compiler.turn_memory_diagnostics_snapshot();

        let _ = run_compile(
            &harness.compiler,
            CompileChatContextInput {
                chat_ref: Some(chat_a.clone()),
                stable_chat_id: "chat-cross-turn-a".to_string(),
                inline_preset: Some(simple_preset("你是GM。")),
                extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                include_world_info: true,
                read_only_preview: true,
                ..Default::default()
            },
        )
        .await
        .expect("preview succeeds");

        let _ = run_compile(
            &harness.compiler,
            CompileChatContextInput {
                chat_ref: Some(chat_a.clone()),
                stable_chat_id: "chat-cross-turn-a".to_string(),
                inline_messages: Some(vec![json!({ "is_user": true, "mes": "inline 银匕首" })]),
                inline_preset: Some(simple_preset("你是GM。")),
                extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                include_world_info: true,
                ..Default::default()
            },
        )
        .await
        .expect("inline succeeds");

        let _ = run_compile(
            &harness.compiler,
            CompileChatContextInput {
                chat_ref: Some(chat_a.clone()),
                stable_chat_id: "chat-cross-turn-a".to_string(),
                generation_type: "swipe".to_string(),
                inline_preset: Some(simple_preset("你是GM。")),
                extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                include_world_info: true,
                ..Default::default()
            },
        )
        .await
        .expect("swipe succeeds");

        let _ = run_compile(
            &harness.compiler,
            CompileChatContextInput {
                chat_ref: Some(chat_a.clone()),
                stable_chat_id: "chat-cross-turn-a".to_string(),
                up_to_message_count: Some(3),
                inline_preset: Some(simple_preset("你是GM。")),
                extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                include_world_info: true,
                ..Default::default()
            },
        )
        .await
        .expect("rewind succeeds");

        // Agent failure fallback MUST NOT commit a polluted snapshot!
        *llm.fail_next.lock().unwrap() = true;
        *harness.basic_repos.persisted_chat.lock().await = vec![
            json!({ "chat_metadata": { "integrity": "chat-cross-turn-a" } }),
            json!({ "is_user": true, "mes": "【已编辑】我隔着玻璃柜远观那柄银匕首。" }),
            json!({ "is_user": false, "mes": "银匕首在灯光下泛着冷冽微光。" }),
            json!({ "is_user": true, "mes": "我打开展柜，划破指尖把血滴在银匕首凹槽上。" }),
            json!({ "is_user": false, "mes": "暗红月环散去后你擦干了匕首。" }),
            json!({ "is_user": true, "mes": "我把擦净的银匕首放回柜子，只静静看着它。" }),
            json!({ "is_user": false, "mes": "展柜重新锁上。" }),
            json!({ "is_user": true, "mes": "我再次端详银匕首。" }),
            json!({ "is_user": false, "mes": "你记下了它的新铭文。" }),
            json!({ "is_user": true, "mes": "我继续核对银匕首。" }),
            json!({ "is_user": false, "mes": "展柜渐渐远去。" }),
            json!({ "is_user": true, "mes": "算了，换个话题，我去旧港口酒馆点一杯热麦酒，顺便问老板娘关于银匕首的传闻。" }),
            json!({ "is_user": false, "mes": "老板娘擦了擦杯子。" }),
            json!({ "is_user": true, "mes": "我再看一眼银匕首。" }),
        ];
        let _ = run_compile(
            &harness.compiler,
            CompileChatContextInput {
                chat_ref: Some(chat_a),
                stable_chat_id: "chat-cross-turn-a".to_string(),
                inline_preset: Some(simple_preset("你是GM。")),
                extra_world_books: vec![(WorldBookScope::Character, book.to_string())],
                include_world_info: true,
                ..Default::default()
            },
        )
        .await
        .expect("agent failure gracefully falls back");
        *llm.fail_next.lock().unwrap() = false;

        let snap_after_blocked = harness.world_compiler.turn_memory_diagnostics_snapshot();
        assert_eq!(
            snap_after_blocked.commits, snap_before_blocked.commits,
            "preview, inline, swipe, rewind, and Agent failure must NEVER commit snapshots"
        );

        // 9. Reclaimed scene_brief (`finalize_compiler_world_info_after_budget` ->
        //    `PendingCompilerPlanCommit::commit_reclaimed`) MUST drop pending turn memory without
        //    publishing it into `TurnMemoryStore`!
        let commits_before_reclaim = harness
            .world_compiler
            .turn_memory_diagnostics_snapshot()
            .commits;
        let fake_pending =
            crate::services::world_compiler_service::PendingTurnMemoryCommit::test_stub(
                "reclaim-test-session",
                99_999,
            );
        let mut reclaim_session =
            crate::services::world_info_engine_service::WorldInfoActivationSession::empty(
                tt_domain::models::chat_state::TimedWorldInfoState::default(),
            );
        let reclaim_commit = world_info::PendingCompilerPlanCommit {
            admitted_entry_keys: vec![(book.to_string(), 1)],
            brief_tokens: 180,
            effective_wi_budget: 512,
            diagnostics: Vec::new(),
            pending_turn_memory: Some((Arc::clone(&harness.world_compiler), fake_pending)),
        };
        reclaim_commit.commit_reclaimed(&mut reclaim_session, 180, false);
        let finalized_reclaim = reclaim_session.finalize();
        assert!(
            finalized_reclaim
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("turn_memory_reclaimed_skipped=true")),
            "commit_reclaimed must log skipped turn memory: {:?}",
            finalized_reclaim.trace.diagnostics
        );
        assert_eq!(
            harness
                .world_compiler
                .turn_memory_diagnostics_snapshot()
                .commits,
            commits_before_reclaim,
            "reclaimed scene_brief MUST NEVER publish pending turn memory"
        );

        assert!(snap_after_blocked.hits >= 2);
        assert!(snap_after_blocked.total_reused_units >= 2);
        assert!(snap_after_blocked.total_scene_hint_units >= 2);
    }
}
