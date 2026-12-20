mod agent_and_session;
mod macros_and_ejs;
mod messages;
mod preset;
mod segments;
mod types;
mod world_info;

use std::sync::Arc;

use serde_json::Value;

use crate::dto::tokenization_dto::TextTokenCountRequestDto;
use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_payload_loader::load_chat_header_and_messages;
use crate::services::chat_state_service::ChatStateService;
use crate::services::llm_connection_service::LlmConnectionService;
use crate::services::prompt_template_service::{PromptTemplateService, merge_persistent_injects};
use crate::services::regex_service::RegexService;
use crate::services::tokenization_service::TokenizationService;
use crate::services::world_info_engine_service::WorldInfoEngineService;
use tt_contracts::observability::PromptProvenanceDto;
use tt_contracts::tavern_helper::TavernRegexQueryDto;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::extract_message_vars;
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

use macros_and_ejs::{ChatVariableSnapshots, derive_seed};
use preset::resolve_context_limits;
use types::PromptAssemblyState;

pub(crate) use preset::current_preset_ref;
pub use types::{
    CompileAgentInvocationRequest, CompileChatContextRequest, CompileSessionContextRequest,
    CompiledContext, ContextLimits,
};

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

        let generation_parameters = self
            .prepare_chat_generation_parameters(&preset_doc, &request)
            .await?;
        let accepts_images = false;
        let context_limits = resolve_context_limits(&preset_doc, &generation_parameters);

        // 2. Load Character (direct character chat OR speaking character in group chat) and Chat history from SQLite.
        let (character, character_storage_stem) = self.load_chat_character(&request).await?;
        let (header_meta, raw_messages) = self
            .load_chat_history(&request.chat_ref, request.up_to_message_count)
            .await?;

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

        let deterministic_seed = derive_seed(
            &request.stable_chat_id,
            raw_messages.len(),
            &request.generation_type,
        );
        let macro_engine = Self::build_chat_macro_engine(
            &request,
            character.as_deref(),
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
                &TavernRegexQueryDto::default(),
            )
            .await?
            .into_iter()
            .map(|scoped| scoped.script)
            .collect();

        let template_session = self
            .begin_chat_template_session(
                &request,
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

        let world_info = self
            .activate_world_info_for_chat(
                &request,
                scoped_books,
                &raw_messages,
                character.as_deref(),
                &effective_state,
                &context_limits,
                deterministic_seed,
                &template_session,
            )
            .await?;

        // 5. Assemble the strict 3-segment KV-Cache-friendly prompt.
        let mut assembly = PromptAssemblyState::default();
        let (preset_static_prompts, preset_tail_prompts) = preset_doc.split_prompt_segments();

        let emitted_static_inject_ids = self
            .assemble_static_prefix(
                &request,
                &preset_static_prompts,
                character.as_deref(),
                &world_info,
                &effective_state,
                &template_session,
                &regex_scripts,
                &context_limits,
                &mut assembly,
            )
            .await?;

        self.assemble_history_and_extensions(
            &request.chat_ref,
            &raw_messages,
            &request.extension_prompts,
            &template_session,
            &regex_scripts,
            &context_limits,
            &mut assembly,
        )
        .await?;

        self.assemble_ephemeral_tail(
            &preset_tail_prompts,
            character.as_deref(),
            &world_info,
            &effective_state,
            &emitted_static_inject_ids,
            &template_session,
            &regex_scripts,
            &context_limits,
            &mut assembly,
        )
        .await?;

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
            &template_session,
            &context_limits,
            &mut assembly,
        )
        .await?;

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

        let state_binding = raw_messages.last().and_then(|last| {
            let chat_state_mutated = next_variables != effective_state.variables
                || next_scene_working_set != effective_state.scene_working_set;
            let bind_pointer = match request.generation_type.as_str() {
                "swipe" => false,
                "impersonate" | "quiet" => chat_state_mutated,
                _ => true,
            };
            if !bind_pointer && next_message_variables.is_none() {
                return None;
            }
            Some(ChatStateBinding {
                chat_ref: request.chat_ref.clone(),
                message_index: raw_messages.len() - 1,
                swipe_id: last["swipe_id"].as_u64().unwrap_or(0) as usize,
                message_variables: next_message_variables.clone(),
                allow_append_next_swipe: false,
                bind_chat_state_pointer: bind_pointer,
            })
        });
        let is_live_tail_bound = request.up_to_message_count.is_none()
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
            effective_state,
            next_variables,
            next_global_variables,
            next_global_variable_ops,
            next_message_variables,
            next_character_variables,
            next_preset_variables,
            next_scene_working_set,
            provenance,
        })
    }

    async fn load_chat_character(
        &self,
        request: &CompileChatContextRequest,
    ) -> Result<(Option<Arc<Character>>, Option<String>), ApplicationError> {
        let character: Option<Arc<Character>> = match &request.chat_ref {
            AgentChatRef::Character { character_id, .. } => {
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
            AgentChatRef::Group { .. } => {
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
