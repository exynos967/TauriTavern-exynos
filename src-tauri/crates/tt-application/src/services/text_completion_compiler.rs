use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::dto::character_dto::CharacterDto;
use crate::dto::text_completion_dto::{
    CompileTextCompletionContextDto, CompileTextCompletionResultDto,
};
use crate::dto::tokenization_dto::TextTokenCountRequestDto;
use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::character_service::CharacterService;
use crate::services::chat_payload_loader::load_chat_header_and_messages;
use crate::services::chat_service::ChatService;
use crate::services::chat_state_service::ChatStateService;
use crate::services::context_compiler_service::{
    LoadedWorldInfoSettings, load_world_info_settings_from_doc, should_force_read_only_preview,
};
use crate::services::group_chat_service::GroupChatService;
use crate::services::group_service::GroupService;
use crate::services::prompt_template_service::{
    PromptTemplateService, TemplateSessionInit, character_scope_lock_key, chat_locator_lock_key,
    chat_scope_lock_key, global_scope_lock_key, load_optional_character, load_quick_replies_index,
    merge_persistent_injects, persist_character_tavern_variables,
    resolve_authoritative_chat_scope_key,
};
use crate::services::regex_service::RegexService;
use crate::services::settings_service::SettingsService;
use crate::services::tavern_helper_service::TavernHelperService;
use crate::services::tokenization_service::TokenizationService;
use crate::services::world_info_engine_service::{
    WorldInfoActivationRequest, WorldInfoActivationResult, WorldInfoEngineService,
};
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{
    PromptProvenanceDto, ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
    WorldInfoInjectedLevel,
};
use tt_contracts::prompt_template::{CommittedScopeUpdateDto, TemplateEvalMode};
use tt_contracts::tavern_helper::{TavernChatContextDto, TavernRegexQueryDto};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::{Character, CharacterData, CharacterExtensions};
use tt_domain::models::chat_state::{ChatStateVersion, extract_message_vars};
use tt_domain::models::group::Group;
use tt_domain::models::regex_script::{RegexExecutionOptions, RegexPlacement, RegexScript};
use tt_domain::models::settings::revision::GlobalVariablesUpdate;
use tt_domain::models::tavern_helper::{
    extract_character_tavern_variables, tavern_helper_value_to_map,
};
use tt_domain::models::text_completion_prompt::{
    AssembleTextCompletionInput, CfgCombineMode, CfgPromptConfig, DEFAULT_STORY_STRING,
    DEFAULT_TOKEN_PADDING, EXTENSION_PROMPT_IN_CHAT, EXTENSION_ROLE_ASSISTANT,
    EXTENSION_ROLE_SYSTEM, EXTENSION_ROLE_USER, InstructModeConfig, InstructSequenceOverride,
    NAMES_BEHAVIOR_ALWAYS, NAMES_BEHAVIOR_FORCE, NAMES_BEHAVIOR_NONE, StoryStringConfig,
    SysPromptConfig, TextCompletionAssemblyOverrides, TextCompletionExtensionPrompt,
    TextCompletionGenerationType, TextCompletionMessage, TextCompletionRole,
    TextCompletionSegmentKind, assemble_text_completion_prompt_with_overrides, collapse_newlines,
    format_instruct_message, group_world_info_depth_prompts,
};
use tt_domain::models::world_info::WorldBookScope;
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_domain::models::world_info::matcher::GreenLightScanContext;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::chat_state_repository::{ChatStateBinding, ChatStateCommitOutcome};
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::group_repository::GroupRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

const DEFAULT_MAX_CONTEXT: usize = 8_192;
const DEFAULT_MAX_RESPONSE: usize = 512;
const DEFAULT_TOKENIZER_MODEL: &str = "gpt-4o";
const CHAT_PAGE_SIZE: usize = 5_000;

const NOTE_MODULE_NAME: &str = "2_floating_prompt";
const DEPTH_PROMPT_ID: &str = "3_depth_prompt";
const PERSONA_DESC_ID: &str = "1_persona_description";

const PERSONA_POS_IN_PROMPT: i32 = 0;
const PERSONA_POS_TOP_AN: i32 = 2;
const PERSONA_POS_BOTTOM_AN: i32 = 3;
const PERSONA_POS_AT_DEPTH: i32 = 4;

const WI_POS_BEFORE: i32 = 0;
const WI_POS_AFTER: i32 = 1;
const WI_POS_AN_TOP: i32 = 2;
const WI_POS_AN_BOTTOM: i32 = 3;
const WI_POS_AT_DEPTH: i32 = 4;
const WI_POS_EM_TOP: i32 = 5;
const WI_POS_EM_BOTTOM: i32 = 6;
const WI_POS_OUTLET: i32 = 7;

const GROUP_GEN_MODE_APPEND: i32 = 1;
const GROUP_GEN_MODE_APPEND_DISABLED: i32 = 2;

enum TextCompletionDataSource {
    Repositories {
        regex_service: Arc<RegexService>,
        character_repository: Arc<dyn CharacterRepository>,
        chat_repository: Arc<dyn ChatRepository>,
        group_chat_repository: Arc<dyn GroupChatRepository>,
        group_repository: Option<Arc<dyn GroupRepository>>,
        settings_repository: Arc<dyn SettingsRepository>,
    },
    Services {
        character_service: Arc<CharacterService>,
        chat_service: Arc<ChatService>,
        group_chat_service: Arc<GroupChatService>,
        group_service: Arc<GroupService>,
        settings_service: Arc<SettingsService>,
        tavern_helper_service: Arc<TavernHelperService>,
    },
}

/// Native Rust Tier 2 TextCompletion compiler (`textgenerationwebui` backends:
/// llama.cpp / KoboldCpp / vLLM / Ollama / Tabby / Aphrodite / Oobabooga).
///
/// Unifies Story String rendering, Instruct Mode, SysPrompt, WorldInfo activation,
/// Example Dialogue, in-chat Extension Prompts, CFG positive/negative prompt construction,
/// token-budgeted truncation, Stop Strings derivation, and `ChatStateService` persistence.
pub struct TextCompletionCompiler {
    world_info_engine: Arc<WorldInfoEngineService>,
    chat_state_service: Arc<ChatStateService>,
    prompt_template_service: Arc<PromptTemplateService>,
    tokenization_service: Arc<TokenizationService>,
    data_source: TextCompletionDataSource,
}

impl TextCompletionCompiler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        world_info_engine: Arc<WorldInfoEngineService>,
        chat_state_service: Arc<ChatStateService>,
        prompt_template_service: Arc<PromptTemplateService>,
        regex_service: Arc<RegexService>,
        character_repository: Arc<dyn CharacterRepository>,
        chat_repository: Arc<dyn ChatRepository>,
        group_chat_repository: Arc<dyn GroupChatRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
        tokenization_service: Arc<TokenizationService>,
    ) -> Self {
        Self {
            world_info_engine,
            chat_state_service,
            prompt_template_service,
            tokenization_service,
            data_source: TextCompletionDataSource::Repositories {
                regex_service,
                character_repository,
                chat_repository,
                group_chat_repository,
                group_repository: None,
                settings_repository,
            },
        }
    }

    pub fn with_group_repository(mut self, group_repository: Arc<dyn GroupRepository>) -> Self {
        if let TextCompletionDataSource::Repositories {
            group_repository: ref mut slot,
            ..
        } = self.data_source
        {
            *slot = Some(group_repository);
        }
        self
    }

    /// Lightweight constructor wired directly from existing `AppState` application services
    /// without altering `AppState` layout.
    #[allow(clippy::too_many_arguments)]
    pub fn from_services(
        world_info_engine: Arc<WorldInfoEngineService>,
        chat_state_service: Arc<ChatStateService>,
        prompt_template_service: Arc<PromptTemplateService>,
        tokenization_service: Arc<TokenizationService>,
        character_service: Arc<CharacterService>,
        chat_service: Arc<ChatService>,
        group_chat_service: Arc<GroupChatService>,
        group_service: Arc<GroupService>,
        settings_service: Arc<SettingsService>,
        tavern_helper_service: Arc<TavernHelperService>,
    ) -> Self {
        Self {
            world_info_engine,
            chat_state_service,
            prompt_template_service,
            tokenization_service,
            data_source: TextCompletionDataSource::Services {
                character_service,
                chat_service,
                group_chat_service,
                group_service,
                settings_service,
                tavern_helper_service,
            },
        }
    }

    /// Compiles a complete Text Completion prompt, stop strings, optional CFG positive/negative
    /// prompts, provenance trace, WorldInfo activations, and transactional chat state updates.
    pub async fn compile_text_completion_context(
        &self,
        dto: CompileTextCompletionContextDto,
    ) -> Result<CompileTextCompletionResultDto, ApplicationError> {
        let generation_type = TextCompletionGenerationType::parse_str(&dto.generation_type);
        let is_continue = generation_type == TextCompletionGenerationType::Continue;
        let is_inline_mode = dto.inline_messages.is_some() || dto.chat_ref.is_none();
        let initial_preview = should_force_read_only_preview(
            dto.read_only_preview,
            dto.inline_messages.is_some(),
            dto.chat_ref.is_some(),
            false,
        );

        // 1. Resolve scope lock identities and acquire cross-service locks BEFORE reading mutable state
        // so checking whether persisted history is empty cannot race with concurrent state commits.
        let mut scope_guards = Vec::new();
        let resolved_stable_chat_id = if let Some(ref chat_ref) = dto.chat_ref {
            let stable = self
                .resolve_stable_chat_id(chat_ref, dto.stable_chat_id.as_deref())
                .await?;
            if !initial_preview {
                let mut keys = vec![chat_scope_lock_key(&stable), global_scope_lock_key()];
                if let AgentChatRef::Character {
                    character_id,
                    file_name,
                } = chat_ref
                    && !character_id.trim().is_empty()
                    && !file_name.trim().is_empty()
                {
                    keys.push(chat_locator_lock_key(character_id, file_name));
                }
                if let Some(stem) = self.resolve_character_stem_hint(&dto).await? {
                    keys.push(character_scope_lock_key(&stem));
                }
                scope_guards = self
                    .prompt_template_service
                    .host_scope_coordinator()
                    .lock_scopes(&keys)
                    .await;
            }
            stable
        } else {
            dto.stable_chat_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("inline")
                .to_string()
        };

        // 2. Load UserSettings and merge explicit request overrides.
        let (settings_json, quick_replies_json) = self.load_settings_and_quick_replies().await?;
        let resolved_cfg_settings = extract_tc_settings(&settings_json, &dto);

        // 3. Load Chat history (inline OR SQLite) and force read-only preview on persisted empty chats.
        let (header_meta, mut raw_messages) = if let Some(inline_msgs) = dto.inline_messages.clone()
        {
            (dto.inline_header_meta.clone(), inline_msgs)
        } else if let Some(ref chat_ref) = dto.chat_ref {
            self.load_chat_history(chat_ref).await?
        } else {
            (dto.inline_header_meta.clone(), Vec::new())
        };

        // Record emptiness BEFORE applying `up_to_message_count` so a non-empty persisted chat
        // running `swipe` with `up_to_message_count: Some(0)` is never misclassified as empty.
        let persisted_messages_empty = !is_inline_mode && raw_messages.is_empty();
        let effective_preview = should_force_read_only_preview(
            dto.read_only_preview,
            dto.inline_messages.is_some(),
            dto.chat_ref.is_some(),
            persisted_messages_empty,
        );
        if effective_preview {
            scope_guards.clear();
        }
        let _guards = scope_guards;

        let swipe_already_trimmed = dto.up_to_message_count.is_some()
            && generation_type == TextCompletionGenerationType::Swipe;
        if let Some(limit) = dto.up_to_message_count {
            raw_messages.truncate(limit);
        }

        // 4. Load Character & optional Group (supporting SWAP / APPEND / APPEND_DISABLED).
        let is_group_chat = dto
            .group_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || matches!(dto.chat_ref, Some(AgentChatRef::Group { .. }))
            || !dto.group_member_names.is_empty();
        let (character, character_storage_stem) = self.load_primary_character(&dto).await?;
        let active_group = if is_group_chat {
            let group_chat_id = match &dto.chat_ref {
                Some(AgentChatRef::Group { chat_id }) => Some(chat_id.as_str()),
                _ => None,
            };
            self.load_group(dto.group_id.as_deref(), group_chat_id)
                .await?
        } else {
            None
        };

        let mut group_members: Vec<Arc<Character>> = Vec::new();
        let mut group_member_names = dto.group_member_names.clone();
        if let Some(ref group) = active_group {
            for avatar in &group.members {
                let is_disabled = group.disabled_members.contains(avatar);
                let is_current_speaker = character
                    .as_deref()
                    .is_some_and(|c| c.avatar == *avatar || c.name == *avatar);
                if is_disabled
                    && !is_current_speaker
                    && group.generation_mode != GROUP_GEN_MODE_APPEND_DISABLED
                {
                    continue;
                }
                if let Some(member_char) = self.load_character_optional(avatar).await? {
                    if !group_member_names.contains(&member_char.name) {
                        group_member_names.push(member_char.name.clone());
                    }
                    group_members.push(member_char);
                }
            }
        }

        let user_name = dto
            .user_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                settings_json
                    .get("name1")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "User".to_string());

        let char_name = dto
            .active_character_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                character
                    .as_deref()
                    .map(|c| c.name.trim())
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| "Assistant".to_string());

        // 5. Resolve ChatStateVersion & variable snapshots.
        let workspace_key = if let Some(ref chat_ref) = dto.chat_ref {
            workspace_id_for_stable_chat_id(chat_ref, &resolved_stable_chat_id)?
        } else {
            format!("inline:{resolved_stable_chat_id}")
        };
        let effective_state = if !is_inline_mode {
            self.chat_state_service
                .resolve_effective_state(&workspace_key, &raw_messages, None, header_meta.as_ref())
                .await?
        } else {
            let inline_vars = header_meta
                .as_ref()
                .and_then(|m| m.get("variables"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut state = ChatStateVersion::empty_root(workspace_key.clone(), 0);
            state.variables = inline_vars;
            state
        };

        let global_variables = self.chat_state_service.get_global_variables().await?;
        let character_variables = character
            .as_deref()
            .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
            .unwrap_or_default();
        let message_variables = raw_messages
            .last()
            .map(extract_message_vars)
            .unwrap_or_default();
        let materialize_initial =
            effective_state.state_id.is_empty() && effective_state.variables.is_empty();

        let deterministic_seed = derive_seed(
            &resolved_stable_chat_id,
            raw_messages.len(),
            &dto.generation_type,
        );

        let (last_message, last_user_message, last_char_message) =
            extract_recent_role_texts(&raw_messages);

        let persona_description = dto
            .persona_description
            .clone()
            .unwrap_or_else(|| resolved_cfg_settings.persona_description.clone());
        let persona_position = dto
            .persona_description_position
            .unwrap_or(resolved_cfg_settings.persona_position);
        let persona_depth = dto
            .persona_description_depth
            .unwrap_or(resolved_cfg_settings.persona_depth);
        let persona_role = dto
            .persona_description_role
            .unwrap_or(resolved_cfg_settings.persona_role);

        // 6. Compose raw character card fields (single card OR group APPEND / APPEND_DISABLED).
        let card_fields = compose_card_fields(
            character.as_deref(),
            active_group.as_ref(),
            &group_members,
            header_meta.as_ref(),
            &user_name,
        );

        let group_names_str =
            (!group_member_names.is_empty()).then(|| group_member_names.join(", "));
        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name: user_name.clone(),
            char_name: char_name.clone(),
            group_names: group_names_str,
            description: (!card_fields.description.is_empty())
                .then(|| card_fields.description.clone()),
            personality: (!card_fields.personality.is_empty())
                .then(|| card_fields.personality.clone()),
            scenario: (!card_fields.scenario.is_empty()).then(|| card_fields.scenario.clone()),
            persona: (!persona_description.is_empty()).then(|| persona_description.clone()),
            mes_examples: (!card_fields.mes_example.is_empty())
                .then(|| card_fields.mes_example.clone()),
            system_prompt: (!card_fields.system_prompt.is_empty())
                .then(|| card_fields.system_prompt.clone()),
            post_history_instructions: (!card_fields.post_history_instructions.is_empty())
                .then(|| card_fields.post_history_instructions.clone()),
            creator_notes: character.as_deref().map(|c| c.creator_notes.clone()),
            character_version: character.as_deref().map(|c| c.character_version.clone()),
            first_message: character.as_deref().map(|c| c.first_mes.clone()),
            alternate_greetings: character
                .as_deref()
                .map(|c| c.data.alternate_greetings.clone())
                .unwrap_or_default(),
            model: dto.model_id.clone().or_else(|| dto.tokenizer_model.clone()),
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
            preset_variables: Map::new(),
            character_variables: character_variables.clone(),
            message_variables: message_variables.clone(),
            outlets: HashMap::new(),
            seed: deterministic_seed,
            now: None,
        });

        // 7. Collect scoped WorldBooks, merge forced WorldInfo books, preload 3-layer Regex scripts, and start TemplateSession.
        let mut scoped_books = collect_scoped_world_books(
            character.as_deref(),
            header_meta.as_ref(),
            &resolved_cfg_settings.persona_lorebook,
            &resolved_cfg_settings.global_world_books,
            &dto.extra_world_books,
        );
        let mut forced_refs = HashSet::<(String, String)>::new();
        for forced in &dto.forced_world_info_refs {
            let world = forced.world.trim();
            let uid = forced.uid.trim();
            if world.is_empty() || uid.is_empty() {
                continue;
            }
            if !scoped_books.iter().any(|(_, existing)| existing == world) {
                scoped_books.push((WorldBookScope::Global, world.to_string()));
            }
            forced_refs.insert((world.to_string(), uid.to_string()));
        }
        let active_world_books: Vec<String> =
            scoped_books.iter().map(|(_, name)| name.clone()).collect();

        let regex_scripts = self
            .load_effective_regexes(character_storage_stem.as_deref())
            .await?;

        let template_session = self
            .prompt_template_service
            .begin_session(TemplateSessionInit {
                mode: if effective_preview {
                    TemplateEvalMode::ReadOnlyPreview
                } else {
                    TemplateEvalMode::Commit
                },
                character: character.clone(),
                chat_messages: raw_messages.clone(),
                active_world_books: active_world_books.clone(),
                global_variables,
                preset_variables: Map::new(),
                character_variables,
                local_variables: effective_state.variables.clone(),
                message_variables,
                evaluate_ejs: dto.evaluate_ejs,
                materialize_initial_into_local: materialize_initial,
                macro_engine,
                preset_json: Value::Null,
                quick_replies_json,
            })
            .await?;

        // 8. Activate WorldInfo entries via `WorldInfoEngineService` using shared WI settings.
        let wi_budget_pct = resolved_cfg_settings
            .world_info_settings
            .effective_budget_pct(dto.world_info_budget_pct);
        let wi_hard_cap = resolved_cfg_settings
            .world_info_settings
            .effective_hard_token_cap(dto.world_info_hard_token_cap);
        let tokenizer_model = dto
            .tokenizer_model
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TOKENIZER_MODEL.to_string());

        let world_info = if dto.include_world_info && !scoped_books.is_empty() {
            let wi_include_names = resolved_cfg_settings
                .world_info_settings
                .include_names
                .unwrap_or(false);
            let mut scan_messages: Vec<String> = raw_messages
                .iter()
                .filter_map(|m| {
                    let mes = m.get("mes").and_then(Value::as_str)?;
                    if wi_include_names
                        && let Some(name) = m
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    {
                        return Some(format!("{name}: {mes}"));
                    }
                    Some(mes.to_string())
                })
                .collect();
            if let Some(ref qp) = dto.quiet_prompt
                && !qp.is_empty()
            {
                scan_messages.push(qp.clone());
            }
            for ext in &dto.extension_prompts {
                if ext.scan && !ext.value.is_empty() {
                    scan_messages.push(ext.value.clone());
                }
            }

            #[allow(clippy::needless_update)]
            let scan = GreenLightScanContext {
                messages: scan_messages,
                total_chat_messages: raw_messages.len(),
                character_name: character.as_deref().map(|c| c.name.clone()),
                character_tags: character
                    .as_deref()
                    .map(|c| c.tags.clone())
                    .unwrap_or_default(),
                persona_description: (!persona_description.is_empty())
                    .then(|| persona_description.clone()),
                character_description: (!card_fields.description.is_empty())
                    .then(|| card_fields.description.clone()),
                character_personality: (!card_fields.personality.is_empty())
                    .then(|| card_fields.personality.clone()),
                character_depth_prompt: (!card_fields.depth_prompt.is_empty())
                    .then(|| card_fields.depth_prompt.clone()),
                scenario: (!card_fields.scenario.is_empty()).then(|| card_fields.scenario.clone()),
                creator_notes: character.as_deref().map(|c| c.creator_notes.clone()),
                timed_state: effective_state.scene_working_set.timed_world_info.clone(),
                ..Default::default()
            };

            let green_light_config = resolved_cfg_settings
                .world_info_settings
                .build_green_light_config(
                    forced_refs,
                    dto.generation_type.clone(),
                    deterministic_seed,
                );

            #[allow(clippy::needless_update)]
            let wi_req = WorldInfoActivationRequest {
                scoped_books,
                scan,
                green_light_config,
                compilation_mode: CompilationMode::Standard,
                context_limit: resolved_cfg_settings.max_context,
                budget_pct: wi_budget_pct,
                hard_token_cap: wi_hard_cap,
                tokenizer_model: tokenizer_model.clone(),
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

        // 9. Evaluate activated WorldInfo entries (EJS + Macro + WorldInfo prompt regex) and bucket by ST position.
        let mut all_wi_items: Vec<&_> = world_info
            .static_constant_entries
            .iter()
            .chain(world_info.ephemeral_dynamic_entries.iter())
            .collect();
        // ST sorts descending (`b.order - a.order`) and unshifts -> ascending `display_order`.
        all_wi_items.sort_by(|a, b| {
            a.entry
                .display_order
                .cmp(&b.entry.display_order)
                .then_with(|| a.entry.book_name.cmp(&b.entry.book_name))
                .then_with(|| a.entry.uid.cmp(&b.entry.uid))
        });

        let mut wi_before_parts = Vec::<String>::new();
        let mut wi_after_parts = Vec::<String>::new();
        let mut wi_em_top = Vec::<String>::new();
        let mut wi_em_bottom = Vec::<String>::new();
        let mut wi_an_top = Vec::<String>::new();
        let mut wi_an_bottom = Vec::<String>::new();
        let mut wi_depth_entries = Vec::<(usize, u8, String)>::new();
        let mut wi_outlets_rendered = HashMap::<String, Vec<String>>::new();
        let mut wi_provenance_pieces = Vec::<ProvenancePieceDto>::new();
        let mut wi_activation_payload = Vec::<Value>::with_capacity(all_wi_items.len());

        for item in all_wi_items {
            let entry = &item.entry;
            let source_label = format!("worldinfo:{}", entry.canonical_ref());
            let evaluated = template_session
                .evaluate_segment_in_book(
                    &item.rendered_text,
                    &source_label,
                    Some(&entry.book_name),
                    None,
                )
                .await?;
            let wi_macros = template_session.macro_engine_snapshot();
            let regex_depth = (entry.position == WI_POS_AT_DEPTH).then_some(entry.depth);
            let rendered = RegexService::apply_preloaded_scripts(
                &regex_scripts,
                &evaluated,
                RegexExecutionOptions {
                    placement: Some(RegexPlacement::WorldInfo),
                    is_markdown: false,
                    is_prompt: true,
                    is_edit: false,
                    depth: regex_depth,
                },
                Some(&wi_macros),
            )?;

            wi_activation_payload.push(json!({
                "world": entry.book_name,
                "uid": entry.uid,
                "comment": entry.comment,
                "key": entry.keys,
                "constant": entry.constant,
                "position": entry.position,
                "depth": entry.depth,
                "role": entry.role,
                "outletName": entry.outlet_name,
                "content": rendered,
            }));

            if rendered.is_empty() {
                continue;
            }

            let tok = if rendered == item.rendered_text {
                item.tokens
            } else {
                self.count_tokens(&tokenizer_model, &rendered).await
            };
            let source_kind = match item.level {
                WorldInfoInjectedLevel::L1 => ProvenanceSourceKind::WorldinfoL1,
                _ => ProvenanceSourceKind::WorldinfoL2,
            };
            let segment_kind = if entry.position == WI_POS_AT_DEPTH {
                ProvenanceSegmentKind::History
            } else if entry.constant {
                ProvenanceSegmentKind::StaticPrefix
            } else {
                ProvenanceSegmentKind::EphemeralTail
            };
            wi_provenance_pieces.push(ProvenancePieceDto {
                segment: segment_kind,
                source_kind,
                identifier: entry.canonical_ref(),
                label: if entry.comment.is_empty() {
                    entry.canonical_ref()
                } else {
                    entry.comment.clone()
                },
                tokens: tok,
                cache_pinned: entry.constant,
                message_index: None,
            });

            match entry.position {
                WI_POS_BEFORE => wi_before_parts.push(rendered),
                WI_POS_AFTER => wi_after_parts.push(rendered),
                WI_POS_AN_TOP => wi_an_top.push(rendered),
                WI_POS_AN_BOTTOM => wi_an_bottom.push(rendered),
                WI_POS_AT_DEPTH => {
                    wi_depth_entries.push((
                        entry.depth.max(0) as usize,
                        entry.role.clamp(0, 2) as u8,
                        rendered,
                    ));
                }
                WI_POS_EM_TOP => wi_em_top.push(rendered),
                WI_POS_EM_BOTTOM => wi_em_bottom.push(rendered),
                WI_POS_OUTLET => {
                    if !entry.outlet_name.is_empty() {
                        wi_outlets_rendered
                            .entry(entry.outlet_name.clone())
                            .or_default()
                            .push(rendered);
                    }
                }
                _ => wi_after_parts.push(rendered),
            }
        }

        for (outlet_name, values) in wi_outlets_rendered {
            template_session.set_outlet(outlet_name, values.join("\n"));
        }

        let world_info_before = wi_before_parts.join("\n");
        let world_info_after = wi_after_parts.join("\n");

        // 10. Evaluate character fields, sysprompt/jailbreak, persona, extensions, and chat history.
        let description = evaluate_optional_field(
            &template_session,
            &card_fields.description,
            "character:description",
            resolved_cfg_settings.story_config.collapse_newlines,
        )
        .await?;
        let personality = evaluate_optional_field(
            &template_session,
            &card_fields.personality,
            "character:personality",
            resolved_cfg_settings.story_config.collapse_newlines,
        )
        .await?;
        let scenario = evaluate_optional_field(
            &template_session,
            &card_fields.scenario,
            "character:scenario",
            resolved_cfg_settings.story_config.collapse_newlines,
        )
        .await?;
        let character_mes_examples = evaluate_optional_field(
            &template_session,
            &card_fields.mes_example,
            "character:mes_example",
            resolved_cfg_settings.story_config.collapse_newlines,
        )
        .await?;
        let evaluated_persona = evaluate_optional_field(
            &template_session,
            &persona_description,
            "persona:description",
            resolved_cfg_settings.story_config.collapse_newlines,
        )
        .await?;

        let sysprompt_cfg = &resolved_cfg_settings.sysprompt_config;
        let system_prompt = if sysprompt_cfg.enabled {
            let raw_sys =
                if sysprompt_cfg.prefer_character_prompt && !card_fields.system_prompt.is_empty() {
                    replace_original_macro(&card_fields.system_prompt, &sysprompt_cfg.content)
                } else {
                    sysprompt_cfg.content.clone()
                };
            evaluate_optional_field(
                &template_session,
                &raw_sys,
                "sysprompt:content",
                resolved_cfg_settings.story_config.collapse_newlines,
            )
            .await?
        } else {
            String::new()
        };

        let jailbreak = if sysprompt_cfg.enabled {
            let raw_jb = if sysprompt_cfg.prefer_character_jailbreak
                && !card_fields.post_history_instructions.is_empty()
            {
                replace_original_macro(
                    &card_fields.post_history_instructions,
                    &sysprompt_cfg.post_history,
                )
            } else {
                sysprompt_cfg.post_history.clone()
            };
            evaluate_optional_field(
                &template_session,
                &raw_jb,
                "sysprompt:post_history",
                resolved_cfg_settings.story_config.collapse_newlines,
            )
            .await?
        } else {
            String::new()
        };

        // Build extension prompts (caller extensions + character depth prompt + persona non-IN_PROMPT + WI depth + WI AN composition).
        let mut extension_prompts = Vec::<TextCompletionExtensionPrompt>::new();
        for ext in &dto.extension_prompts {
            if ext.value.is_empty() {
                continue;
            }
            let rendered = template_session
                .evaluate_segment(&ext.value, &format!("extension:{}", ext.identifier), None)
                .await?;
            if rendered.is_empty() {
                continue;
            }
            extension_prompts.push(TextCompletionExtensionPrompt {
                identifier: ext.identifier.clone(),
                value: rendered,
                position: ext.position,
                depth: ext.depth,
                role: ext.role,
                scan: ext.scan,
            });
        }

        // Character depth prompt (if not already provided by caller and !skip_wian).
        if !dto.skip_wian
            && !card_fields.depth_prompt.is_empty()
            && !extension_prompts
                .iter()
                .any(|p| p.identifier == DEPTH_PROMPT_ID)
        {
            let rendered = template_session
                .evaluate_segment(&card_fields.depth_prompt, "character:depth_prompt", None)
                .await?;
            if !rendered.trim().is_empty() {
                extension_prompts.push(TextCompletionExtensionPrompt {
                    identifier: DEPTH_PROMPT_ID.to_string(),
                    value: rendered,
                    position: EXTENSION_PROMPT_IN_CHAT,
                    depth: card_fields.depth_prompt_depth,
                    role: card_fields.depth_prompt_role,
                    scan: false,
                });
            }
        }

        // Persona at-depth injection (when persona position == AT_DEPTH).
        if persona_position == PERSONA_POS_AT_DEPTH && !evaluated_persona.is_empty() {
            extension_prompts.push(TextCompletionExtensionPrompt {
                identifier: PERSONA_DESC_ID.to_string(),
                value: evaluated_persona.clone(),
                position: EXTENSION_PROMPT_IN_CHAT,
                depth: persona_depth,
                role: persona_role,
                scan: false,
            });
        }

        // Compose Author's Note with WI ANTop/ANBottom + Persona TOP_AN/BOTTOM_AN.
        if !dto.skip_wian {
            let an_before = wi_an_top.join("\n");
            let an_after = wi_an_bottom.join("\n");
            let persona_top = (persona_position == PERSONA_POS_TOP_AN)
                .then_some(evaluated_persona.as_str())
                .filter(|s| !s.is_empty());
            let persona_bottom = (persona_position == PERSONA_POS_BOTTOM_AN)
                .then_some(evaluated_persona.as_str())
                .filter(|s| !s.is_empty());

            let has_an_additions = !an_before.is_empty()
                || !an_after.is_empty()
                || persona_top.is_some()
                || persona_bottom.is_some();
            if has_an_additions
                && let Some(an_entry) = extension_prompts
                    .iter_mut()
                    .find(|p| p.identifier == NOTE_MODULE_NAME)
            {
                let mut composed = an_entry.value.clone();
                if !an_before.is_empty() || !an_after.is_empty() {
                    composed = format!("{an_before}\n{composed}\n{an_after}")
                        .trim_matches('\n')
                        .to_string();
                }
                if let Some(pt) = persona_top {
                    composed = format!("{pt}\n{composed}");
                }
                if let Some(pb) = persona_bottom {
                    composed = format!("{composed}\n{pb}");
                }
                an_entry.value = composed;
            }

            // WorldInfo atDepth injections.
            extension_prompts.extend(group_world_info_depth_prompts(&wi_depth_entries));
        }

        // 11. Convert & regex-process chat history messages.
        let history_macros = template_session.macro_engine_snapshot();
        let filtered_records: Vec<(usize, &Value)> = raw_messages
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                let explicit_role = record.get("role").and_then(Value::as_str);
                let is_system = record
                    .get("is_system")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let is_narrator = record
                    .pointer("/extra/type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "narrator");
                !is_system || explicit_role == Some("system") || is_narrator
            })
            .collect();

        let total_filtered = filtered_records.len();
        let mut history = Vec::<TextCompletionMessage>::with_capacity(total_filtered);
        for (pos, (orig_idx, record)) in filtered_records.iter().enumerate() {
            let explicit_role = record.get("role").and_then(Value::as_str);
            let is_user = record
                .get("is_user")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let is_narrator = explicit_role == Some("system")
                || record
                    .pointer("/extra/type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "narrator");
            let role = if is_narrator {
                TextCompletionRole::System
            } else if explicit_role == Some("user") || (explicit_role.is_none() && is_user) {
                TextCompletionRole::User
            } else {
                TextCompletionRole::Assistant
            };
            let raw_mes = record.get("mes").and_then(Value::as_str).unwrap_or("");
            let macro_rendered = history_macros
                .render(raw_mes, MAX_EXPANDED_TEXT_BYTES)
                .map(std::borrow::Cow::into_owned)
                .map_err(|err| {
                    ApplicationError::ValidationError(format!(
                        "text_completion_compiler.macro_render_failed: message #{orig_idx}: {err}"
                    ))
                })?;

            let depth = (total_filtered as i32)
                .saturating_sub(pos as i32)
                .saturating_sub(if is_continue { 2 } else { 1 });
            let placement = match role {
                TextCompletionRole::User => Some(RegexPlacement::UserInput),
                TextCompletionRole::Assistant => Some(RegexPlacement::AiOutput),
                TextCompletionRole::System => None,
            };
            let rendered_mes = if let Some(placement) = placement {
                RegexService::apply_preloaded_scripts(
                    &regex_scripts,
                    &macro_rendered,
                    RegexExecutionOptions {
                        placement: Some(placement),
                        is_markdown: false,
                        is_prompt: true,
                        is_edit: false,
                        depth: Some(depth),
                    },
                    Some(&history_macros),
                )?
            } else {
                macro_rendered
            };

            let name = record
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| match role {
                    TextCompletionRole::User => user_name.clone(),
                    TextCompletionRole::Assistant => char_name.clone(),
                    TextCompletionRole::System => String::new(),
                });
            let force_avatar = record
                .get("force_avatar")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());

            history.push(TextCompletionMessage {
                role,
                name,
                text: rendered_mes,
                is_user: role == TextCompletionRole::User,
                is_system: role == TextCompletionRole::System,
                is_example: false,
                force_avatar,
                original_index: Some(*orig_idx),
            });
        }

        // Resolve prompt_bias (explicit override -> latest message extra.bias -> user_prompt_bias).
        let (raw_prompt_bias, is_user_prompt_bias) = resolve_prompt_bias(
            &dto,
            &raw_messages,
            generation_type,
            &resolved_cfg_settings.user_prompt_bias,
        );
        let prompt_bias = if raw_prompt_bias.is_empty() {
            String::new()
        } else {
            template_session
                .evaluate_segment(&raw_prompt_bias, "prompt_bias", None)
                .await?
        };
        let quiet_prompt = match dto.quiet_prompt.as_deref() {
            Some(qp) if !qp.is_empty() => Some(
                template_session
                    .evaluate_segment(qp, "quiet_prompt", None)
                    .await?,
            ),
            _ => None,
        };

        // Resolve CFG config (explicit override -> header_meta + extension_settings.cfg).
        let cfg_config = dto.cfg_config.clone().or_else(|| {
            resolve_cfg_config_from_settings(
                &settings_json,
                header_meta.as_ref(),
                character.as_deref(),
                is_group_chat,
            )
        });

        let final_macros = template_session.macro_engine_snapshot();
        let substitute = |text: &str| -> String {
            if !text.contains("{{") {
                return text.to_string();
            }
            final_macros
                .render(text, MAX_EXPANDED_TEXT_BYTES)
                .map(std::borrow::Cow::into_owned)
                .unwrap_or_else(|_| text.to_string())
        };

        // 12. Pre-count exact tokens via `TokenizationService` for all candidate strings so
        // `assemble_text_completion_prompt` makes budget decisions with real tokenizer counts.
        let assemble_input = AssembleTextCompletionInput {
            story_config: resolved_cfg_settings.story_config.clone(),
            instruct: resolved_cfg_settings.instruct_config.clone(),
            sysprompt: resolved_cfg_settings.sysprompt_config.clone(),
            cfg: cfg_config,
            user_name,
            char_name,
            is_group: is_group_chat,
            group_member_names,
            generation_type,
            max_context: resolved_cfg_settings.max_context,
            max_response: resolved_cfg_settings.max_response,
            token_padding: resolved_cfg_settings.token_padding,
            system_prompt,
            jailbreak,
            description,
            personality,
            scenario,
            persona: if persona_position == PERSONA_POS_IN_PROMPT {
                evaluated_persona
            } else {
                String::new()
            },
            world_info_before,
            world_info_after,
            world_info_examples_before: wi_em_top,
            world_info_examples_after: wi_em_bottom,
            character_mes_examples,
            history,
            swipe_already_trimmed,
            extension_prompts,
            quiet_prompt,
            quiet_to_loud: dto.quiet_to_loud,
            quiet_name: dto.quiet_name.clone(),
            prompt_bias,
            is_user_prompt_bias,
            force_name2: dto.force_name2,
            custom_stopping_strings: resolved_cfg_settings.custom_stopping_strings,
            custom_stopping_strings_macro: resolved_cfg_settings.custom_stopping_strings_macro,
        };

        let exact_budget_limit = resolved_cfg_settings
            .max_context
            .saturating_sub(resolved_cfg_settings.max_response);

        let token_candidates = collect_token_cache_candidates(&assemble_input, &substitute);
        let mut token_cache = self
            .precompute_token_cache(&tokenizer_model, token_candidates)
            .await;

        // Enforce exact token budget across both positive and optional CFG negative prompts
        // BEFORE finalizing template state or committing any repository side effects.
        let mut overrides = TextCompletionAssemblyOverrides::default();
        let (assembled, exact_prompt_tokens) = loop {
            let missing_tokens = RefCell::new(Vec::<String>::new());
            let assembled = {
                let count_tokens_sync = |text: &str| -> usize {
                    if text.is_empty() {
                        return 0;
                    }
                    if let Some(&cached) = token_cache.get(text) {
                        return cached;
                    }
                    missing_tokens.borrow_mut().push(text.to_string());
                    estimate_tokens_fast(text)
                };
                assemble_text_completion_prompt_with_overrides(
                    &assemble_input,
                    overrides,
                    &substitute,
                    &count_tokens_sync,
                )
            };

            for miss in missing_tokens.into_inner() {
                if let std::collections::hash_map::Entry::Vacant(entry) = token_cache.entry(miss) {
                    let exact = self.count_tokens(&tokenizer_model, entry.key()).await;
                    entry.insert(exact);
                }
            }

            let exact_prompt_tokens = self
                .count_tokens_exact(&tokenizer_model, &assembled.prompt)
                .await?;
            let exact_negative_tokens = match assembled.negative_prompt.as_deref() {
                Some(neg) => self.count_tokens_exact(&tokenizer_model, neg).await?,
                None => 0,
            };

            if exact_prompt_tokens <= exact_budget_limit
                && exact_negative_tokens <= exact_budget_limit
            {
                break (assembled, exact_prompt_tokens);
            }

            if !assemble_input.story_config.pin_examples && assembled.included_examples_count > 0 {
                let next_examples = assembled.included_examples_count - 1;
                overrides.max_examples = Some(
                    overrides
                        .max_examples
                        .map_or(next_examples, |cur| cur.min(next_examples)),
                );
                continue;
            }

            if assembled.history_message_count > 0 {
                if !assemble_input.story_config.pin_examples {
                    overrides.max_examples = Some(0);
                }
                let next_history = assembled.history_message_count - 1;
                overrides.max_history_messages = Some(
                    overrides
                        .max_history_messages
                        .map_or(next_history, |cur| cur.min(next_history)),
                );
                continue;
            }

            return Err(ApplicationError::ValidationError(format!(
                "text_completion_compiler.prompt_exceeds_token_budget: fixed prompt exceeds exact token budget {exact_budget_limit} (positive_prompt_tokens={exact_prompt_tokens}, negative_prompt_tokens={exact_negative_tokens}, max_context={}, max_response={})",
                resolved_cfg_settings.max_context, resolved_cfg_settings.max_response
            )));
        };

        // 13. Finalize TemplateSession & build Provenance.
        let (finalized_tpl, template_trace) = template_session.finalize().into_trace();

        let mut next_scene_working_set = effective_state.scene_working_set.clone();
        if !matches!(
            generation_type,
            TextCompletionGenerationType::Quiet | TextCompletionGenerationType::Impersonate
        ) {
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
            .then_some(character_storage_stem.clone())
            .flatten()
            .map(|stem| (stem, finalized_tpl.character_variables));

        let provenance = build_provenance_dto(
            &assembled,
            exact_prompt_tokens,
            wi_provenance_pieces,
            world_info.trace,
            template_trace,
        );

        // 14. Commit state when `!effective_preview` (matching ChatCompletion semantics).
        let state_binding = if !effective_preview && let Some(ref chat_ref) = dto.chat_ref {
            raw_messages.last().and_then(|last| {
                let chat_state_mutated = next_variables != effective_state.variables
                    || next_scene_working_set != effective_state.scene_working_set;
                let bind_pointer = match generation_type {
                    TextCompletionGenerationType::Swipe => false,
                    TextCompletionGenerationType::Impersonate
                    | TextCompletionGenerationType::Quiet => chat_state_mutated,
                    _ => true,
                };
                if !bind_pointer && next_message_variables.is_none() {
                    return None;
                }
                Some(ChatStateBinding {
                    chat_ref: chat_ref.clone(),
                    message_index: raw_messages.len() - 1,
                    swipe_id: last["swipe_id"].as_u64().unwrap_or(0) as usize,
                    message_variables: next_message_variables.clone(),
                    allow_append_next_swipe: false,
                    bind_chat_state_pointer: bind_pointer,
                })
            })
        } else {
            None
        };
        let is_live_tail_bound = dto.up_to_message_count.is_none()
            && state_binding
                .as_ref()
                .is_some_and(|b| b.bind_chat_state_pointer);

        let mut committed_scopes = Vec::new();
        let committed = if effective_preview {
            ChatStateCommitOutcome::default()
        } else {
            let chat_key = resolved_stable_chat_id.trim();
            let chat_scope_key = if chat_key.is_empty() {
                String::new()
            } else if is_live_tail_bound {
                format!("chat:{chat_key}")
            } else if let Some(binding) =
                state_binding.as_ref().filter(|b| b.bind_chat_state_pointer)
            {
                format!(
                    "chat:{chat_key}:floor:{}:{}",
                    binding.message_index, binding.swipe_id
                )
            } else {
                String::new()
            };
            let msg_scope_key = if let (Some(_), Some(binding)) =
                (&next_message_variables, &state_binding)
                && !chat_key.is_empty()
            {
                format!(
                    "message:{chat_key}:{}:{}",
                    binding.message_index, binding.swipe_id
                )
            } else {
                String::new()
            };

            let global_update = (!next_global_variable_ops.is_empty())
                .then_some(GlobalVariablesUpdate::Patch(next_global_variable_ops));
            let outcome = self
                .chat_state_service
                .commit_compiled_context_state(
                    state_binding.clone(),
                    &effective_state,
                    next_variables.clone(),
                    next_scene_working_set.clone(),
                    global_update,
                )
                .await?;

            if outcome.state.is_some() && !chat_scope_key.is_empty() {
                let rev = self
                    .prompt_template_service
                    .host_scope_coordinator()
                    .advance_scope_revision(&chat_scope_key);
                committed_scopes.push(CommittedScopeUpdateDto {
                    scope: "chat".to_string(),
                    scope_key: chat_scope_key,
                    revision: rev,
                    variables: next_variables.clone(),
                    resolved_message_id: state_binding.as_ref().map(|b| b.message_index),
                    resolved_swipe_id: state_binding.as_ref().map(|b| b.swipe_id),
                });
            }
            if let (Some(msg_vars), Some(binding)) = (&next_message_variables, &state_binding)
                && !msg_scope_key.is_empty()
            {
                let rev = self
                    .prompt_template_service
                    .host_scope_coordinator()
                    .advance_scope_revision(&msg_scope_key);
                committed_scopes.push(CommittedScopeUpdateDto {
                    scope: "message".to_string(),
                    scope_key: msg_scope_key,
                    revision: rev,
                    variables: msg_vars.clone(),
                    resolved_message_id: Some(binding.message_index),
                    resolved_swipe_id: Some(binding.swipe_id),
                });
            }
            if let Some(ref globals) = outcome.global_variables {
                let rev = self
                    .prompt_template_service
                    .host_scope_coordinator()
                    .advance_scope_revision("global");
                committed_scopes.push(CommittedScopeUpdateDto {
                    scope: "global".to_string(),
                    scope_key: "global".to_string(),
                    revision: rev,
                    variables: globals.clone(),
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                });
            }
            if let Some((stem, char_vars)) = next_character_variables {
                self.persist_character_variables(&stem, &char_vars).await?;
                let scope_key = format!("character:{stem}");
                let rev = self
                    .prompt_template_service
                    .host_scope_coordinator()
                    .advance_scope_revision(&scope_key);
                committed_scopes.push(CommittedScopeUpdateDto {
                    scope: "character".to_string(),
                    scope_key,
                    revision: rev,
                    variables: char_vars,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                });
            }
            outcome
        };

        let final_state = committed.state.as_ref().unwrap_or(&effective_state);
        let state_changed = committed.state.is_some()
            || committed.settings_revision_transition.is_some()
            || !committed_scopes.is_empty();

        Ok(CompileTextCompletionResultDto {
            prompt: assembled.prompt,
            stop_strings: assembled.stop_strings,
            negative_prompt: assembled.negative_prompt,
            positive_prompt: assembled.positive_prompt,
            cfg_guidance_scale: assembled.cfg_guidance_scale,
            prompt_tokens: exact_prompt_tokens,
            history_message_count: assembled.history_message_count,
            provenance,
            world_info_activation: wi_activation_payload,
            effective_state_id: (!final_state.state_id.is_empty())
                .then_some(final_state.state_id.clone()),
            state_changed,
            next_variables,
            next_global_variables: committed.global_variables.or(next_global_variables),
            settings_revision_transition: committed.settings_revision_transition,
            next_scene_working_set: serde_json::to_value(next_scene_working_set).map_err(|e| {
                ApplicationError::InternalError(format!(
                    "Failed to serialize next_scene_working_set: {e}"
                ))
            })?,
            committed_scopes,
        })
    }

    // =========================================================================
    // DataSource adapters (Repositories vs AppState Services)
    // =========================================================================

    async fn resolve_stable_chat_id(
        &self,
        chat_ref: &AgentChatRef,
        explicit: Option<&str>,
    ) -> Result<String, ApplicationError> {
        if let Some(stable) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(stable.to_string());
        }
        match &self.data_source {
            TextCompletionDataSource::Repositories {
                chat_repository,
                group_chat_repository,
                ..
            } => {
                resolve_authoritative_chat_scope_key(
                    chat_ref,
                    explicit,
                    chat_repository.as_ref(),
                    group_chat_repository.as_ref(),
                )
                .await
            }
            TextCompletionDataSource::Services { .. } => match chat_ref {
                AgentChatRef::Group { chat_id } => {
                    let trimmed = chat_id.trim();
                    if trimmed.is_empty() {
                        return Err(ApplicationError::ValidationError(
                            "Group chatRef.chatId is required".to_string(),
                        ));
                    }
                    Ok(trimmed.to_string())
                }
                AgentChatRef::Character {
                    character_id,
                    file_name,
                } => {
                    let (header, _) = self.load_chat_history(chat_ref).await?;
                    header
                        .as_ref()
                        .and_then(|h| h.get("integrity"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .ok_or_else(|| {
                            ApplicationError::ValidationError(format!(
                                "Character chat `{character_id}/{file_name}` is missing chat_metadata.integrity; pass stableChatId or initialize chat header integrity"
                            ))
                        })
                }
            },
        }
    }

    async fn resolve_character_stem_hint(
        &self,
        dto: &CompileTextCompletionContextDto,
    ) -> Result<Option<String>, ApplicationError> {
        let lookup = dto
            .character_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| match &dto.chat_ref {
                Some(AgentChatRef::Character { character_id, .. }) => {
                    let t = character_id.trim();
                    (!t.is_empty()).then_some(t)
                }
                _ => None,
            })
            .or_else(|| {
                dto.active_character_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        Ok(lookup.map(|s| {
            s.strip_suffix(".png")
                .or_else(|| s.strip_suffix(".PNG"))
                .unwrap_or(s)
                .to_string()
        }))
    }

    async fn load_settings_and_quick_replies(&self) -> Result<(Value, Value), ApplicationError> {
        match &self.data_source {
            TextCompletionDataSource::Repositories {
                settings_repository,
                ..
            } => {
                let settings_val = match settings_repository.load_user_settings().await {
                    Ok(stored) => serde_json::from_str::<Value>(&stored.settings.to_string())
                        .unwrap_or_else(|_| Value::Object(Map::new())),
                    Err(DomainError::NotFound(_)) => Value::Object(Map::new()),
                    Err(err) => return Err(ApplicationError::from(err)),
                };
                let qr = load_quick_replies_index(settings_repository.as_ref()).await;
                Ok((settings_val, qr))
            }
            TextCompletionDataSource::Services {
                settings_service, ..
            } => {
                let dto = match settings_service.get_sillytavern_settings().await {
                    Ok(dto) => dto,
                    Err(ApplicationError::NotFound(_)) => {
                        return Ok((Value::Object(Map::new()), Value::Null));
                    }
                    Err(err) => return Err(err),
                };
                let aggregate: Value = serde_json::from_slice(&dto.bytes).map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "Failed to parse SillyTavern settings aggregate: {err}"
                    ))
                })?;
                let settings_val = aggregate
                    .get("settings")
                    .and_then(Value::as_str)
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let mut qr_map = Map::new();
                if let Some(arr) = aggregate
                    .get("quick_reply_presets")
                    .and_then(Value::as_array)
                {
                    for item in arr {
                        let parsed = if let Some(s) = item.as_str() {
                            serde_json::from_str::<Value>(s).ok()
                        } else {
                            Some(item.clone())
                        };
                        if let Some(val) = parsed
                            && let Some(name) = val
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                        {
                            qr_map.insert(name.to_string(), val);
                        }
                    }
                }
                let qr_val = if qr_map.is_empty() {
                    Value::Null
                } else {
                    Value::Object(qr_map)
                };
                Ok((settings_val, qr_val))
            }
        }
    }

    async fn load_chat_history(
        &self,
        chat_ref: &AgentChatRef,
    ) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
        match &self.data_source {
            TextCompletionDataSource::Repositories {
                chat_repository,
                group_chat_repository,
                ..
            } => {
                let (header, messages) = load_chat_header_and_messages(
                    chat_ref,
                    chat_repository.as_ref(),
                    group_chat_repository.as_ref(),
                )
                .await?;
                let header_meta = header.and_then(|h| h.get("chat_metadata").cloned());
                Ok((header_meta, messages))
            }
            TextCompletionDataSource::Services {
                chat_service,
                group_chat_service,
                ..
            } => {
                let tail = match chat_ref {
                    AgentChatRef::Character {
                        character_id,
                        file_name,
                    } => {
                        match chat_service
                            .get_chat_payload_tail_lines(character_id, file_name, CHAT_PAGE_SIZE)
                            .await
                        {
                            Ok(t) => t,
                            Err(ApplicationError::NotFound(_)) => return Ok((None, Vec::new())),
                            Err(err) => return Err(err),
                        }
                    }
                    AgentChatRef::Group { chat_id } => {
                        match group_chat_service
                            .get_group_chat_payload_tail_lines(chat_id, CHAT_PAGE_SIZE)
                            .await
                        {
                            Ok(t) => t,
                            Err(ApplicationError::NotFound(_)) => return Ok((None, Vec::new())),
                            Err(err) => return Err(err),
                        }
                    }
                };
                let header_meta = (!tail.header.trim().is_empty())
                    .then(|| serde_json::from_str::<Value>(&tail.header).ok())
                    .flatten()
                    .and_then(|h| h.get("chat_metadata").cloned());

                let mut pages = vec![tail.lines];
                let mut cursor = tail.cursor;
                let mut has_more = tail.has_more_before;

                while has_more {
                    let chunk = match chat_ref {
                        AgentChatRef::Character {
                            character_id,
                            file_name,
                        } => {
                            chat_service
                                .get_chat_payload_before_lines(
                                    character_id,
                                    file_name,
                                    cursor,
                                    CHAT_PAGE_SIZE,
                                )
                                .await?
                        }
                        AgentChatRef::Group { chat_id } => {
                            group_chat_service
                                .get_group_chat_payload_before_lines(
                                    chat_id,
                                    cursor,
                                    CHAT_PAGE_SIZE,
                                )
                                .await?
                        }
                    };
                    pages.push(chunk.lines);
                    cursor = chunk.cursor;
                    has_more = chunk.has_more_before;
                }

                pages.reverse();
                let mut messages = Vec::new();
                for lines in pages {
                    for line in lines {
                        let parsed = serde_json::from_str::<Value>(&line).map_err(|err| {
                            ApplicationError::ValidationError(format!(
                                "Invalid JSONL message in chat history: {err}"
                            ))
                        })?;
                        if !parsed.is_object() {
                            return Err(ApplicationError::ValidationError(
                                "Invalid JSONL message in chat history: expected JSON object"
                                    .to_string(),
                            ));
                        }
                        messages.push(parsed);
                    }
                }
                Ok((header_meta, messages))
            }
        }
    }

    async fn load_primary_character(
        &self,
        dto: &CompileTextCompletionContextDto,
    ) -> Result<(Option<Arc<Character>>, Option<String>), ApplicationError> {
        let lookup = match &dto.chat_ref {
            Some(AgentChatRef::Character { character_id, .. }) => dto
                .character_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let t = character_id.trim();
                    (!t.is_empty()).then_some(t)
                }),
            _ => dto
                .character_id
                .as_deref()
                .or(dto.active_character_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        };

        let character = match lookup {
            Some(name) => self.load_character_optional(name).await?,
            None => None,
        };
        let stem = character
            .as_ref()
            .and_then(|c| {
                c.avatar
                    .strip_suffix(".png")
                    .or_else(|| c.avatar.strip_suffix(".PNG"))
                    .map(ToOwned::to_owned)
            })
            .or_else(|| {
                dto.character_id.as_deref().map(|s| {
                    s.strip_suffix(".png")
                        .or_else(|| s.strip_suffix(".PNG"))
                        .unwrap_or(s)
                        .to_string()
                })
            });
        Ok((character, stem))
    }

    async fn load_character_optional(
        &self,
        name: &str,
    ) -> Result<Option<Arc<Character>>, ApplicationError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        match &self.data_source {
            TextCompletionDataSource::Repositories {
                character_repository,
                ..
            } => load_optional_character(character_repository.as_ref(), trimmed).await,
            TextCompletionDataSource::Services {
                character_service, ..
            } => {
                let candidate_stem = trimmed
                    .strip_suffix(".png")
                    .or_else(|| trimmed.strip_suffix(".PNG"))
                    .unwrap_or(trimmed);
                if candidate_stem.is_empty()
                    || !tt_contracts::client_asset_paths::validate_path_segment(candidate_stem)
                {
                    return Ok(None);
                }
                match character_service.get_character(candidate_stem).await {
                    Ok(dto) => Ok(Some(Arc::new(character_from_dto(dto)))),
                    Err(ApplicationError::NotFound(_)) => {
                        let all = character_service.get_all_characters(true).await?;
                        let matched = all.into_iter().find(|c| {
                            c.avatar.eq_ignore_ascii_case(trimmed)
                                || c.name.eq_ignore_ascii_case(trimmed)
                        });
                        let Some(found) = matched else {
                            return Ok(None);
                        };
                        let found_stem = found
                            .avatar
                            .strip_suffix(".png")
                            .or_else(|| found.avatar.strip_suffix(".PNG"))
                            .unwrap_or(&found.avatar);
                        match character_service.get_character(found_stem).await {
                            Ok(full_dto) => Ok(Some(Arc::new(character_from_dto(full_dto)))),
                            Err(ApplicationError::NotFound(_)) => Ok(None),
                            Err(err) => Err(err),
                        }
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    async fn load_group(
        &self,
        group_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> Result<Option<Group>, ApplicationError> {
        let target_id = group_id.map(str::trim).filter(|s| !s.is_empty());
        let target_chat = chat_id.map(str::trim).filter(|s| !s.is_empty());
        match &self.data_source {
            TextCompletionDataSource::Repositories {
                group_repository, ..
            } => {
                let Some(repo) = group_repository else {
                    return Ok(None);
                };
                if let Some(id) = target_id
                    && let Some(group) = repo.get_group(id).await?
                {
                    return Ok(Some(group));
                }
                if let Some(cid) = target_chat {
                    let all = repo.get_all_groups().await?;
                    return Ok(all.into_iter().find(|g| {
                        g.id == cid || g.chat_id == cid || g.chats.iter().any(|c| c == cid)
                    }));
                }
                Ok(None)
            }
            TextCompletionDataSource::Services { group_service, .. } => {
                if let Some(id) = target_id
                    && let Some(group) = group_service.get_group(id).await?
                {
                    return Ok(Some(group));
                }
                if let Some(cid) = target_chat {
                    let all = group_service.get_all_groups().await?;
                    return Ok(all.into_iter().find(|g| {
                        g.id == cid || g.chat_id == cid || g.chats.iter().any(|c| c == cid)
                    }));
                }
                Ok(None)
            }
        }
    }

    async fn load_effective_regexes(
        &self,
        character_stem: Option<&str>,
    ) -> Result<Vec<RegexScript>, ApplicationError> {
        match &self.data_source {
            TextCompletionDataSource::Repositories { regex_service, .. } => Ok(regex_service
                .list_effective_regexes(character_stem, None, &TavernRegexQueryDto::default())
                .await?
                .into_iter()
                .map(|scoped| scoped.script)
                .collect()),
            TextCompletionDataSource::Services {
                tavern_helper_service,
                ..
            } => {
                let ctx = TavernChatContextDto {
                    character_id: character_stem.map(ToOwned::to_owned),
                    character_name: character_stem.map(ToOwned::to_owned),
                    ..Default::default()
                };
                Ok(tavern_helper_service
                    .get_tavern_regexes(&ctx, &TavernRegexQueryDto::default())
                    .await?
                    .into_iter()
                    .map(|scoped| scoped.script)
                    .collect())
            }
        }
    }

    async fn persist_character_variables(
        &self,
        stem: &str,
        variables: &Map<String, Value>,
    ) -> Result<(), ApplicationError> {
        match &self.data_source {
            TextCompletionDataSource::Repositories {
                character_repository,
                ..
            } => {
                persist_character_tavern_variables(character_repository.as_ref(), stem, variables)
                    .await
            }
            TextCompletionDataSource::Services {
                tavern_helper_service,
                ..
            } => {
                let ctx = TavernChatContextDto {
                    character_id: Some(stem.to_string()),
                    character_name: Some(stem.to_string()),
                    ..Default::default()
                };
                let mut card = tavern_helper_service
                    .get_character(&ctx, Some(stem))
                    .await?;
                if let Some(obj) = card.as_object_mut() {
                    let data_obj = obj
                        .entry("data")
                        .or_insert_with(|| Value::Object(Map::new()))
                        .as_object_mut()
                        .ok_or_else(|| {
                            ApplicationError::InternalError(
                                "Invalid character card data object".to_string(),
                            )
                        })?;
                    let ext_obj = data_obj
                        .entry("extensions")
                        .or_insert_with(|| Value::Object(Map::new()))
                        .as_object_mut()
                        .ok_or_else(|| {
                            ApplicationError::InternalError(
                                "Invalid character card extensions object".to_string(),
                            )
                        })?;
                    let mut section = ext_obj
                        .get("tavern_helper")
                        .and_then(tavern_helper_value_to_map)
                        .unwrap_or_default();
                    section.remove("variales");
                    section.insert("variables".to_string(), Value::Object(variables.clone()));
                    ext_obj.insert("tavern_helper".to_string(), Value::Object(section));
                }
                let _ = tavern_helper_service
                    .replace_character(&ctx, Some(stem), card)
                    .await?;
                Ok(())
            }
        }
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

    /// Strict tokenizer verification used exclusively for the final positive/negative prompt
    /// budget gate: never falls back to fast heuristics and rejects `fallback == true` results
    /// before template finalization or any state persistence can occur.
    async fn count_tokens_exact(&self, model: &str, text: &str) -> Result<usize, ApplicationError> {
        if text.is_empty() {
            return Ok(0);
        }
        if model.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "text_completion_compiler.tokenizer_unavailable: empty tokenizer model cannot verify exact prompt token budget"
                    .to_string(),
            ));
        }
        let res = self
            .tokenization_service
            .count_text_tokens(TextTokenCountRequestDto {
                model: model.to_owned(),
                text: text.to_owned(),
            })
            .await
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "text_completion_compiler.tokenizer_unavailable: exact token verification failed for model '{model}': {err}"
                ))
            })?;
        if res.fallback {
            return Err(ApplicationError::ValidationError(format!(
                "text_completion_compiler.tokenizer_fallback_rejected: tokenizer '{model}' returned fallback estimate ({}) instead of exact count",
                res.count
            )));
        }
        Ok(res.count)
    }

    /// Pre-computes exact `TokenizationService` counts for all collected candidate strings.
    async fn precompute_token_cache(
        &self,
        model: &str,
        candidates: HashSet<String>,
    ) -> HashMap<String, usize> {
        let mut cache = HashMap::with_capacity(candidates.len());
        for text in candidates {
            let count = self.count_tokens(model, &text).await;
            cache.insert(text, count);
        }
        cache
    }
}

/// Collects formatted candidate strings synchronously before async token counting so no
/// closure reference is held across an `.await` point (keeping the compiled future `Send`).
fn collect_token_cache_candidates(
    input: &AssembleTextCompletionInput,
    substitute: &dyn Fn(&str) -> String,
) -> HashSet<String> {
    let mut unique = HashSet::<String>::new();

    if let Some(ref cfg) = input.cfg
        && cfg.is_active()
    {
        if let Some(ref pos) = cfg.positive_prompt
            && !pos.is_empty()
        {
            unique.insert(substitute(pos));
        }
        if let Some(ref neg) = cfg.negative_prompt
            && !neg.is_empty()
        {
            unique.insert(substitute(neg));
        }
    }

    if !input.story_config.chat_start.is_empty() {
        unique.insert(format!("{}\n", substitute(&input.story_config.chat_start)));
    }

    for (idx, msg) in input.history.iter().enumerate() {
        if !msg.text.is_empty() {
            let clean = msg.text.replace('\r', "");
            if input.instruct.enabled {
                let mut seqs = vec![InstructSequenceOverride::None];
                if idx == 0 {
                    seqs.push(InstructSequenceOverride::First);
                }
                if (msg.is_user && !msg.is_system) || idx + 1 == input.history.len() {
                    seqs.push(InstructSequenceOverride::Last);
                }
                for force_seq in seqs {
                    let formatted = format_instruct_message(
                        msg,
                        &input.instruct,
                        input.is_group,
                        &input.user_name,
                        &input.char_name,
                        force_seq,
                        substitute,
                    );
                    unique.insert(formatted.replace('\r', ""));
                }
            } else if !msg.is_system && !msg.name.is_empty() {
                unique.insert(format!("{}: {}\n", msg.name, clean));
            }
            unique.insert(format!("{clean}\n"));
            unique.insert(clean);
        }
    }
    for ext in &input.extension_prompts {
        if !ext.value.is_empty() {
            let clean = ext.value.replace('\r', "");
            unique.insert(format!("{clean}\n"));
            unique.insert(clean);
        }
    }
    let mut all_example_sources = Vec::<&str>::new();
    for ex in &input.world_info_examples_before {
        if !ex.is_empty() {
            all_example_sources.push(ex.as_str());
        }
    }
    if !input.character_mes_examples.is_empty() {
        all_example_sources.push(input.character_mes_examples.as_str());
    }
    for ex in &input.world_info_examples_after {
        if !ex.is_empty() {
            all_example_sources.push(ex.as_str());
        }
    }
    for source in all_example_sources {
        let parsed = tt_domain::models::text_completion_prompt::parse_mes_examples(
            source,
            input.instruct.enabled,
            &input.story_config,
            substitute,
        );
        for block in &parsed {
            unique.insert(block.replace('\r', ""));
        }
        if input.instruct.enabled {
            let formatted = tt_domain::models::text_completion_prompt::format_instruct_examples(
                &parsed,
                &input.user_name,
                &input.char_name,
                input.is_group,
                &input.group_member_names,
                &input.story_config,
                &input.instruct,
                substitute,
            );
            for block in formatted {
                unique.insert(block.replace('\r', ""));
            }
        }
    }
    if !input.jailbreak.is_empty() {
        unique.insert(input.jailbreak.replace('\r', ""));
    }
    if let Some(ref qp) = input.quiet_prompt
        && !qp.is_empty()
    {
        unique.insert(qp.replace('\r', ""));
    }

    unique
}

// =============================================================================
// Settings, Card Composition, CFG & Provenance Helpers
// =============================================================================

struct ExtractedTcSettings {
    story_config: StoryStringConfig,
    instruct_config: InstructModeConfig,
    sysprompt_config: SysPromptConfig,
    max_context: usize,
    max_response: usize,
    token_padding: usize,
    persona_description: String,
    persona_position: i32,
    persona_depth: usize,
    persona_role: u8,
    persona_lorebook: String,
    user_prompt_bias: String,
    custom_stopping_strings: Vec<String>,
    custom_stopping_strings_macro: bool,
    global_world_books: Vec<String>,
    world_info_settings: LoadedWorldInfoSettings,
}

fn extract_tc_settings(
    settings_json: &Value,
    dto: &CompileTextCompletionContextDto,
) -> ExtractedTcSettings {
    let power_user = settings_json.get("power_user").and_then(Value::as_object);
    let context_obj = power_user
        .and_then(|pu| pu.get("context"))
        .and_then(Value::as_object);
    let instruct_obj = power_user
        .and_then(|pu| pu.get("instruct"))
        .and_then(Value::as_object);
    let sysprompt_obj = power_user
        .and_then(|pu| pu.get("sysprompt"))
        .and_then(Value::as_object);

    // StoryStringConfig
    let mut story_config = dto.story_string_config.clone().unwrap_or_else(|| {
        let mut cfg = StoryStringConfig::default();
        if let Some(ctx) = context_obj {
            if let Some(v) = ctx.get("story_string").and_then(Value::as_str) {
                cfg.story_string = v.to_string();
            }
            if let Some(v) = ctx.get("example_separator").and_then(Value::as_str) {
                cfg.example_separator = v.to_string();
            }
            if let Some(v) = ctx.get("chat_start").and_then(Value::as_str) {
                cfg.chat_start = v.to_string();
            }
            if let Some(v) = ctx.get("story_string_position").and_then(Value::as_i64) {
                cfg.story_string_position = v as i32;
            }
            if let Some(v) = ctx.get("story_string_depth").and_then(Value::as_u64) {
                cfg.story_string_depth = v as usize;
            }
            if let Some(v) = ctx.get("story_string_role").and_then(Value::as_u64) {
                cfg.story_string_role = v.min(2) as u8;
            }
            if let Some(v) = ctx.get("use_stop_strings").and_then(Value::as_bool) {
                cfg.use_stop_strings = v;
            }
            if let Some(v) = ctx.get("names_as_stop_strings").and_then(Value::as_bool) {
                cfg.names_as_stop_strings = v;
            }
        }
        if let Some(pu) = power_user {
            if let Some(v) = pu.get("always_force_name2").and_then(Value::as_bool) {
                cfg.always_force_name2 = v;
            }
            if let Some(v) = pu.get("trim_sentences").and_then(Value::as_bool) {
                cfg.trim_sentences = v;
            }
            if let Some(v) = pu.get("single_line").and_then(Value::as_bool) {
                cfg.single_line = v;
            }
            if let Some(v) = pu.get("collapse_newlines").and_then(Value::as_bool) {
                cfg.collapse_newlines = v;
            }
            if let Some(v) = pu.get("pin_examples").and_then(Value::as_bool) {
                cfg.pin_examples = v;
            }
            if let Some(v) = pu.get("strip_examples").and_then(Value::as_bool) {
                cfg.strip_examples = v;
            }
        }
        if cfg.story_string.is_empty() && context_obj.is_none() {
            cfg.story_string = DEFAULT_STORY_STRING.to_string();
        }
        cfg
    });
    if let Some(force) = dto.always_force_name2 {
        story_config.always_force_name2 = force;
    }

    // InstructModeConfig (honoring legacy migration fields `separator_sequence`, `names`, `names_force_groups`)
    let instruct_config = dto.instruct_config.clone().unwrap_or_else(|| {
        let Some(ins) = instruct_obj else {
            return InstructModeConfig::default();
        };
        let mut cfg = serde_json::from_value::<InstructModeConfig>(Value::Object(ins.clone()))
            .unwrap_or_default();
        if cfg.output_suffix.is_empty()
            && let Some(sep) = ins.get("separator_sequence").and_then(Value::as_str)
        {
            cfg.output_suffix = sep.to_string();
        }
        if ins.get("names_behavior").is_none()
            && let Some(names) = ins.get("names").and_then(Value::as_bool)
        {
            let force_groups = ins
                .get("names_force_groups")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            cfg.names_behavior = if names {
                NAMES_BEHAVIOR_ALWAYS
            } else if force_groups {
                NAMES_BEHAVIOR_FORCE
            } else {
                NAMES_BEHAVIOR_NONE
            };
        }
        cfg
    });

    // SysPromptConfig
    let sysprompt_config = dto.sysprompt_config.clone().unwrap_or_else(|| {
        let mut cfg = SysPromptConfig::default();
        if let Some(sp) = sysprompt_obj {
            if let Some(v) = sp.get("enabled").and_then(Value::as_bool) {
                cfg.enabled = v;
            }
            if let Some(v) = sp.get("content").and_then(Value::as_str) {
                cfg.content = v.to_string();
            }
            if let Some(v) = sp.get("post_history").and_then(Value::as_str) {
                cfg.post_history = v.to_string();
            }
        }
        if let Some(pu) = power_user {
            if let Some(v) = pu.get("prefer_character_prompt").and_then(Value::as_bool) {
                cfg.prefer_character_prompt = v;
            }
            if let Some(v) = pu
                .get("prefer_character_jailbreak")
                .and_then(Value::as_bool)
            {
                cfg.prefer_character_jailbreak = v;
            }
        }
        cfg
    });

    let max_context = dto
        .max_context
        .or_else(|| {
            settings_json
                .get("max_context")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
        })
        .or_else(|| {
            settings_json
                .pointer("/textgenerationwebui_settings/max_context")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
        })
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_CONTEXT);

    let max_response = dto
        .max_response
        .or_else(|| {
            settings_json
                .get("amount_gen")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
        })
        .or_else(|| {
            settings_json
                .pointer("/textgenerationwebui_settings/max_new_tokens")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
        })
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_RESPONSE);

    let token_padding = dto
        .token_padding
        .or_else(|| {
            power_user
                .and_then(|pu| pu.get("token_padding"))
                .and_then(Value::as_u64)
                .map(|v| v as usize)
        })
        .unwrap_or(DEFAULT_TOKEN_PADDING);

    let persona_description = power_user
        .and_then(|pu| pu.get("persona_description"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let persona_position = power_user
        .and_then(|pu| pu.get("persona_description_position"))
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(PERSONA_POS_IN_PROMPT);
    let persona_depth = power_user
        .and_then(|pu| pu.get("persona_description_depth"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(2);
    let persona_role = power_user
        .and_then(|pu| pu.get("persona_description_role"))
        .and_then(Value::as_u64)
        .map(|v| v.min(2) as u8)
        .unwrap_or(EXTENSION_ROLE_SYSTEM);
    let persona_lorebook = power_user
        .and_then(|pu| pu.get("persona_description_lorebook"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let user_prompt_bias = power_user
        .and_then(|pu| pu.get("user_prompt_bias"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let custom_stopping_strings = dto.custom_stopping_strings.clone().unwrap_or_else(|| {
        parse_custom_stopping_strings(power_user.and_then(|pu| pu.get("custom_stopping_strings")))
    });
    let custom_stopping_strings_macro = dto
        .custom_stopping_strings_macro
        .or_else(|| {
            power_user
                .and_then(|pu| pu.get("custom_stopping_strings_macro"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(true);

    // WorldInfo settings parsed via shared `context_compiler_service` helper
    // (supports nested `world_info_settings.*`, flat legacy `world_info_*`, and min_activations).
    let settings_doc = JsonDocument::from_serialize(settings_json).unwrap_or_default();
    let world_info_settings = load_world_info_settings_from_doc(&settings_doc);

    let global_world_books = settings_json
        .pointer("/world_info_settings/world_info/globalSelect")
        .or_else(|| settings_json.pointer("/world_info/globalSelect"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    ExtractedTcSettings {
        story_config,
        instruct_config,
        sysprompt_config,
        max_context,
        max_response,
        token_padding,
        persona_description,
        persona_position,
        persona_depth,
        persona_role,
        persona_lorebook,
        user_prompt_bias,
        custom_stopping_strings,
        custom_stopping_strings_macro,
        global_world_books,
        world_info_settings,
    }
}

fn parse_custom_stopping_strings(val: Option<&Value>) -> Vec<String> {
    let Some(val) = val else {
        return Vec::new();
    };
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        Value::String(raw) if !raw.trim().is_empty() => serde_json::from_str::<Vec<String>>(raw)
            .unwrap_or_default()
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

struct ComposedCardFields {
    description: String,
    personality: String,
    scenario: String,
    mes_example: String,
    system_prompt: String,
    post_history_instructions: String,
    depth_prompt: String,
    depth_prompt_depth: usize,
    depth_prompt_role: u8,
}

fn compose_card_fields(
    primary: Option<&Character>,
    group: Option<&Group>,
    group_members: &[Arc<Character>],
    header_meta: Option<&Value>,
    user_name: &str,
) -> ComposedCardFields {
    let scenario_override = header_meta
        .and_then(|m| m.get("scenario"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let mes_examples_override = header_meta
        .and_then(|m| m.get("mes_example"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let (depth_prompt, depth_prompt_depth, depth_prompt_role) = primary
        .and_then(|c| c.data.extensions.get("depth_prompt"))
        .and_then(Value::as_object)
        .map(|dp| {
            let text = dp
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let depth = dp.get("depth").and_then(Value::as_u64).unwrap_or(4) as usize;
            let role = parse_role_value(dp.get("role"));
            (text, depth, role)
        })
        .unwrap_or_else(|| (String::new(), 4, EXTENSION_ROLE_SYSTEM));

    let system_prompt = primary
        .map(|c| c.data.system_prompt.clone())
        .unwrap_or_default();
    let post_history_instructions = primary
        .map(|c| c.data.post_history_instructions.clone())
        .unwrap_or_default();

    // Group APPEND / APPEND_DISABLED concatenation (matches `getGroupCharacterCardsLazy`).
    if let Some(grp) = group
        && matches!(
            grp.generation_mode,
            GROUP_GEN_MODE_APPEND | GROUP_GEN_MODE_APPEND_DISABLED
        )
        && !group_members.is_empty()
    {
        let join_prefix = &grp.generation_mode_join_prefix;
        let join_suffix = &grp.generation_mode_join_suffix;

        let collect_field =
            |field_name: &str, getter: fn(&Character) -> &str, ensure_start: bool| -> String {
                let mut parts = Vec::<String>::new();
                for member in group_members {
                    let raw = getter(member).trim();
                    if raw.is_empty() {
                        continue;
                    }
                    let mut val = if ensure_start && !raw.starts_with("<START>") {
                        format!("<START>\n{raw}")
                    } else {
                        raw.to_string()
                    };
                    let prefix = replace_group_field_placeholders(
                        join_prefix,
                        field_name,
                        &member.name,
                        user_name,
                    );
                    let suffix = replace_group_field_placeholders(
                        join_suffix,
                        field_name,
                        &member.name,
                        user_name,
                    );
                    val =
                        replace_group_field_placeholders(&val, field_name, &member.name, user_name);
                    parts.push(format!("{prefix}{val}{suffix}"));
                }
                parts.join("\n")
            };

        return ComposedCardFields {
            description: collect_field("Description", |c| &c.description, false),
            personality: collect_field("Personality", |c| &c.personality, false),
            scenario: scenario_override
                .unwrap_or_else(|| collect_field("Scenario", |c| &c.scenario, false)),
            mes_example: mes_examples_override
                .unwrap_or_else(|| collect_field("Example Messages", |c| &c.mes_example, true)),
            system_prompt,
            post_history_instructions,
            depth_prompt,
            depth_prompt_depth,
            depth_prompt_role,
        };
    }

    ComposedCardFields {
        description: primary.map(|c| c.description.clone()).unwrap_or_default(),
        personality: primary.map(|c| c.personality.clone()).unwrap_or_default(),
        scenario: scenario_override
            .or_else(|| primary.map(|c| c.scenario.clone()))
            .unwrap_or_default(),
        mes_example: mes_examples_override
            .or_else(|| primary.map(|c| c.mes_example.clone()))
            .unwrap_or_default(),
        system_prompt,
        post_history_instructions,
        depth_prompt,
        depth_prompt_depth,
        depth_prompt_role,
    }
}

fn replace_group_field_placeholders(
    template: &str,
    field_name: &str,
    char_name: &str,
    user_name: &str,
) -> String {
    if template.is_empty() {
        return String::new();
    }
    let out = replace_ascii_case_insensitive(template, "<FIELDNAME>", field_name);
    let out = replace_ascii_case_insensitive(&out, "{{char}}", char_name);
    replace_ascii_case_insensitive(&out, "{{user}}", user_name)
}

fn replace_original_macro(template: &str, original: &str) -> String {
    replace_ascii_case_insensitive(template, "{{original}}", original)
}

fn replace_ascii_case_insensitive(input: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || input.len() < needle.len() {
        return input.to_string();
    }
    let lower_input = input.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower_input[cursor..].find(&lower_needle) {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        out.push_str(replacement);
        cursor = start + needle.len();
    }
    out.push_str(&input[cursor..]);
    out
}

fn parse_role_value(val: Option<&Value>) -> u8 {
    match val {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0).min(2) as u8,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "user" | "1" => EXTENSION_ROLE_USER,
            "assistant" | "2" => EXTENSION_ROLE_ASSISTANT,
            _ => EXTENSION_ROLE_SYSTEM,
        },
        _ => EXTENSION_ROLE_SYSTEM,
    }
}

fn resolve_cfg_config_from_settings(
    settings_json: &Value,
    header_meta: Option<&Value>,
    character: Option<&Character>,
    is_group: bool,
) -> Option<CfgPromptConfig> {
    let cfg_ext = settings_json
        .pointer("/extension_settings/cfg")
        .and_then(Value::as_object)?;
    let char_key = character.map(|c| {
        c.avatar
            .strip_suffix(".png")
            .or_else(|| c.avatar.strip_suffix(".PNG"))
            .unwrap_or(&c.avatar)
    });
    let chara_cfg = char_key.and_then(|key| {
        cfg_ext
            .get("chara")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|item| {
                    item.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| n == key)
                })
            })
    });
    let global_cfg = cfg_ext.get("global").and_then(Value::as_object);

    let chat_scale = header_meta
        .and_then(|m| m.get("cfg_guidance_scale"))
        .and_then(Value::as_f64);
    let group_char_override = header_meta
        .and_then(|m| m.get("cfg_groupchat_individual_chars"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chara_scale = chara_cfg
        .and_then(|c| c.get("guidance_scale"))
        .and_then(Value::as_f64);
    let global_scale = global_cfg
        .and_then(|g| g.get("guidance_scale"))
        .and_then(Value::as_f64);

    // Scope priority matches `getGuidanceScale()`: chat(0) > chara(1) > global(2).
    let (active_scope, scale) = if let Some(s) = chat_scale
        && (s - 1.0).abs() > f64::EPSILON
        && !group_char_override
    {
        (0u8, s)
    } else if (!is_group || group_char_override)
        && let Some(s) = chara_scale
        && (s - 1.0).abs() > f64::EPSILON
    {
        (1u8, s)
    } else if let Some(s) = global_scale
        && (s - 1.0).abs() > f64::EPSILON
    {
        (2u8, s)
    } else {
        return None;
    };

    let combine_scopes: Vec<u8> = header_meta
        .and_then(|m| m.get("cfg_prompt_combine"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .map(|n| n as u8)
                .collect()
        })
        .unwrap_or_default();

    let separator = header_meta
        .and_then(|m| m.get("cfg_prompt_separator"))
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<String>(raw).ok())
        .unwrap_or_else(|| "\n".to_string());

    let insertion_depth = header_meta
        .and_then(|m| m.get("cfg_prompt_insertion_depth"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(1);

    let collect_cfg = |is_negative: bool| -> Option<String> {
        let mut parts = Vec::<String>::new();
        let meta_key = if is_negative {
            "cfg_negative_prompt"
        } else {
            "cfg_positive_prompt"
        };
        let ext_key = if is_negative {
            "negative_prompt"
        } else {
            "positive_prompt"
        };
        if (active_scope == 2 || combine_scopes.contains(&2))
            && let Some(s) = global_cfg
                .and_then(|g| g.get(ext_key))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            parts.push(s.to_string());
        }
        if (active_scope == 1 || combine_scopes.contains(&1))
            && let Some(s) = chara_cfg
                .and_then(|c| c.get(ext_key))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            parts.push(s.to_string());
        }
        if (active_scope == 0 || combine_scopes.contains(&0))
            && let Some(s) = header_meta
                .and_then(|m| m.get(meta_key))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        {
            parts.push(s.to_string());
        }
        (!parts.is_empty()).then(|| parts.join(&separator))
    };

    Some(CfgPromptConfig {
        guidance_scale: scale,
        positive_prompt: collect_cfg(false),
        negative_prompt: collect_cfg(true),
        insertion_depth,
        separator,
        combine_mode: if combine_scopes.is_empty() {
            CfgCombineMode::Replace
        } else {
            CfgCombineMode::Combine
        },
    })
}

fn collect_scoped_world_books(
    character: Option<&Character>,
    chat_metadata: Option<&Value>,
    persona_lorebook: &str,
    global_books: &[String],
    extra_books: &[String],
) -> Vec<(WorldBookScope, String)> {
    let mut scoped = Vec::new();
    let mut seen = HashSet::<String>::new();

    let mut push = |scope: WorldBookScope, raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            scoped.push((scope, trimmed.to_string()));
        }
    };

    if let Some(chat_world) = chat_metadata
        .and_then(|m| m.get("world_info"))
        .and_then(Value::as_str)
    {
        push(WorldBookScope::Chat, chat_world);
    }
    if !persona_lorebook.trim().is_empty() {
        push(WorldBookScope::Persona, persona_lorebook);
    }
    if let Some(ch) = character {
        push(WorldBookScope::Character, ch.data.extensions.world());
        if let Some(extra) = ch
            .data
            .extensions
            .get("extra_books")
            .and_then(Value::as_array)
        {
            for item in extra {
                if let Some(name) = item.as_str() {
                    push(WorldBookScope::Character, name);
                }
            }
        }
    }
    for name in extra_books {
        push(WorldBookScope::Global, name);
    }
    for name in global_books {
        push(WorldBookScope::Global, name);
    }

    scoped
}

async fn evaluate_optional_field(
    template_session: &crate::services::prompt_template_service::TemplateSession,
    raw: &str,
    source_label: &str,
    should_collapse_newlines: bool,
) -> Result<String, ApplicationError> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    let mut rendered = template_session
        .evaluate_segment(raw, source_label, None)
        .await?;
    if should_collapse_newlines {
        rendered = collapse_newlines(&rendered);
    }
    Ok(rendered.replace('\r', ""))
}

fn resolve_prompt_bias(
    dto: &CompileTextCompletionContextDto,
    raw_messages: &[Value],
    generation_type: TextCompletionGenerationType,
    user_prompt_bias: &str,
) -> (String, bool) {
    if matches!(
        generation_type,
        TextCompletionGenerationType::Impersonate | TextCompletionGenerationType::Continue
    ) {
        return (String::new(), false);
    }
    if let Some(ref explicit) = dto.prompt_bias
        && !explicit.is_empty()
    {
        return (explicit.clone(), dto.is_user_prompt_bias);
    }

    // Check most recent user/system/narrator message for `extra.bias` (matching `getBiasStrings`).
    for (idx, mes) in raw_messages.iter().enumerate().rev() {
        if generation_type == TextCompletionGenerationType::Swipe
            && idx == raw_messages.len().saturating_sub(1)
        {
            continue;
        }
        let is_user = mes.get("is_user").and_then(Value::as_bool).unwrap_or(false);
        let is_system = mes
            .get("is_system")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_narrator = mes
            .pointer("/extra/type")
            .and_then(Value::as_str)
            .is_some_and(|t| t == "narrator");
        if is_user || is_system || is_narrator {
            if let Some(bias) = mes
                .pointer("/extra/bias")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return (bias.to_string(), false);
            }
            break;
        }
    }

    if !user_prompt_bias.is_empty() {
        (user_prompt_bias.to_string(), true)
    } else {
        (String::new(), false)
    }
}

fn build_provenance_dto(
    assembled: &tt_domain::models::text_completion_prompt::AssembledTextCompletionPrompt,
    exact_prompt_tokens: usize,
    wi_pieces: Vec<ProvenancePieceDto>,
    world_info_trace: tt_contracts::observability::WorldInfoRetrievalTraceDto,
    template_trace: Option<tt_contracts::observability::TemplateExecutionTraceDto>,
) -> PromptProvenanceDto {
    let mut pieces = Vec::<ProvenancePieceDto>::new();
    let mut static_end = 0usize;
    let mut history_end = 0usize;

    for seg in &assembled.segments {
        let (segment, source_kind) = match seg.segment {
            TextCompletionSegmentKind::StaticStoryString => (
                ProvenanceSegmentKind::StaticPrefix,
                ProvenanceSourceKind::Preset,
            ),
            TextCompletionSegmentKind::StaticExamples => (
                ProvenanceSegmentKind::StaticPrefix,
                ProvenanceSourceKind::Character,
            ),
            TextCompletionSegmentKind::HistoryChat => {
                (ProvenanceSegmentKind::History, ProvenanceSourceKind::Chat)
            }
            TextCompletionSegmentKind::HistoryInjection => (
                ProvenanceSegmentKind::History,
                ProvenanceSourceKind::TemplateInject,
            ),
            TextCompletionSegmentKind::EphemeralTail => (
                ProvenanceSegmentKind::EphemeralTail,
                ProvenanceSourceKind::TemplateInject,
            ),
        };
        pieces.push(ProvenancePieceDto {
            segment,
            source_kind,
            identifier: seg.identifier.clone(),
            label: seg.label.clone(),
            tokens: seg.tokens,
            cache_pinned: seg.cache_pinned,
            message_index: seg.message_index,
        });
        match segment {
            ProvenanceSegmentKind::StaticPrefix => {
                static_end += 1;
                history_end += 1;
            }
            ProvenanceSegmentKind::History => {
                history_end += 1;
            }
            ProvenanceSegmentKind::EphemeralTail => {}
        }
    }
    pieces.extend(wi_pieces);

    PromptProvenanceDto {
        static_prefix_end_index: static_end,
        history_end_index: history_end,
        total_tokens: exact_prompt_tokens,
        static_prefix_tokens: assembled.story_string_tokens + assembled.examples_tokens,
        history_tokens: assembled.history_tokens,
        ephemeral_tail_tokens: assembled.ephemeral_tail_tokens,
        pieces,
        world_info_trace: Some(world_info_trace),
        template_trace,
    }
}

fn character_from_dto(dto: CharacterDto) -> Character {
    if let Some(ref raw_json) = dto.json_data
        && let Ok(val) = serde_json::from_str::<Value>(raw_json)
        && let Some(mut ch) = Character::from_card_value(&val)
    {
        if ch.avatar.is_empty() {
            ch.avatar = dto.avatar;
        }
        if ch.name.is_empty() {
            ch.name = if !ch.data.name.is_empty() {
                ch.data.name.clone()
            } else {
                dto.name
            };
        }
        if ch.description.is_empty() && !ch.data.description.is_empty() {
            ch.description = ch.data.description.clone();
        }
        if ch.personality.is_empty() && !ch.data.personality.is_empty() {
            ch.personality = ch.data.personality.clone();
        }
        if ch.scenario.is_empty() && !ch.data.scenario.is_empty() {
            ch.scenario = ch.data.scenario.clone();
        }
        if ch.first_mes.is_empty() && !ch.data.first_mes.is_empty() {
            ch.first_mes = ch.data.first_mes.clone();
        }
        if ch.mes_example.is_empty() && !ch.data.mes_example.is_empty() {
            ch.mes_example = ch.data.mes_example.clone();
        }
        if ch.creator_notes.is_empty() && !ch.data.creator_notes.is_empty() {
            ch.creator_notes = ch.data.creator_notes.clone();
        }
        if ch.tags.is_empty() && !ch.data.tags.is_empty() {
            ch.tags = ch.data.tags.clone();
        }
        return ch;
    }

    let mut extensions = CharacterExtensions::default();
    if let Some(Value::Object(map)) = dto.extensions {
        for (k, v) in map {
            extensions.insert(k, v);
        }
    }

    Character {
        name: dto.name.clone(),
        description: dto.description.clone(),
        personality: dto.personality.clone(),
        scenario: dto.scenario.clone(),
        first_mes: dto.first_mes.clone(),
        mes_example: dto.mes_example.clone(),
        avatar: dto.avatar,
        chat: dto.chat,
        creator: dto.creator.clone(),
        creator_notes: dto.creator_notes.clone(),
        character_version: dto.character_version.clone(),
        tags: dto.tags.clone(),
        create_date: dto.create_date,
        talkativeness: dto.talkativeness,
        fav: dto.fav,
        data: CharacterData {
            name: dto.name,
            description: dto.description,
            personality: dto.personality,
            scenario: dto.scenario,
            first_mes: dto.first_mes,
            mes_example: dto.mes_example,
            creator_notes: dto.creator_notes,
            system_prompt: dto.system_prompt,
            post_history_instructions: dto.post_history_instructions,
            tags: dto.tags,
            creator: dto.creator,
            character_version: dto.character_version,
            alternate_greetings: dto.alternate_greetings,
            group_only_greetings: Vec::new(),
            extensions,
            character_book: dto.character_book,
        },
        ..Default::default()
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::services::embedding_service::EmbeddingService;
    use tokio::sync::watch;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::context_compiler::ExtensionPromptDto;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::models::chat::{Chat, ChatMessage};
    use tt_domain::models::persona::Personas;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::secret::Secrets;
    use tt_domain::models::settings::revision::{SettingsRevisionTransition, UserSettingsRevision};
    use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};
    use tt_ports::avatar_images::ImageCrop;
    use tt_ports::byte_reader::ByteReader;
    use tt_ports::prompt_template::{
        PromptTemplateEvalOutput, PromptTemplateEvalRequest, PromptTemplateEvaluator,
        PromptTemplateHost,
    };
    use tt_ports::repositories::character_repository::{CharacterChat, CharacterCreateResult};
    use tt_ports::repositories::chat_repository::ChatBackupCatalogEntry;
    use tt_ports::repositories::chat_state_repository::{
        AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateRepository,
        OutputSideEffectRecord,
    };
    use tt_ports::repositories::chat_types::{
        CharacterChatIdentity, ChatMessageSearchHit, ChatMessageSearchQuery,
        ChatMessagesReadResult, ChatPayloadChunk, ChatPayloadCursor, ChatPayloadTail,
        ChatSearchResult, FindLastMessageQuery, LocatedChatMessage, PinnedCharacterChat,
        PinnedGroupChat,
    };
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::settings_repository::{
        PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult,
        StoredUserSettings,
    };
    use tt_ports::repositories::tokenizer_repository::{Estimated, TokenizerRepository};
    use tt_ports::repositories::vector_repository::{
        LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
        RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch,
        VectorRecord, VectorRepository, VectorScope,
    };
    use tt_ports::repositories::world_info_repository::{
        WorldBookReplaceMode, WorldEdge, WorldEntryFtsHit, WorldInfoRepository,
    };

    type MockChatStore = HashMap<(String, String), (Option<String>, Vec<String>)>;
    type MockTokenCounter = Arc<dyn Fn(&str) -> usize + Send + Sync>;
    type MockTokenResultCounter =
        Arc<dyn Fn(&str) -> Result<Estimated<usize>, DomainError> + Send + Sync>;

    #[derive(Default)]
    struct MockBackend {
        settings: Mutex<Option<String>>,
        characters: Mutex<HashMap<String, Character>>,
        groups: Mutex<Vec<Group>>,
        world_entries: Mutex<HashMap<String, Vec<WorldEntry>>>,
        chats: Mutex<MockChatStore>,
        committed_states: Mutex<Vec<ChatStateVersion>>,
        commit_calls: Mutex<usize>,
        global_update_calls: Mutex<usize>,
        character_write_calls: Mutex<usize>,
        custom_token_counter: Mutex<Option<MockTokenCounter>>,
        custom_token_result_counter: Mutex<Option<MockTokenResultCounter>>,
    }

    impl MockBackend {
        fn set_settings(&self, value: Value) {
            *self.settings.lock().unwrap() = Some(value.to_string());
        }

        fn set_token_counter(&self, f: impl Fn(&str) -> usize + Send + Sync + 'static) {
            *self.custom_token_counter.lock().unwrap() = Some(Arc::new(f));
        }

        fn set_token_result_counter(
            &self,
            f: impl Fn(&str) -> Result<Estimated<usize>, DomainError> + Send + Sync + 'static,
        ) {
            *self.custom_token_result_counter.lock().unwrap() = Some(Arc::new(f));
        }

        fn commit_call_count(&self) -> usize {
            *self.commit_calls.lock().unwrap()
        }

        fn global_update_call_count(&self) -> usize {
            *self.global_update_calls.lock().unwrap()
        }

        fn character_write_call_count(&self) -> usize {
            *self.character_write_calls.lock().unwrap()
        }

        fn add_character(&self, stem: &str, ch: Character) {
            self.characters.lock().unwrap().insert(stem.to_string(), ch);
        }

        fn add_group(&self, group: Group) {
            self.groups.lock().unwrap().push(group);
        }

        fn add_world_book(&self, book: &str, entries: Vec<WorldEntry>) {
            self.world_entries
                .lock()
                .unwrap()
                .insert(book.to_string(), entries);
        }

        fn add_chat(&self, character_id: &str, file_name: &str, header: Value, lines: Vec<Value>) {
            let line_strings = lines.into_iter().map(|v| v.to_string()).collect();
            self.chats.lock().unwrap().insert(
                (character_id.to_string(), file_name.to_string()),
                (Some(header.to_string()), line_strings),
            );
        }
    }

    struct PassThroughEvaluator;
    #[async_trait]
    impl PromptTemplateEvaluator for PassThroughEvaluator {
        fn has_template_syntax(&self, _: &str) -> bool {
            false
        }
        async fn evaluate(
            &self,
            request: PromptTemplateEvalRequest,
            _host: Arc<dyn PromptTemplateHost>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<PromptTemplateEvalOutput, DomainError> {
            Ok(PromptTemplateEvalOutput {
                rendered: request.template,
                injects: Vec::new(),
                duration_ms: 0,
            })
        }
    }

    /// Test evaluator that triggers global, character, and chat variable mutations when
    /// `<%mutate_vars%>` appears in a template segment.
    struct VarMutatingEvaluator;
    #[async_trait]
    impl PromptTemplateEvaluator for VarMutatingEvaluator {
        fn has_template_syntax(&self, text: &str) -> bool {
            text.contains("<%mutate_vars%>")
        }
        async fn evaluate(
            &self,
            request: PromptTemplateEvalRequest,
            host: Arc<dyn PromptTemplateHost>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<PromptTemplateEvalOutput, DomainError> {
            if request.template.contains("<%mutate_vars%>") {
                host.set_var(
                    Some("global"),
                    "g_key",
                    json!("g_val"),
                    Some(&request.source_label),
                )?;
                host.set_var(
                    Some("character"),
                    "c_key",
                    json!("c_val"),
                    Some(&request.source_label),
                )?;
                host.set_var(
                    Some("chat"),
                    "l_key",
                    json!("l_val"),
                    Some(&request.source_label),
                )?;
            }
            Ok(PromptTemplateEvalOutput {
                rendered: request.template.replace("<%mutate_vars%>", ""),
                injects: Vec::new(),
                duration_ms: 0,
            })
        }
    }

    #[async_trait]
    impl TokenizerRepository for MockBackend {
        async fn ensure_model_ready(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        fn encode(&self, _: &str, text: &str) -> Result<Vec<u32>, DomainError> {
            let n = self.estimate_text("", text)?.value;
            Ok((0..n as u32).collect())
        }
        fn decode(&self, _: &str, _: &[u32]) -> Result<String, DomainError> {
            Ok(String::new())
        }
        fn estimate_messages(
            &self,
            _: &str,
            _: &[&[Value]],
        ) -> Result<Estimated<Vec<usize>>, DomainError> {
            Ok(Estimated {
                value: vec![],
                fallback: false,
            })
        }
        fn estimate_text(&self, _: &str, text: &str) -> Result<Estimated<usize>, DomainError> {
            if let Some(counter) = self.custom_token_result_counter.lock().unwrap().as_ref() {
                return counter(text);
            }
            if let Some(counter) = self.custom_token_counter.lock().unwrap().as_ref() {
                return Ok(Estimated {
                    value: counter(text),
                    fallback: false,
                });
            }
            let count = if text.is_empty() {
                0
            } else {
                text.split_whitespace().count().max(1)
            };
            Ok(Estimated {
                value: count,
                fallback: false,
            })
        }
        fn estimate_text_prefixes(
            &self,
            _: &str,
            _: &str,
            _: &[String],
            _: Option<usize>,
        ) -> Result<Estimated<Vec<usize>>, DomainError> {
            Ok(Estimated {
                value: vec![],
                fallback: false,
            })
        }
    }

    #[async_trait]
    impl ChatStateRepository for MockBackend {
        async fn get_state(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<ChatStateVersion>, DomainError> {
            Ok(None)
        }
        async fn list_states(&self, _: &str) -> Result<Vec<ChatStateVersion>, DomainError> {
            Ok(self.committed_states.lock().unwrap().clone())
        }
        async fn commit_state_and_globals(
            &self,
            version: Option<ChatStateVersion>,
            _binding: Option<ChatStateBinding>,
            global_update: Option<GlobalVariablesUpdate>,
        ) -> Result<ChatStateCommitOutcome, DomainError> {
            *self.commit_calls.lock().unwrap() += 1;
            let global_variables = if global_update.is_some() {
                *self.global_update_calls.lock().unwrap() += 1;
                Some(Map::new())
            } else {
                None
            };
            if let Some(ref v) = version {
                self.committed_states.lock().unwrap().push(v.clone());
            }
            Ok(ChatStateCommitOutcome {
                state: version,
                global_variables,
                settings_revision_transition: None,
            })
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
            _: Option<&BTreeSet<String>>,
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn prune_unreachable_states(
            &self,
            _: &str,
            _: &BTreeSet<String>,
        ) -> Result<Vec<String>, DomainError> {
            Ok(vec![])
        }
        async fn prune_unreachable_states_for_chat(
            &self,
            _: &AgentChatRef,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            Ok(vec![])
        }
        async fn delete_workspace_states(&self, _: &str) -> Result<usize, DomainError> {
            Ok(0)
        }
    }

    #[async_trait]
    impl WorldInfoRepository for MockBackend {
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
            Ok(())
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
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
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            Ok(vec![])
        }
        async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
            Ok(None)
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            Ok(vec![])
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            Ok(vec![])
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            Ok(vec![])
        }
        async fn delete_world_info(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(self.world_entries.lock().unwrap().keys().cloned().collect())
        }
        async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
            Ok(self
                .world_entries
                .lock()
                .unwrap()
                .get(book_name)
                .cloned()
                .unwrap_or_default())
        }
        async fn list_entries_for_books(
            &self,
            books: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            let guard = self.world_entries.lock().unwrap();
            let mut out = Vec::new();
            for book in books {
                if let Some(entries) = guard.get(book) {
                    out.extend(entries.iter().cloned());
                }
            }
            Ok(out)
        }
        async fn get_entry(
            &self,
            book_name: &str,
            uid: i64,
        ) -> Result<Option<WorldEntry>, DomainError> {
            Ok(self
                .world_entries
                .lock()
                .unwrap()
                .get(book_name)
                .and_then(|list| list.iter().find(|e| e.uid == uid).cloned()))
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
            _: &str,
            entries: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            Ok(entries)
        }
        async fn replace_book_entries(
            &self,
            _: &str,
            entries: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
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
        async fn replace_book_edges(
            &self,
            _: &str,
            _: Vec<WorldEdge>,
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn list_book_edges(&self, _: &str) -> Result<Vec<WorldEdge>, DomainError> {
            Ok(vec![])
        }
        async fn list_edges_for_entries(
            &self,
            _: &[(String, i64)],
            _: &[String],
            _: usize,
        ) -> Result<Vec<WorldEdge>, DomainError> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl VectorRepository for MockBackend {
        async fn list_hashes(&self, _: &VectorScope) -> Result<Vec<i64>, DomainError> {
            Ok(vec![])
        }
        async fn upsert(&self, _: &VectorScope, _: Vec<VectorRecord>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_hashes(&self, _: &VectorScope, _: &[i64]) -> Result<(), DomainError> {
            Ok(())
        }
        async fn query(
            &self,
            _: &VectorScope,
            _: Vec<f32>,
            _: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            Ok(vec![])
        }
        async fn purge_collection(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[async_trait]
    impl RemoteEmbeddingRepository for MockBackend {
        async fn embed(
            &self,
            _: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            unimplemented!()
        }
        async fn list_models(&self, _: RemoteEmbeddingCatalog) -> Result<Vec<Value>, DomainError> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for MockBackend {
        async fn embed(&self, _: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl SecretRepository for MockBackend {
        async fn save(&self, _: &Secrets) -> Result<(), DomainError> {
            Ok(())
        }
        async fn load(&self) -> Result<Secrets, DomainError> {
            unimplemented!()
        }
        async fn write_secret(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
            Ok(String::new())
        }
        async fn read_secret(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Option<String>, DomainError> {
            Ok(None)
        }
        async fn delete_secret(&self, _: &str, _: Option<&str>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rotate_secret(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rename_secret(&self, _: &str, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[async_trait]
    impl CharacterRepository for MockBackend {
        async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
            self.characters
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .ok_or_else(|| DomainError::NotFound(name.to_string()))
        }
        async fn find_all(&self, _: bool) -> Result<Vec<Character>, DomainError> {
            Ok(self.characters.lock().unwrap().values().cloned().collect())
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            Ok(self
                .characters
                .lock()
                .unwrap()
                .values()
                .map(|c| c.avatar.clone())
                .collect())
        }
        async fn delete(&self, _: &str, _: bool) -> Result<(), DomainError> {
            Ok(())
        }
        async fn write_character_card_json(
            &self,
            stem: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<Character, DomainError> {
            *self.character_write_calls.lock().unwrap() += 1;
            Ok(self
                .characters
                .lock()
                .unwrap()
                .get(stem)
                .cloned()
                .unwrap_or_default())
        }
        async fn rename(&self, _: &str, _: &str) -> Result<Character, DomainError> {
            unimplemented!()
        }
        async fn duplicate(&self, _: &str) -> Result<Character, DomainError> {
            unimplemented!()
        }
        async fn import_character(
            &self,
            _: &Path,
            _: Option<String>,
        ) -> Result<Character, DomainError> {
            unimplemented!()
        }
        async fn replace_character(
            &self,
            _: &Path,
            _: &str,
            _: &str,
        ) -> Result<Character, DomainError> {
            unimplemented!()
        }
        async fn read_character_card_json(&self, _: &str) -> Result<String, DomainError> {
            Ok("{}".to_string())
        }
        async fn export_character_png_bytes(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<u8>, DomainError> {
            Ok(vec![])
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
            Ok(vec![])
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[async_trait]
    impl GroupRepository for MockBackend {
        async fn get_all_groups(&self) -> Result<Vec<Group>, DomainError> {
            Ok(self.groups.lock().unwrap().clone())
        }
        async fn get_group(&self, id: &str) -> Result<Option<Group>, DomainError> {
            Ok(self
                .groups
                .lock()
                .unwrap()
                .iter()
                .find(|g| g.id == id)
                .cloned())
        }
        async fn create_group(&self, g: &Group) -> Result<Group, DomainError> {
            Ok(g.clone())
        }
        async fn update_group(&self, g: &Group) -> Result<Group, DomainError> {
            Ok(g.clone())
        }
        async fn delete_group(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[async_trait]
    impl ChatRepository for MockBackend {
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
            Ok(vec![])
        }
        async fn list_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(vec![])
        }
        async fn list_recent_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
            _: usize,
            _: &[PinnedCharacterChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(vec![])
        }
        async fn backup_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn backup_chat_automatic(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(vec![])
        }
        async fn list_chat_backup_catalog(
            &self,
        ) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
            Ok(vec![])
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
            Ok(vec![])
        }
        async fn delete_chat_backup(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn get_chat_payload(&self, _: &str, _: &str) -> Result<Vec<Value>, DomainError> {
            Ok(vec![])
        }
        async fn get_chat_payload_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
            Ok(vec![])
        }
        async fn get_chat_payload_tail_lines(
            &self,
            character_id: &str,
            file_name: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            let guard = self.chats.lock().unwrap();
            let Some((header, lines)) =
                guard.get(&(character_id.to_string(), file_name.to_string()))
            else {
                return Err(DomainError::NotFound(format!("{character_id}/{file_name}")));
            };
            Ok(ChatPayloadTail {
                header: header.clone().unwrap_or_default(),
                lines: lines.clone(),
                cursor: ChatPayloadCursor {
                    offset: 0,
                    size: 0,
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
            Ok(vec![])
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
            Ok(vec![])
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
            Ok(())
        }
        async fn update_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rename_character_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn list_character_chat_store_keys(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            Ok(vec![])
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
            Ok(vec![])
        }
    }

    #[async_trait]
    impl GroupChatRepository for MockBackend {
        async fn list_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(vec![])
        }
        async fn list_recent_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
            _: usize,
            _: &[PinnedGroupChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(vec![])
        }
        async fn search_group_chats(
            &self,
            _: &str,
            _: Option<&[String]>,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            Ok(vec![])
        }
        async fn get_group_chat_payload_tail_lines(
            &self,
            chat_id: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            Err(DomainError::NotFound(chat_id.to_string()))
        }
        async fn get_group_chat_payload_before_lines(
            &self,
            _: &str,
            _: ChatPayloadCursor,
            _: usize,
        ) -> Result<ChatPayloadChunk, DomainError> {
            unimplemented!()
        }
        async fn backup_group_chat_automatic(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_group_chat_payload(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rename_group_chat_payload(&self, _: &str, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn import_group_chat_payload(&self, _: &Path) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn restore_group_chat_backup(&self, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_summary(
            &self,
            _: &str,
            _: bool,
        ) -> Result<ChatSearchResult, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_metadata(
            &self,
            _: &str,
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
            unimplemented!()
        }
        async fn set_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn update_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn rename_group_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn list_group_chat_store_keys(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            Ok(vec![])
        }
        async fn find_last_group_chat_message(
            &self,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            Ok(None)
        }
        async fn read_group_chat_messages(
            &self,
            _: &str,
            _: &[usize],
        ) -> Result<ChatMessagesReadResult, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_raw_message(
            &self,
            _: &str,
            _: usize,
        ) -> Result<Option<Value>, DomainError> {
            Ok(None)
        }
        async fn search_group_chat_messages(
            &self,
            _: &str,
            _: ChatMessageSearchQuery,
        ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
            Ok(vec![])
        }
    }

    #[async_trait]
    impl PresetRepository for MockBackend {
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
    impl SettingsRepository for MockBackend {
        async fn save_tauritavern_settings(
            &self,
            _: &TauriTavernSettings,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
            Ok(TauriTavernSettings::default())
        }
        async fn reset_tauritavern_settings(
            &self,
            _: ChatBackupSettings,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn save_user_settings(&self, _: JsonDocument) -> Result<Personas, DomainError> {
            Ok(Personas::new())
        }
        async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
            let guard = self.settings.lock().unwrap();
            let raw = guard.as_deref().unwrap_or("{}");
            let doc = JsonDocument::parse(raw.as_bytes())
                .map_err(|e| DomainError::InvalidData(e.to_string()))?;
            Ok(StoredUserSettings {
                settings: doc,
                revision: UserSettingsRevision {
                    hash_algorithm: "sha256".to_string(),
                    settings_hash: "test-hash".to_string(),
                },
                section_hashes: Default::default(),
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
            Ok(())
        }
        async fn create_snapshot(&self, _: JsonDocument) -> Result<String, DomainError> {
            Ok(String::new())
        }
        async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
            Ok(vec![])
        }
        async fn load_snapshot(&self, _: &str) -> Result<JsonDocument, DomainError> {
            unimplemented!()
        }
        async fn get_sillytavern_settings_signature(
            &self,
        ) -> Result<SettingsAggregateSignature, DomainError> {
            unimplemented!()
        }
        async fn get_themes(&self) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(vec![])
        }
        async fn get_moving_ui_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(vec![])
        }
        async fn get_quick_reply_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(vec![])
        }
        async fn get_instruct_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(vec![])
        }
        async fn get_context_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(vec![])
        }
        async fn get_sysprompt_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(vec![])
        }
        async fn get_reasoning_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(vec![])
        }
        async fn get_koboldai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            Ok((vec![], vec![]))
        }
        async fn get_novelai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            Ok((vec![], vec![]))
        }
        async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            Ok((vec![], vec![]))
        }
        async fn get_textgen_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            Ok((vec![], vec![]))
        }
        async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
            Ok(PresetsSettingsSnapshot::default())
        }
        async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(vec![])
        }
        async fn update_global_worldbooks(
            &self,
            books: Vec<String>,
        ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
            let rev = UserSettingsRevision {
                hash_algorithm: "sha256".to_string(),
                settings_hash: "test-hash".to_string(),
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

    fn build_compiler(backend: Arc<MockBackend>) -> TextCompletionCompiler {
        build_compiler_with_evaluator(backend, Arc::new(PassThroughEvaluator))
    }

    fn build_compiler_with_evaluator(
        backend: Arc<MockBackend>,
        evaluator: Arc<dyn PromptTemplateEvaluator>,
    ) -> TextCompletionCompiler {
        let tokenization_service = Arc::new(TokenizationService::new(backend.clone()));
        let ios_policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .expect("ignored ios policy");
        let embedding_service = Arc::new(EmbeddingService::new(
            backend.clone(),
            backend.clone(),
            backend.clone(),
            ios_policy,
        ));
        let world_info_engine = Arc::new(WorldInfoEngineService::new(
            backend.clone(),
            backend.clone(),
            embedding_service,
            tokenization_service.clone(),
        ));
        let chat_state_service = Arc::new(ChatStateService::new(backend.clone(), backend.clone()));
        let prompt_template_service = Arc::new(
            PromptTemplateService::new(
                evaluator,
                chat_state_service.clone(),
                backend.clone(),
                backend.clone(),
                backend.clone(),
                backend.clone(),
            )
            .with_context_repositories(backend.clone(), backend.clone()),
        );
        let regex_service = Arc::new(RegexService::new(
            backend.clone(),
            backend.clone(),
            backend.clone(),
        ));

        TextCompletionCompiler::new(
            world_info_engine,
            chat_state_service,
            prompt_template_service,
            regex_service,
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            tokenization_service,
        )
        .with_group_repository(backend)
    }

    #[tokio::test]
    async fn compiles_story_string_instruct_worldinfo_macros_and_commits_state() {
        let backend = Arc::new(MockBackend::default());
        backend.set_settings(json!({
            "max_context": 4096,
            "amount_gen": 256,
            "power_user": {
                "token_padding": 0,
                "prefer_character_prompt": true,
                "context": {
                    "story_string": "{{#if system}}{{system}}\n{{/if}}{{#if wiBefore}}[LoreBefore]\n{{wiBefore}}\n{{/if}}{{#if description}}{{description}}\n{{/if}}{{#if wiAfter}}[LoreAfter]\n{{wiAfter}}\n{{/if}}Outlet={{outlet::city}}",
                    "chat_start": "",
                    "example_separator": "***",
                    "use_stop_strings": true,
                    "names_as_stop_strings": true
                },
                "instruct": {
                    "enabled": true,
                    "story_string_prefix": "<|sys|>",
                    "story_string_suffix": "<|end|>\n",
                    "input_sequence": "<|user|>",
                    "input_suffix": "<|end|>\n",
                    "output_sequence": "<|assistant|>",
                    "output_suffix": "<|end|>\n",
                    "system_sequence": "<|narrator|>",
                    "system_suffix": "<|end|>\n",
                    "wrap": true,
                    "macro": true,
                    "names_behavior": "none",
                    "sequences_as_stop_strings": true
                },
                "sysprompt": {
                    "enabled": true,
                    "content": "Default sys for {{char}} and {{user}}."
                }
            }
        }));

        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "{{char}} guards the gate for {{user}}.".to_string(),
            ..Default::default()
        };
        alice.data.system_prompt = "Roleplay as {{char}}. {{original}}".to_string();
        alice.data.extensions.insert("world", json!("FantasyLore"));
        backend.add_character("Alice", alice);

        let mut wi_before = WorldEntry::new_default("FantasyLore", 1, 1_700_000_000);
        wi_before.comment = "Dragon Lore".to_string();
        wi_before.content = "Dragons guard the northern spire.".to_string();
        wi_before.keys = vec!["dragon".to_string()];
        wi_before.position = WI_POS_BEFORE;
        wi_before.sticky = Some(2);

        let mut wi_depth = WorldEntry::new_default("FantasyLore", 2, 1_700_000_000);
        wi_depth.comment = "Depth Hint".to_string();
        wi_depth.content = "Keep tone mysterious.".to_string();
        wi_depth.constant = true;
        wi_depth.position = WI_POS_AT_DEPTH;
        wi_depth.depth = 1;
        wi_depth.role = 0;

        let mut wi_outlet = WorldEntry::new_default("FantasyLore", 3, 1_700_000_000);
        wi_outlet.comment = "City Outlet".to_string();
        wi_outlet.content = "Avalon".to_string();
        wi_outlet.constant = true;
        wi_outlet.position = WI_POS_OUTLET;
        wi_outlet.outlet_name = "city".to_string();

        backend.add_world_book("FantasyLore", vec![wi_before, wi_depth, wi_outlet]);

        backend.add_chat(
            "Alice",
            "chat1.jsonl",
            json!({ "chat_metadata": { "integrity": "chat-integrity-1" } }),
            vec![
                json!({ "name": "Alice", "is_user": false, "is_system": false, "mes": "Greetings {{user}}!" }),
                json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "Tell me about the dragon." }),
            ],
        );

        let compiler = build_compiler(backend.clone());
        let result = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "chat1.jsonl".to_string(),
                }),
                stable_chat_id: Some("chat-integrity-1".to_string()),
                user_name: Some("Bob".to_string()),
                ..Default::default()
            })
            .await
            .expect("compilation succeeds");

        assert!(
            result
                .prompt
                .contains("<|sys|>\nRoleplay as Alice. Default sys for Alice and Bob.")
        );
        assert!(
            result
                .prompt
                .contains("[LoreBefore]\nDragons guard the northern spire.")
        );
        assert!(result.prompt.contains("Alice guards the gate for Bob."));
        assert!(result.prompt.contains("Outlet=Avalon<|end|>\n"));
        assert!(
            result
                .prompt
                .contains("<|narrator|>\nKeep tone mysterious.<|end|>\n")
        );
        assert!(
            result
                .prompt
                .contains("<|user|>\nTell me about the dragon.<|end|>")
        );
        assert!(result.prompt.ends_with("\n<|assistant|>\n"));
        assert!(result.stop_strings.contains(&"\n<|user|>".to_string()));
        assert!(result.stop_strings.contains(&"\nBob:".to_string()));
        assert_eq!(result.history_message_count, 2);
        assert!(result.prompt_tokens > 0);
        assert_eq!(result.world_info_activation.len(), 3);
        // Sticky WorldInfo entry updated `timed_world_info`, triggering state commit!
        assert!(result.state_changed);
        assert!(result.effective_state_id.is_some());
        assert!(!result.committed_scopes.is_empty());
        assert_eq!(backend.committed_states.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn compiles_empty_and_inline_chat_with_cfg_without_mutating_state() {
        let backend = Arc::new(MockBackend::default());
        let compiler = build_compiler(backend.clone());

        let result = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: None,
                inline_messages: Some(vec![]),
                user_name: Some("Hero".to_string()),
                active_character_name: Some("Guide".to_string()),
                story_string_config: Some(StoryStringConfig {
                    story_string: "Guide for {{user}} and {{char}}.\n".to_string(),
                    chat_start: "***".to_string(),
                    always_force_name2: true,
                    ..Default::default()
                }),
                instruct_config: Some(InstructModeConfig {
                    enabled: false,
                    ..Default::default()
                }),
                cfg_config: Some(CfgPromptConfig {
                    guidance_scale: 1.75,
                    positive_prompt: Some("sharp imagery".to_string()),
                    negative_prompt: Some("repetitive filler".to_string()),
                    insertion_depth: 0,
                    separator: "\n".to_string(),
                    combine_mode: CfgCombineMode::Replace,
                }),
                max_context: Some(2048),
                max_response: Some(256),
                token_padding: Some(0),
                include_world_info: false,
                extension_prompts: vec![ExtensionPromptDto {
                    identifier: "note".to_string(),
                    value: "Stay concise.".to_string(),
                    position: EXTENSION_PROMPT_IN_CHAT,
                    depth: 0,
                    role: EXTENSION_ROLE_SYSTEM,
                    scan: false,
                }],
                ..Default::default()
            })
            .await
            .expect("empty inline compilation succeeds");

        assert!(result.prompt.contains("Guide for Hero and Guide."));
        assert!(result.prompt.contains("Stay concise."));
        assert!(result.prompt.contains("Guide: sharp imagery"));
        assert!(
            result
                .negative_prompt
                .as_deref()
                .unwrap()
                .contains("Guide: repetitive filler")
        );
        assert_eq!(
            result.positive_prompt.as_deref(),
            Some(result.prompt.as_str())
        );
        assert_eq!(result.cfg_guidance_scale, Some(1.75));
        assert_eq!(result.history_message_count, 0);
        assert!(!result.state_changed);
        assert!(backend.committed_states.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn compiles_group_chat_append_mode_with_member_cards_and_stop_strings() {
        let backend = Arc::new(MockBackend::default());
        backend.add_character(
            "Alice",
            Character {
                name: "Alice".to_string(),
                avatar: "Alice.png".to_string(),
                description: "{{char}} wields frost magic.".to_string(),
                ..Default::default()
            },
        );
        backend.add_character(
            "Carol",
            Character {
                name: "Carol".to_string(),
                avatar: "Carol.png".to_string(),
                description: "{{char}} carries a lantern.".to_string(),
                ..Default::default()
            },
        );
        backend.add_group(Group {
            id: "grp-1".to_string(),
            name: "Party".to_string(),
            members: vec!["Alice.png".to_string(), "Carol.png".to_string()],
            avatar_url: None,
            allow_self_responses: false,
            activation_strategy: 0,
            generation_mode: GROUP_GEN_MODE_APPEND,
            disabled_members: vec![],
            chat_metadata: HashMap::new(),
            fav: false,
            chat_id: "grp-chat-1".to_string(),
            chats: vec!["grp-chat-1".to_string()],
            auto_mode_delay: 5,
            generation_mode_join_prefix: "[<FIELDNAME> of {{char}}]\n".to_string(),
            generation_mode_join_suffix: String::new(),
            hide_muted_sprites: false,
            past_metadata: HashMap::new(),
            date_added: None,
            create_date: None,
            chat_size: None,
            date_last_chat: None,
            additional: HashMap::new(),
        });

        let compiler = build_compiler(backend);
        let result = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                group_id: Some("grp-1".to_string()),
                active_character_name: Some("Alice".to_string()),
                user_name: Some("Bob".to_string()),
                inline_messages: Some(vec![
                    json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "Move out!" }),
                ]),
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if description}}{{description}}\n{{/if}}".to_string(),
                    chat_start: "***".to_string(),
                    always_force_name2: true,
                    names_as_stop_strings: true,
                    ..Default::default()
                }),
                include_world_info: false,
                token_padding: Some(0),
                ..Default::default()
            })
            .await
            .expect("group append compilation succeeds");

        assert!(
            result
                .prompt
                .contains("[Description of Alice]\nAlice wields frost magic.")
        );
        assert!(
            result
                .prompt
                .contains("[Description of Carol]\nCarol carries a lantern.")
        );
        assert!(result.prompt.ends_with("Bob: Move out!\nAlice:"));
        assert!(result.stop_strings.contains(&"\nCarol:".to_string()));
        assert!(result.stop_strings.contains(&"\nBob:".to_string()));
    }

    #[tokio::test]
    async fn read_only_preview_preserves_state_and_resolves_settings_cfg_and_wi_an_em() {
        let backend = Arc::new(MockBackend::default());
        backend.set_settings(json!({
            "max_context": 4096,
            "amount_gen": 256,
            "power_user": {
                "token_padding": 0,
                "context": {
                    "story_string": "{{#if description}}{{description}}\n{{/if}}",
                    "chat_start": "***",
                    "example_separator": "---"
                },
                "sysprompt": { "enabled": false }
            },
            "extension_settings": {
                "cfg": {
                    "global": {
                        "guidance_scale": 1.4,
                        "positive_prompt": "global pos",
                        "negative_prompt": "global neg"
                    }
                }
            }
        }));

        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "Adventurer".to_string(),
            ..Default::default()
        };
        alice.data.extensions.insert("world", json!("ExtraBook"));
        backend.add_character("Alice", alice);

        let mut wi_em = WorldEntry::new_default("ExtraBook", 10, 1_700_000_000);
        wi_em.constant = true;
        wi_em.position = WI_POS_EM_TOP;
        wi_em.content = "<START>\nBob: Ready?\nAlice: Always.".to_string();

        let mut wi_an_top = WorldEntry::new_default("ExtraBook", 11, 1_700_000_000);
        wi_an_top.keys = vec!["tavern".to_string()];
        wi_an_top.sticky = Some(3);
        wi_an_top.position = WI_POS_AN_TOP;
        wi_an_top.content = "[AN Top Lore]".to_string();

        backend.add_world_book("ExtraBook", vec![wi_em, wi_an_top]);
        backend.add_chat(
            "Alice",
            "preview.jsonl",
            json!({
                "chat_metadata": {
                    "integrity": "preview-integrity-1",
                    "cfg_guidance_scale": 1.6,
                    "cfg_positive_prompt": "chat pos",
                    "cfg_negative_prompt": "chat neg",
                    "cfg_prompt_combine": [0, 2],
                    "cfg_prompt_insertion_depth": 1
                }
            }),
            vec![
                json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "Enter the tavern." }),
            ],
        );

        let compiler = build_compiler(backend.clone());
        let result = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "preview.jsonl".to_string(),
                }),
                stable_chat_id: Some("preview-integrity-1".to_string()),
                user_name: Some("Bob".to_string()),
                read_only_preview: true,
                extension_prompts: vec![ExtensionPromptDto {
                    identifier: NOTE_MODULE_NAME.to_string(),
                    value: "[Main AN]".to_string(),
                    position: EXTENSION_PROMPT_IN_CHAT,
                    depth: 1,
                    role: EXTENSION_ROLE_SYSTEM,
                    scan: false,
                }],
                ..Default::default()
            })
            .await
            .expect("preview compilation succeeds");

        assert!(result.prompt.contains("---\nBob: Ready?\nAlice: Always.\n"));
        assert!(result.prompt.contains("[AN Top Lore]\n[Main AN]"));
        assert!(result.prompt.contains("global pos\nchat pos"));
        assert!(
            result
                .negative_prompt
                .as_deref()
                .unwrap()
                .contains("global neg\nchat neg")
        );
        assert_eq!(result.cfg_guidance_scale, Some(1.6));
        assert!(!result.state_changed);
        assert!(result.committed_scopes.is_empty());
        assert!(backend.committed_states.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn tier2_forced_world_info_refs_merge_books_and_respect_disabled() {
        use tt_contracts::context_compiler::ForcedWorldInfoEntryDto;

        let backend = Arc::new(MockBackend::default());
        let mut forced_enabled = WorldEntry::new_default("ForcedBook", 7, 1_700_000_000);
        forced_enabled.keys = vec!["unmatched_trigger_xyz".to_string()];
        forced_enabled.position = WI_POS_BEFORE;
        forced_enabled.content = "[FORCED_TC_LORE]".to_string();

        let mut forced_disabled = WorldEntry::new_default("ForcedBook", 8, 1_700_000_000);
        forced_disabled.disabled = true;
        forced_disabled.keys = vec!["unmatched_trigger_xyz".to_string()];
        forced_disabled.position = WI_POS_BEFORE;
        forced_disabled.content = "[DISABLED_TC_LORE]".to_string();

        backend.add_world_book("ForcedBook", vec![forced_enabled, forced_disabled]);

        let compiler = build_compiler(backend);
        let result = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                user_name: Some("Bob".to_string()),
                active_character_name: Some("Alice".to_string()),
                inline_messages: Some(vec![
                    json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "Hello!" }),
                ]),
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if wiBefore}}{{wiBefore}}\n{{/if}}".to_string(),
                    chat_start: "***".to_string(),
                    ..Default::default()
                }),
                forced_world_info_refs: vec![
                    ForcedWorldInfoEntryDto {
                        world: "ForcedBook".to_string(),
                        uid: "7".to_string(),
                    },
                    ForcedWorldInfoEntryDto {
                        world: "ForcedBook".to_string(),
                        uid: "8".to_string(),
                    },
                ],
                include_world_info: true,
                token_padding: Some(0),
                ..Default::default()
            })
            .await
            .expect("compile with forced_world_info_refs succeeds");

        assert!(
            result.prompt.contains("[FORCED_TC_LORE]"),
            "expected forced enabled entry in Tier 2 prompt: {}",
            result.prompt
        );
        assert!(
            !result.prompt.contains("[DISABLED_TC_LORE]"),
            "disabled forced entry must not activate in Tier 2 prompt: {}",
            result.prompt
        );
        assert_eq!(result.world_info_activation.len(), 1);
        assert_eq!(result.world_info_activation[0]["uid"], json!(7));
    }

    #[tokio::test]
    async fn tier2_world_info_min_activations_expands_scan_depth_from_persisted_settings() {
        let backend = Arc::new(MockBackend::default());
        backend.set_settings(json!({
            "world_info_settings": {
                "world_info_depth": 1,
                "world_info_min_activations": 2,
                "world_info_min_activations_depth_max": 10
            }
        }));

        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            ..Default::default()
        };
        alice
            .data
            .extensions
            .insert("world", json!("DeepHistoryBook"));
        backend.add_character("Alice", alice);

        let mut relic_entry = WorldEntry::new_default("DeepHistoryBook", 1, 1_700_000_000);
        relic_entry.keys = vec!["ancient_relic".to_string()];
        relic_entry.position = WI_POS_BEFORE;
        relic_entry.content = "[RELIC_LORE]".to_string();

        let mut temple_entry = WorldEntry::new_default("DeepHistoryBook", 2, 1_700_000_000);
        temple_entry.keys = vec!["hidden_temple".to_string()];
        temple_entry.position = WI_POS_BEFORE;
        temple_entry.content = "[TEMPLE_LORE]".to_string();

        backend.add_world_book("DeepHistoryBook", vec![relic_entry, temple_entry]);

        let messages = vec![
            json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "Long ago we found the ancient_relic." }),
            json!({ "name": "Alice", "is_user": false, "is_system": false, "mes": "It came from the hidden_temple." }),
            json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "Filler turn 1." }),
            json!({ "name": "Alice", "is_user": false, "is_system": false, "mes": "Filler turn 2." }),
            json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "Filler turn 3." }),
            json!({ "name": "Alice", "is_user": false, "is_system": false, "mes": "Filler turn 4." }),
        ];

        let compiler = build_compiler(backend.clone());
        let expanded = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                character_id: Some("Alice".to_string()),
                user_name: Some("Bob".to_string()),
                inline_messages: Some(messages.clone()),
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if wiBefore}}{{wiBefore}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                include_world_info: true,
                token_padding: Some(0),
                ..Default::default()
            })
            .await
            .expect("compile with min_activations expansion succeeds");

        assert!(
            expanded.prompt.contains("[RELIC_LORE]"),
            "min_activations must expand depth to recall ancient_relic: {}",
            expanded.prompt
        );
        assert!(
            expanded.prompt.contains("[TEMPLE_LORE]"),
            "min_activations must expand depth to recall hidden_temple: {}",
            expanded.prompt
        );
        assert_eq!(expanded.world_info_activation.len(), 2);

        // Control: disabling `world_info_min_activations` keeps strict `scan_depth = 1` (0 hits).
        backend.set_settings(json!({
            "world_info_settings": {
                "world_info_depth": 1,
                "world_info_min_activations": 0,
                "world_info_min_activations_depth_max": 10
            }
        }));
        let unexpanded = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                character_id: Some("Alice".to_string()),
                user_name: Some("Bob".to_string()),
                inline_messages: Some(messages),
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if wiBefore}}{{wiBefore}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                include_world_info: true,
                token_padding: Some(0),
                ..Default::default()
            })
            .await
            .expect("compile without min_activations succeeds");
        assert!(unexpanded.world_info_activation.is_empty());
    }

    #[tokio::test]
    async fn persisted_empty_chat_forces_read_only_preview_while_swipe_truncation_still_commits() {
        let backend = Arc::new(MockBackend::default());
        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "Brave knight.<%mutate_vars%>".to_string(),
            ..Default::default()
        };
        alice.data.extensions.insert("world", json!("StickyBook"));
        backend.add_character("Alice", alice);

        let mut sticky_entry = WorldEntry::new_default("StickyBook", 1, 1_700_000_000);
        sticky_entry.constant = true;
        sticky_entry.sticky = Some(3);
        sticky_entry.position = WI_POS_BEFORE;
        sticky_entry.content = "[STICKY_LORE]".to_string();
        backend.add_world_book("StickyBook", vec![sticky_entry]);

        // Part A: Persisted chat with 0 messages + read_only_preview: false -> MUST force read-only!
        backend.add_chat(
            "Alice",
            "empty.jsonl",
            json!({ "chat_metadata": { "integrity": "empty-integrity-1" } }),
            vec![],
        );

        let compiler =
            build_compiler_with_evaluator(backend.clone(), Arc::new(VarMutatingEvaluator));
        let empty_res = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "empty.jsonl".to_string(),
                }),
                stable_chat_id: Some("empty-integrity-1".to_string()),
                user_name: Some("Bob".to_string()),
                read_only_preview: false,
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if wiBefore}}{{wiBefore}}\n{{/if}}{{#if description}}{{description}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                token_padding: Some(0),
                ..Default::default()
            })
            .await
            .expect("empty persisted chat compiles in forced read-only mode");

        assert!(empty_res.prompt.contains("Brave knight."));
        assert!(empty_res.prompt.contains("[STICKY_LORE]"));
        assert!(!empty_res.state_changed);
        assert!(empty_res.committed_scopes.is_empty());
        assert_eq!(backend.commit_call_count(), 0);
        assert_eq!(backend.global_update_call_count(), 0);
        assert_eq!(backend.character_write_call_count(), 0);
        assert!(backend.committed_states.lock().unwrap().is_empty());

        // Part B: Control — 1-message persisted chat performing `swipe` with `up_to_message_count: Some(0)`
        // was NOT empty prior to truncation, so it must still commit normally!
        backend.add_chat(
            "Alice",
            "one_msg.jsonl",
            json!({ "chat_metadata": { "integrity": "one-msg-integrity-1" } }),
            vec![
                json!({ "name": "Alice", "is_user": false, "is_system": false, "mes": "Opening line." }),
            ],
        );

        let swipe_res = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "one_msg.jsonl".to_string(),
                }),
                stable_chat_id: Some("one-msg-integrity-1".to_string()),
                generation_type: "swipe".to_string(),
                up_to_message_count: Some(0),
                user_name: Some("Bob".to_string()),
                read_only_preview: false,
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if description}}{{description}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                token_padding: Some(0),
                ..Default::default()
            })
            .await
            .expect("1-message swipe with up_to_message_count=0 succeeds");

        assert!(swipe_res.state_changed);
        assert_eq!(backend.commit_call_count(), 1);
        assert_eq!(backend.global_update_call_count(), 1);
        assert_eq!(backend.character_write_call_count(), 1);
        assert_eq!(backend.committed_states.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn exact_token_budget_trims_examples_then_oldest_history_under_tokenizer_mismatch() {
        let backend = Arc::new(MockBackend::default());
        // True tokenizer counts 1 token/char (~4x `estimate_tokens_fast`), heavy cost on Instruct
        // delimiters, plus a super-additive boundary penalty when `Intro` co-occurs with `exB` or `middle`.
        backend.set_token_counter(|text: &str| {
            if text.is_empty() {
                return 0;
            }
            let base = text.chars().count();
            let instruct_bonus = text.matches("<|").count() * 8;
            let mut cross_boundary_penalty = 0;
            if text.contains("Intro") && text.contains("middle") {
                cross_boundary_penalty += 12;
            }
            if text.contains("Intro") && text.contains("exB") {
                cross_boundary_penalty += 25;
            }
            base + instruct_bonus + cross_boundary_penalty
        });

        let alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "Intro".to_string(),
            mes_example: "<START>\nBob: exA\nAlice: rA\n<START>\nBob: exB\nAlice: rB".to_string(),
            ..Default::default()
        };
        backend.add_character("Alice", alice);

        let compiler = build_compiler(backend.clone());

        // Subcase 1 (Priority 1): budget fits all history + first example, but `exB` triggers
        // exact tokenizer overshoot -> trims unpinned examples first while preserving all history.
        let res_examples_trimmed = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                character_id: Some("Alice".to_string()),
                user_name: Some("Bob".to_string()),
                inline_messages: Some(vec![
                    json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "newest" }),
                ]),
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if description}}{{description}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    example_separator: String::new(),
                    pin_examples: false,
                    ..Default::default()
                }),
                instruct_config: Some(InstructModeConfig {
                    enabled: true,
                    input_sequence: "<|u|>".to_string(),
                    input_suffix: "\n".to_string(),
                    output_sequence: "<|a|>".to_string(),
                    output_suffix: "\n".to_string(),
                    wrap: false,
                    names_behavior: NAMES_BEHAVIOR_NONE,
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                max_context: Some(150),
                max_response: Some(50), // exact budget = 100
                token_padding: Some(0),
                include_world_info: false,
                ..Default::default()
            })
            .await
            .expect("compiler trims unpinned examples before history under tokenizer mismatch");

        assert!(res_examples_trimmed.prompt_tokens <= 100);
        assert_eq!(res_examples_trimmed.history_message_count, 1);
        assert!(res_examples_trimmed.prompt.contains("newest"));
        assert!(res_examples_trimmed.prompt.contains("exA"));
        assert!(!res_examples_trimmed.prompt.contains("exB"));

        // Subcase 2 (Priority 1 -> Priority 2): tighter budget (60) forces trimming all unpinned
        // examples AND dropping oldest history messages until `exact_prompt_tokens <= 60`.
        let max_context = 110usize;
        let max_response = 50usize;
        let exact_budget_limit = max_context - max_response; // 60 tokens

        let result = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                character_id: Some("Alice".to_string()),
                user_name: Some("Bob".to_string()),
                inline_messages: Some(vec![
                    json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "oldest" }),
                    json!({ "name": "Alice", "is_user": false, "is_system": false, "mes": "middle" }),
                    json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "newest" }),
                ]),
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if description}}{{description}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    example_separator: String::new(),
                    pin_examples: false,
                    ..Default::default()
                }),
                instruct_config: Some(InstructModeConfig {
                    enabled: true,
                    input_sequence: "<|u|>".to_string(),
                    input_suffix: "\n".to_string(),
                    output_sequence: "<|a|>".to_string(),
                    output_suffix: "\n".to_string(),
                    wrap: false,
                    names_behavior: NAMES_BEHAVIOR_NONE,
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                max_context: Some(max_context),
                max_response: Some(max_response),
                token_padding: Some(0),
                include_world_info: false,
                ..Default::default()
            })
            .await
            .expect("compiler trims examples and older history to satisfy exact tokenizer budget");

        assert!(
            result.prompt_tokens <= exact_budget_limit,
            "exact prompt tokens {} exceeded budget {}: {:?}",
            result.prompt_tokens,
            exact_budget_limit,
            result.prompt
        );
        assert_eq!(result.history_message_count, 1);
        assert!(result.prompt.contains("newest"));
        assert!(!result.prompt.contains("oldest"));
        assert!(!result.prompt.contains("middle"));
        assert!(!result.prompt.contains("exA"));
        assert!(!result.prompt.contains("exB"));
    }

    #[tokio::test]
    async fn exact_token_budget_enforces_asymmetric_cfg_negative_prompt_and_rejects_fixed_overflow_with_zero_commits()
     {
        let backend = Arc::new(MockBackend::default());
        // Word-count tokenizer with an extra cross-boundary split penalty when negative prompt
        // co-occurs with story string so positive fits easily while negative triggers tightening.
        let count_fn = |text: &str| -> usize {
            if text.is_empty() {
                return 0;
            }
            let words = text.split_whitespace().count().max(1);
            let neg_boundary = if text.contains("S1") && text.contains("neg1") {
                3
            } else {
                0
            };
            words + neg_boundary
        };
        backend.set_token_counter(count_fn);

        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "S1 S2<%mutate_vars%>".to_string(),
            ..Default::default()
        };
        alice.data.extensions.insert("world", json!("CfgBook"));
        backend.add_character("Alice", alice);

        let mut sticky_entry = WorldEntry::new_default("CfgBook", 1, 1_700_000_000);
        sticky_entry.constant = true;
        sticky_entry.sticky = Some(2);
        sticky_entry.position = WI_POS_BEFORE;
        sticky_entry.content = "L1".to_string();
        backend.add_world_book("CfgBook", vec![sticky_entry]);

        let compiler =
            build_compiler_with_evaluator(backend.clone(), Arc::new(VarMutatingEvaluator));
        let max_context = 30usize;
        let max_response = 10usize;
        let exact_budget_limit = max_context - max_response; // 20 tokens

        // Subcase 1: Trimmable asymmetric CFG (short positive, long negative) trims older history
        // until BOTH positive and negative prompts fit within `exact_budget_limit`.
        let trimmable = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                character_id: Some("Alice".to_string()),
                user_name: Some("Bob".to_string()),
                inline_messages: Some(vec![
                    json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "m0a m0b m0c m0d" }),
                    json!({ "name": "Alice", "is_user": false, "is_system": false, "mes": "m1a m1b" }),
                    json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "m2a" }),
                ]),
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if description}}{{description}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                cfg_config: Some(CfgPromptConfig {
                    guidance_scale: 1.5,
                    positive_prompt: Some("pos".to_string()),
                    negative_prompt: Some(
                        "neg1 neg2 neg3 neg4 neg5 neg6 neg7 neg8 neg9 neg10 neg11 neg12".to_string(),
                    ),
                    insertion_depth: 1,
                    separator: "\n".to_string(),
                    combine_mode: CfgCombineMode::Replace,
                }),
                max_context: Some(max_context),
                max_response: Some(max_response),
                token_padding: Some(0),
                include_world_info: false,
                ..Default::default()
            })
            .await
            .expect("asymmetric CFG trims history so both prompts fit");

        let exact_pos = count_fn(&trimmable.prompt);
        let neg_str = trimmable
            .negative_prompt
            .as_deref()
            .expect("negative prompt present");
        let exact_neg = count_fn(neg_str);
        assert!(exact_pos <= exact_budget_limit);
        assert!(
            exact_neg <= exact_budget_limit,
            "negative prompt tokens {exact_neg} exceeded budget {exact_budget_limit}: {neg_str:?}"
        );
        assert_eq!(trimmable.history_message_count, 1);
        assert!(trimmable.prompt.contains("m2a"));
        assert!(!trimmable.prompt.contains("m1a"));
        assert!(!trimmable.prompt.contains("m0a"));

        // Subcase 2: Fixed negative prompt alone exceeds budget (even though positive prompt fits!)
        // on a persisted non-empty chat -> MUST fail with ValidationError and ZERO commits!
        backend.add_chat(
            "Alice",
            "cfg_overflow.jsonl",
            json!({ "chat_metadata": { "integrity": "cfg-overflow-1" } }),
            vec![json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "hi" })],
        );

        let err = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "cfg_overflow.jsonl".to_string(),
                }),
                stable_chat_id: Some("cfg-overflow-1".to_string()),
                user_name: Some("Bob".to_string()),
                read_only_preview: false,
                story_string_config: Some(StoryStringConfig {
                    story_string: "{{#if wiBefore}}{{wiBefore}}\n{{/if}}{{#if description}}{{description}}\n{{/if}}".to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: false,
                    ..Default::default()
                }),
                cfg_config: Some(CfgPromptConfig {
                    guidance_scale: 1.8,
                    positive_prompt: Some("pos".to_string()),
                    negative_prompt: Some(
                        "neg1 neg2 neg3 neg4 neg5 neg6 neg7 neg8 neg9 neg10 neg11 neg12 neg13 neg14 neg15 neg16 neg17 neg18".to_string(),
                    ),
                    insertion_depth: 0,
                    separator: "\n".to_string(),
                    combine_mode: CfgCombineMode::Replace,
                }),
                max_context: Some(max_context),
                max_response: Some(max_response),
                token_padding: Some(0),
                include_world_info: true,
                ..Default::default()
            })
            .await
            .expect_err("fixed negative CFG overflow must return ValidationError");

        match err {
            ApplicationError::ValidationError(msg) => {
                assert!(
                    msg.contains("prompt_exceeds_token_budget"),
                    "unexpected validation message: {msg}"
                );
            }
            other => panic!("expected ValidationError, got {other:?}"),
        }
        assert_eq!(backend.commit_call_count(), 0);
        assert_eq!(backend.global_update_call_count(), 0);
        assert_eq!(backend.character_write_call_count(), 0);
        assert!(backend.committed_states.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn fixed_story_and_sysprompt_overflow_returns_validation_error_with_zero_commits() {
        let backend = Arc::new(MockBackend::default());
        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "one two three four five six seven eight nine ten<%mutate_vars%>"
                .to_string(),
            ..Default::default()
        };
        alice.data.extensions.insert("world", json!("OverflowBook"));
        backend.add_character("Alice", alice);

        let mut sticky_entry = WorldEntry::new_default("OverflowBook", 1, 1_700_000_000);
        sticky_entry.constant = true;
        sticky_entry.sticky = Some(2);
        sticky_entry.position = WI_POS_BEFORE;
        sticky_entry.content = "lore1 lore2".to_string();
        backend.add_world_book("OverflowBook", vec![sticky_entry]);

        backend.add_chat(
            "Alice",
            "story_overflow.jsonl",
            json!({ "chat_metadata": { "integrity": "story-overflow-1" } }),
            vec![json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "hello" })],
        );

        let compiler =
            build_compiler_with_evaluator(backend.clone(), Arc::new(VarMutatingEvaluator));
        let err = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "story_overflow.jsonl".to_string(),
                }),
                stable_chat_id: Some("story-overflow-1".to_string()),
                user_name: Some("Bob".to_string()),
                read_only_preview: false,
                story_string_config: Some(StoryStringConfig {
                    story_string:
                        "{{#if system}}{{system}}\n{{/if}}{{#if description}}{{description}}\n{{/if}}"
                            .to_string(),
                    chat_start: String::new(),
                    ..Default::default()
                }),
                sysprompt_config: Some(SysPromptConfig {
                    enabled: true,
                    content: "sys1 sys2 sys3 sys4 sys5 sys6 sys7 sys8 sys9 sys10".to_string(),
                    ..Default::default()
                }),
                max_context: Some(25),
                max_response: Some(10),
                token_padding: Some(0),
                include_world_info: true,
                ..Default::default()
            })
            .await
            .expect_err("fixed story + sysprompt overflow must return ValidationError");

        match err {
            ApplicationError::ValidationError(msg) => {
                assert!(
                    msg.contains("prompt_exceeds_token_budget"),
                    "unexpected validation message: {msg}"
                );
            }
            other => panic!("expected ValidationError, got {other:?}"),
        }
        assert_eq!(backend.commit_call_count(), 0);
        assert_eq!(backend.global_update_call_count(), 0);
        assert_eq!(backend.character_write_call_count(), 0);
        assert!(backend.committed_states.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn exact_token_budget_fails_with_zero_commits_when_tokenizer_errors() {
        let backend = Arc::new(MockBackend::default());
        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "Heroine<%mutate_vars%>".to_string(),
            ..Default::default()
        };
        alice.data.extensions.insert("world", json!("ErrBook"));
        backend.add_character("Alice", alice);

        let mut sticky_entry = WorldEntry::new_default("ErrBook", 1, 1_700_000_000);
        sticky_entry.constant = true;
        sticky_entry.sticky = Some(2);
        sticky_entry.position = WI_POS_BEFORE;
        sticky_entry.content = "lore".to_string();
        backend.add_world_book("ErrBook", vec![sticky_entry]);

        backend.add_chat(
            "Alice",
            "tok_err.jsonl",
            json!({ "chat_metadata": { "integrity": "tok-err-1" } }),
            vec![json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "hello" })],
        );
        backend.set_token_result_counter(|_| {
            Err(DomainError::InternalError(
                "tokenizer backend unavailable".to_string(),
            ))
        });

        let compiler =
            build_compiler_with_evaluator(backend.clone(), Arc::new(VarMutatingEvaluator));
        let err = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "tok_err.jsonl".to_string(),
                }),
                stable_chat_id: Some("tok-err-1".to_string()),
                user_name: Some("Bob".to_string()),
                read_only_preview: false,
                max_context: Some(4096),
                max_response: Some(512),
                token_padding: Some(0),
                include_world_info: true,
                ..Default::default()
            })
            .await
            .expect_err("tokenizer error during exact final check must reject before commit");

        match err {
            ApplicationError::ValidationError(msg) => {
                assert!(
                    msg.contains("tokenizer_unavailable"),
                    "unexpected validation message: {msg}"
                );
            }
            other => panic!("expected ValidationError, got {other:?}"),
        }
        assert_eq!(backend.commit_call_count(), 0);
        assert_eq!(backend.global_update_call_count(), 0);
        assert_eq!(backend.character_write_call_count(), 0);
        assert!(backend.committed_states.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn exact_token_budget_rejects_fallback_tokenizer_count_with_zero_commits() {
        let backend = Arc::new(MockBackend::default());
        let mut alice = Character {
            name: "Alice".to_string(),
            avatar: "Alice.png".to_string(),
            description: "Heroine<%mutate_vars%>".to_string(),
            ..Default::default()
        };
        alice.data.extensions.insert("world", json!("FallbackBook"));
        backend.add_character("Alice", alice);

        let mut sticky_entry = WorldEntry::new_default("FallbackBook", 1, 1_700_000_000);
        sticky_entry.constant = true;
        sticky_entry.sticky = Some(2);
        sticky_entry.position = WI_POS_BEFORE;
        sticky_entry.content = "lore".to_string();
        backend.add_world_book("FallbackBook", vec![sticky_entry]);

        backend.add_chat(
            "Alice",
            "tok_fallback.jsonl",
            json!({ "chat_metadata": { "integrity": "tok-fallback-1" } }),
            vec![json!({ "name": "Bob", "is_user": true, "is_system": false, "mes": "hello" })],
        );
        // Even when fallback returns a tiny count well below max_context, fallback=true must be rejected.
        backend.set_token_result_counter(|_| {
            Ok(Estimated {
                value: 8,
                fallback: true,
            })
        });

        let compiler =
            build_compiler_with_evaluator(backend.clone(), Arc::new(VarMutatingEvaluator));
        let err = compiler
            .compile_text_completion_context(CompileTextCompletionContextDto {
                chat_ref: Some(AgentChatRef::Character {
                    character_id: "Alice".to_string(),
                    file_name: "tok_fallback.jsonl".to_string(),
                }),
                stable_chat_id: Some("tok-fallback-1".to_string()),
                user_name: Some("Bob".to_string()),
                read_only_preview: false,
                max_context: Some(4096),
                max_response: Some(512),
                token_padding: Some(0),
                include_world_info: true,
                ..Default::default()
            })
            .await
            .expect_err("fallback=true tokenizer result must reject before commit");

        match err {
            ApplicationError::ValidationError(msg) => {
                assert!(
                    msg.contains("tokenizer_fallback_rejected"),
                    "unexpected validation message: {msg}"
                );
            }
            other => panic!("expected ValidationError, got {other:?}"),
        }
        assert_eq!(backend.commit_call_count(), 0);
        assert_eq!(backend.global_update_call_count(), 0);
        assert_eq!(backend.character_write_call_count(), 0);
        assert!(backend.committed_states.lock().unwrap().is_empty());
    }
}
