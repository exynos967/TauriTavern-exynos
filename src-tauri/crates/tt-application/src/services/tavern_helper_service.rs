use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::tavern_helper::{
    TavernCharLorebooksDto, TavernChatContextDto, TavernChatMessageDto, TavernChatMessagePatchDto,
    TavernChatMessagesOptionsDto, TavernContextSnapshotDto, TavernCreateChatMessageDto,
    TavernFormatRegexRequestDto, TavernGenerateConfigDto, TavernGenerateRawConfigDto,
    TavernGenerateResultDto, TavernLorebookEntryFilterDto, TavernLorebookEntryInputDto,
    TavernRegexQueryDto, TavernScopedRegexDto, TavernSlashExecuteResultDto,
    TavernStopGenerationResultDto, TavernVariableOptionDto, TavernVariableScopeDto,
    TavernVariablesResultDto,
};
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat_state::{
    extract_swipe_message_vars, set_swipe_message_vars, set_swipe_state_id,
};
use tt_domain::models::regex_script::{
    RegexExecutionOptions, RegexPlacement, RegexScript, RegexScriptScope,
};
use tt_domain::models::world_info::WorldEntry;
use tt_domain::slash_command::{SlashCommandKind, parse_slash_pipeline, substitute_pipe};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;
use uuid::Uuid;

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_commit_service::ChatCommitService;
use crate::services::chat_completion_service::ChatCompletionService;
use crate::services::chat_payload_loader::load_chat_header_and_messages;
use crate::services::chat_state_service::ChatStateService;
use crate::services::context_compiler_service::{
    CompileChatContextRequest, ContextCompilerService,
};
use crate::services::generation_runtime::GenerationRuntime;
use crate::services::llm_connection_service::LlmConnectionService;
use crate::services::prompt_template_service::{delete_path_value, get_path_value, set_path_value};
use crate::services::regex_service::RegexService;
use crate::services::world_info_engine_service::WorldInfoEngineService;

#[derive(Debug, Clone)]
struct ActiveTavernGeneration {
    is_stream: bool,
}

/// Unified native backend service backing `window.TavernHelper` protocol RPCs,
/// thin `SillyTavern.getContext()` data proxies, and the high-frequency `triggerSlash` subset.
pub struct TavernHelperService {
    chat_state_service: Arc<ChatStateService>,
    world_info_engine: Arc<WorldInfoEngineService>,
    world_info_repository: Arc<dyn WorldInfoRepository>,
    chat_repository: Arc<dyn ChatRepository>,
    group_chat_repository: Arc<dyn GroupChatRepository>,
    chat_commit_service: Arc<ChatCommitService>,
    character_repository: Arc<dyn CharacterRepository>,
    preset_repository: Arc<dyn PresetRepository>,
    regex_service: Arc<RegexService>,
    context_compiler: Arc<ContextCompilerService>,
    chat_completion_service: Arc<ChatCompletionService>,
    generation_runtime: Arc<GenerationRuntime>,
    llm_connection_service: Arc<LlmConnectionService>,
    active_generations: Mutex<HashMap<String, ActiveTavernGeneration>>,
}

impl TavernHelperService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chat_state_service: Arc<ChatStateService>,
        world_info_engine: Arc<WorldInfoEngineService>,
        world_info_repository: Arc<dyn WorldInfoRepository>,
        chat_repository: Arc<dyn ChatRepository>,
        group_chat_repository: Arc<dyn GroupChatRepository>,
        chat_commit_service: Arc<ChatCommitService>,
        character_repository: Arc<dyn CharacterRepository>,
        preset_repository: Arc<dyn PresetRepository>,
        regex_service: Arc<RegexService>,
        context_compiler: Arc<ContextCompilerService>,
        chat_completion_service: Arc<ChatCompletionService>,
        generation_runtime: Arc<GenerationRuntime>,
        llm_connection_service: Arc<LlmConnectionService>,
    ) -> Self {
        Self {
            chat_state_service,
            world_info_engine,
            world_info_repository,
            chat_repository,
            group_chat_repository,
            chat_commit_service,
            character_repository,
            preset_repository,
            regex_service,
            context_compiler,
            chat_completion_service,
            generation_runtime,
            llm_connection_service,
            active_generations: Mutex::new(HashMap::new()),
        }
    }

    // =========================================================================
    // 1. Branch-Aware Variables (`global` / `chat` / `message`)
    // =========================================================================

    pub async fn get_variables(
        &self,
        ctx: &TavernChatContextDto,
        option: &TavernVariableOptionDto,
    ) -> Result<TavernVariablesResultDto, ApplicationError> {
        match option.scope {
            TavernVariableScopeDto::Global => {
                let variables = self.chat_state_service.get_global_variables().await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Global,
                    variables,
                    state_id: None,
                })
            }
            TavernVariableScopeDto::Chat => {
                let (workspace_key, header_meta, messages) =
                    self.load_workspace_and_messages(ctx).await?;
                let effective = self
                    .chat_state_service
                    .resolve_effective_state(
                        &workspace_key,
                        &messages,
                        resolve_up_to_index(option.message_id.or(ctx.message_id), messages.len()),
                        header_meta.as_ref(),
                    )
                    .await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Chat,
                    variables: effective.variables,
                    state_id: (!effective.state_id.is_empty()).then_some(effective.state_id),
                })
            }
            TavernVariableScopeDto::Message => {
                let (_header, messages) = self.load_raw_chat_records(ctx).await?;
                let idx =
                    resolve_message_index(option.message_id.or(ctx.message_id), messages.len())?;
                let swipe_id =
                    resolve_target_swipe_id(&messages[idx], option.swipe_id, ctx.swipe_id);
                let variables = extract_swipe_message_vars(&messages[idx], Some(swipe_id));
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Message,
                    variables,
                    state_id: None,
                })
            }
        }
    }

    pub async fn replace_variables(
        &self,
        ctx: &TavernChatContextDto,
        variables: Map<String, Value>,
        option: &TavernVariableOptionDto,
    ) -> Result<TavernVariablesResultDto, ApplicationError> {
        self.mutate_variables(ctx, option, move |_current| variables)
            .await
    }

    pub async fn insert_or_assign_variables(
        &self,
        ctx: &TavernChatContextDto,
        patch: Map<String, Value>,
        option: &TavernVariableOptionDto,
    ) -> Result<TavernVariablesResultDto, ApplicationError> {
        self.mutate_variables(ctx, option, move |mut current| {
            deep_merge_objects(&mut current, patch);
            current
        })
        .await
    }

    pub async fn delete_variable(
        &self,
        ctx: &TavernChatContextDto,
        path: &str,
        option: &TavernVariableOptionDto,
    ) -> Result<TavernVariablesResultDto, ApplicationError> {
        let key = path.trim().to_string();
        if key.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Variable path must not be empty".to_string(),
            ));
        }
        self.mutate_variables(ctx, option, move |mut current| {
            delete_path_value(&mut current, &key);
            current
        })
        .await
    }

    async fn mutate_variables<F>(
        &self,
        ctx: &TavernChatContextDto,
        option: &TavernVariableOptionDto,
        transform: F,
    ) -> Result<TavernVariablesResultDto, ApplicationError>
    where
        F: FnOnce(Map<String, Value>) -> Map<String, Value>,
    {
        match option.scope {
            TavernVariableScopeDto::Global => {
                let current = self.chat_state_service.get_global_variables().await?;
                let next = transform(current);
                self.chat_state_service
                    .set_global_variables(next.clone())
                    .await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Global,
                    variables: next,
                    state_id: None,
                })
            }
            TavernVariableScopeDto::Chat => {
                let chat_ref = require_chat_ref(ctx)?;
                let (workspace_key, header_record, mut messages) =
                    self.load_workspace_header_and_messages(ctx).await?;
                let header_meta = header_record
                    .as_ref()
                    .and_then(|h| h.get("chat_metadata"))
                    .cloned();
                let target_idx =
                    resolve_up_to_index(option.message_id.or(ctx.message_id), messages.len());
                let effective = self
                    .chat_state_service
                    .resolve_effective_state(
                        &workspace_key,
                        &messages,
                        target_idx,
                        header_meta.as_ref(),
                    )
                    .await?;
                let next_vars = transform(effective.variables.clone());
                let parent_id = (!effective.state_id.is_empty()).then_some(effective.state_id);
                let committed = self
                    .chat_state_service
                    .commit_next_state(
                        &workspace_key,
                        parent_id.as_deref(),
                        None,
                        next_vars,
                        effective.scene_working_set,
                        None,
                    )
                    .await?;
                // Bind the committed state pointer onto the target/last message & swipe so
                // future swipe/branch switches stay 100% atomic with this variable version.
                if !messages.is_empty() {
                    let msg_idx = target_idx.unwrap_or(messages.len() - 1);
                    let swipe_id = option
                        .swipe_id
                        .or(ctx.swipe_id)
                        .or_else(|| {
                            messages[msg_idx]
                                .get("swipe_id")
                                .and_then(Value::as_u64)
                                .map(|n| n as usize)
                        })
                        .unwrap_or(0);
                    set_swipe_state_id(&mut messages[msg_idx], swipe_id, &committed.state_id);
                    let mut header_record = header_record;
                    if msg_idx + 1 == messages.len()
                        && messages[msg_idx]["swipe_id"].as_u64().unwrap_or(0) as usize == swipe_id
                    {
                        tt_domain::models::chat_state::set_message_state_id(
                            &mut messages[msg_idx],
                            &committed.state_id,
                        );
                        if let Some(header) = header_record.as_mut() {
                            tt_domain::models::chat_state::project_chat_variables(
                                &committed,
                                &mut header["chat_metadata"],
                            );
                        }
                    }
                    self.commit_chat_records(&chat_ref, header_record, &messages)
                        .await?;
                }
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Chat,
                    variables: committed.variables,
                    state_id: Some(committed.state_id),
                })
            }
            TavernVariableScopeDto::Message => {
                let chat_ref = require_chat_ref(ctx)?;
                let (header_record, mut messages) = self.load_raw_chat_records(ctx).await?;
                let idx =
                    resolve_message_index(option.message_id.or(ctx.message_id), messages.len())?;
                let swipe_id =
                    resolve_target_swipe_id(&messages[idx], option.swipe_id, ctx.swipe_id);
                let current = extract_swipe_message_vars(&messages[idx], Some(swipe_id));
                let next = transform(current);
                set_swipe_message_vars(&mut messages[idx], swipe_id, next.clone());
                self.commit_chat_records(&chat_ref, header_record, &messages)
                    .await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Message,
                    variables: next,
                    state_id: None,
                })
            }
        }
    }

    // =========================================================================
    // 2. WorldInfo / Lorebook Single-Entry Lossless CRUD
    // =========================================================================

    pub async fn get_lorebook_names(&self) -> Result<Vec<String>, ApplicationError> {
        let books = self.world_info_engine.list_books().await?;
        Ok(books.into_iter().map(|b| b.name).collect())
    }

    pub async fn get_char_lorebooks(
        &self,
        character_name: &str,
    ) -> Result<TavernCharLorebooksDto, ApplicationError> {
        let character = self
            .character_repository
            .find_shared_by_name(character_name)
            .await?;
        let primary = {
            let world = character.data.extensions.world().trim();
            (!world.is_empty()).then(|| world.to_string())
        };
        let additional = character
            .data
            .extensions
            .get("extra_books")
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
        Ok(TavernCharLorebooksDto {
            primary,
            additional,
        })
    }

    pub async fn get_lorebook_entries(
        &self,
        book: &str,
        filter: Option<&TavernLorebookEntryFilterDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let mut entries = self.world_info_engine.list_entries(book).await?;
        if let Some(f) = filter {
            if let Some(uids) = &f.uids {
                entries.retain(|e| uids.contains(&e.uid));
            }
            if let Some(needle) = f.comment_contains.as_deref().filter(|s| !s.is_empty()) {
                let lower = needle.to_ascii_lowercase();
                entries.retain(|e| e.comment.to_ascii_lowercase().contains(&lower));
            }
            if f.enabled_only == Some(true) {
                entries.retain(|e| !e.disabled);
            }
        }
        Ok(entries)
    }

    pub async fn set_lorebook_entries(
        &self,
        book: &str,
        entries: Vec<TavernLorebookEntryInputDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut updated = Vec::with_capacity(entries.len());
        for input in entries {
            let uid = input.uid.ok_or_else(|| {
                ApplicationError::ValidationError(
                    "setLorebookEntries requires each entry to specify an integer uid".to_string(),
                )
            })?;
            let mut entry = match self.world_info_engine.get_entry(book, uid).await {
                Ok(Some(existing)) => existing,
                Ok(None) | Err(ApplicationError::NotFound(_)) => {
                    WorldEntry::new_default(book, uid, now_ms)
                }
                Err(err) => return Err(err),
            };
            let preserved_key = entry.entry_key.clone();
            input.apply_to(&mut entry);
            entry.book_name = book.to_string();
            entry.uid = uid;
            if !preserved_key.trim().is_empty() {
                entry.entry_key = preserved_key;
            } else if entry.entry_key.trim().is_empty() {
                entry.entry_key = uid.to_string();
            }
            entry.updated_at_ms = now_ms;
            updated.push(self.world_info_engine.upsert_entry(book, entry).await?);
        }
        Ok(updated)
    }

    pub async fn create_lorebook_entries(
        &self,
        book: &str,
        entries: Vec<TavernLorebookEntryInputDto>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let existing = match self.world_info_engine.list_entries(book).await {
            Ok(list) => list,
            Err(ApplicationError::NotFound(_)) => Vec::new(),
            Err(err) => return Err(err),
        };
        let mut used_uids: std::collections::HashSet<i64> =
            existing.iter().map(|e| e.uid).collect();
        let mut next_uid = existing
            .iter()
            .map(|e| e.uid)
            .max()
            .map_or(0, |max_uid| max_uid + 1);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut created = Vec::with_capacity(entries.len());
        for input in entries {
            let uid = match input.uid {
                Some(candidate) if candidate >= 0 && !used_uids.contains(&candidate) => {
                    next_uid = next_uid.max(candidate + 1);
                    candidate
                }
                _ => {
                    while used_uids.contains(&next_uid) {
                        next_uid += 1;
                    }
                    let assigned = next_uid;
                    next_uid += 1;
                    assigned
                }
            };
            used_uids.insert(uid);
            let mut entry = WorldEntry::new_default(book, uid, now_ms);
            input.apply_to(&mut entry);
            entry.book_name = book.to_string();
            entry.uid = uid;
            if entry.entry_key.trim().is_empty() {
                entry.entry_key = uid.to_string();
            }
            entry.updated_at_ms = now_ms;
            created.push(self.world_info_engine.upsert_entry(book, entry).await?);
        }
        Ok(created)
    }

    pub async fn delete_lorebook_entries(
        &self,
        book: &str,
        uids: Vec<i64>,
    ) -> Result<usize, ApplicationError> {
        self.world_info_engine.delete_entries(book, &uids).await
    }

    // =========================================================================
    // 3. Chat Messages CRUD (Direct SQLite via ChatCommitService)
    // =========================================================================

    pub async fn get_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        range: &str,
        options: &TavernChatMessagesOptionsDto,
    ) -> Result<Vec<TavernChatMessageDto>, ApplicationError> {
        let (_header, messages) = self.load_raw_chat_records(ctx).await?;
        let indices = parse_message_range(range, messages.len())?;
        let mut out = Vec::with_capacity(indices.len());
        for idx in indices {
            let dto = raw_record_to_tavern_message(idx, &messages[idx], options.include_swipes);
            if let Some(role) = options.role.as_deref()
                && role != "all"
                && !dto.role.eq_ignore_ascii_case(role)
            {
                continue;
            }
            if let Some(hide_state) = options.hide_state.as_deref() {
                match hide_state {
                    "hidden" if !dto.is_hidden => continue,
                    "unhidden" if dto.is_hidden => continue,
                    _ => {}
                }
            }
            out.push(dto);
        }
        Ok(out)
    }

    pub async fn set_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        patches: Vec<TavernChatMessagePatchDto>,
    ) -> Result<Vec<TavernChatMessageDto>, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let (header, mut messages) = self.load_raw_chat_records(ctx).await?;
        let mut touched = Vec::with_capacity(patches.len());

        for patch in patches {
            let idx = patch.message_id;
            let Some(record) = messages.get_mut(idx) else {
                return Err(ApplicationError::NotFound(format!(
                    "Chat message index {idx} out of bounds (len={})",
                    messages.len()
                )));
            };
            let Some(obj) = record.as_object_mut() else {
                return Err(ApplicationError::InternalError(format!(
                    "Chat message {idx} is not a JSON object"
                )));
            };

            if let Some(mes) = patch.message {
                obj.insert("mes".to_string(), Value::String(mes.clone()));
                if let Some(swipe_id) = obj.get("swipe_id").and_then(Value::as_u64)
                    && let Some(swipes) = obj.get_mut("swipes").and_then(Value::as_array_mut)
                    && (swipe_id as usize) < swipes.len()
                {
                    swipes[swipe_id as usize] = Value::String(mes);
                }
            }
            if let Some(name) = patch.name {
                obj.insert("name".to_string(), Value::String(name));
            }
            if let Some(role) = patch.role {
                match role.to_ascii_lowercase().as_str() {
                    "user" => {
                        obj.insert("is_user".to_string(), Value::Bool(true));
                        obj.insert("is_system".to_string(), Value::Bool(false));
                        obj.insert("role".to_string(), Value::String("user".to_string()));
                    }
                    "system" => {
                        obj.insert("is_user".to_string(), Value::Bool(false));
                        obj.insert("is_system".to_string(), Value::Bool(true));
                        obj.insert("role".to_string(), Value::String("system".to_string()));
                    }
                    _ => {
                        obj.insert("is_user".to_string(), Value::Bool(false));
                        obj.insert("is_system".to_string(), Value::Bool(false));
                        obj.insert("role".to_string(), Value::String("assistant".to_string()));
                    }
                }
            }
            if let Some(hidden) = patch.is_hidden {
                obj.insert("is_system".to_string(), Value::Bool(hidden));
            }
            if let Some(swipes) = patch.swipes {
                obj.insert(
                    "swipes".to_string(),
                    Value::Array(swipes.into_iter().map(Value::String).collect()),
                );
            }
            if let Some(swipe_id) = patch.swipe_id {
                obj.insert("swipe_id".to_string(), Value::from(swipe_id as u64));
                if let Some(swipe_text) = obj
                    .get("swipes")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.get(swipe_id))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                {
                    obj.insert("mes".to_string(), Value::String(swipe_text));
                }
            }
            if let Some(extra) = patch.extra {
                obj.insert("extra".to_string(), extra);
            }
            touched.push(idx);
        }

        self.commit_chat_records(&chat_ref, header, &messages)
            .await?;
        Ok(touched
            .into_iter()
            .map(|idx| raw_record_to_tavern_message(idx, &messages[idx], true))
            .collect())
    }

    pub async fn create_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        new_messages: Vec<TavernCreateChatMessageDto>,
    ) -> Result<Vec<TavernChatMessageDto>, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let (header, mut messages) = self.load_raw_chat_records(ctx).await?;
        let default_user = ctx
            .user_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "User".to_string());
        let default_char = ctx
            .character_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Assistant".to_string());

        let mut inserted_indices = Vec::with_capacity(new_messages.len());
        for item in new_messages {
            let role_lower = item.role.to_ascii_lowercase();
            let is_user = role_lower == "user";
            let is_system = item.is_hidden || role_lower == "system";
            let name = item.name.unwrap_or_else(|| {
                if is_user {
                    default_user.clone()
                } else if role_lower == "system" {
                    "System".to_string()
                } else {
                    default_char.clone()
                }
            });
            let record = json!({
                "name": name,
                "is_user": is_user,
                "is_system": is_system,
                "role": if is_user { "user" } else if role_lower == "system" { "system" } else { "assistant" },
                "send_date": chrono::Utc::now().to_rfc3339(),
                "mes": item.message,
                "swipes": [item.message],
                "swipe_id": 0,
                "extra": item.extra.unwrap_or_else(|| json!({})),
            });
            let pos = match item.insert_at {
                Some(idx) if idx <= messages.len() => {
                    messages.insert(idx, record);
                    idx
                }
                _ => {
                    messages.push(record);
                    messages.len() - 1
                }
            };
            inserted_indices.push(pos);
        }

        self.commit_chat_records(&chat_ref, header, &messages)
            .await?;
        Ok(inserted_indices
            .into_iter()
            .map(|idx| raw_record_to_tavern_message(idx, &messages[idx], true))
            .collect())
    }

    pub async fn delete_chat_messages(
        &self,
        ctx: &TavernChatContextDto,
        mut ids: Vec<usize>,
    ) -> Result<usize, ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let (header, mut messages) = self.load_raw_chat_records(ctx).await?;
        ids.sort_unstable();
        ids.dedup();
        let mut removed = 0usize;
        for idx in ids.into_iter().rev() {
            if idx < messages.len() {
                messages.remove(idx);
                removed += 1;
            }
        }
        if removed > 0 {
            self.commit_chat_records(&chat_ref, header, &messages)
                .await?;
        }
        Ok(removed)
    }

    pub async fn get_last_message_id(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<i64, ApplicationError> {
        let (_header, messages) = self.load_raw_chat_records(ctx).await?;
        Ok(messages.len() as i64 - 1)
    }

    // =========================================================================
    // 4. Regex (Global / Preset / Character Scoped)
    // =========================================================================

    pub async fn get_tavern_regexes(
        &self,
        ctx: &TavernChatContextDto,
        query: &TavernRegexQueryDto,
    ) -> Result<Vec<TavernScopedRegexDto>, ApplicationError> {
        self.regex_service
            .list_effective_regexes(
                ctx.character_name.as_deref(),
                ctx.preset_name.as_deref(),
                query,
            )
            .await
    }

    pub async fn replace_tavern_regexes(
        &self,
        ctx: &TavernChatContextDto,
        scope: RegexScriptScope,
        regexes: Vec<RegexScript>,
    ) -> Result<Vec<RegexScript>, ApplicationError> {
        self.regex_service
            .replace_regexes_for_scope(
                scope,
                regexes,
                ctx.character_name.as_deref(),
                ctx.preset_name.as_deref(),
            )
            .await
    }

    pub async fn format_as_tavern_regexed_string(
        &self,
        ctx: &TavernChatContextDto,
        request: &TavernFormatRegexRequestDto,
    ) -> Result<String, ApplicationError> {
        let placement = RegexPlacement::from_code(request.placement).ok_or_else(|| {
            ApplicationError::ValidationError(format!(
                "Invalid regex placement code: {}",
                request.placement
            ))
        })?;
        let macros = self.build_macro_engine(ctx).await?;
        self.regex_service
            .format_string(
                &request.text,
                RegexExecutionOptions {
                    placement: Some(placement),
                    is_markdown: request.is_markdown,
                    is_prompt: request.is_prompt,
                    is_edit: request.is_edit,
                    depth: request.depth,
                },
                ctx.character_name.as_deref(),
                ctx.preset_name.as_deref(),
                Some(&macros),
            )
            .await
    }

    // =========================================================================
    // 5. Concurrent Streaming Generation & Immediate Cancellation
    // =========================================================================

    pub async fn prepare_generate(
        &self,
        ctx: &TavernChatContextDto,
        config: TavernGenerateConfigDto,
    ) -> Result<(String, bool, ChatCompletionGenerateRequestDto), ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let header = if ctx
            .stable_chat_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            || matches!(chat_ref, AgentChatRef::Group { .. })
        {
            None
        } else {
            let (header, _messages) = self.load_raw_chat_records(ctx).await?;
            header
        };
        let stable_chat_id =
            resolve_stable_chat_id(&chat_ref, ctx.stable_chat_id.as_deref(), header.as_ref())?;
        let generation_id = config
            .generation_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("th_gen_{}", Uuid::new_v4().simple()));

        let requested_model_id = config.model_id.clone();
        let mut compiled = self
            .context_compiler
            .compile_chat_context(CompileChatContextRequest {
                chat_ref,
                stable_chat_id,
                generation_type: "quiet".to_string(),
                preset_name: config.preset_name.or_else(|| ctx.preset_name.clone()),
                inline_preset: config.inline_preset,
                connection_ref: config.connection_ref,
                model_id: config.model_id,
                user_name: ctx.user_name.clone(),
                persona_description: None,
                extra_world_books: Vec::new(),
                compilation_mode: CompilationMode::Standard,
                read_only_preview: false,
                agent_system_prompt: None,
                agent_task_prompt: config.user_input,
                cache_scope_suffix: Some(format!("tavern_helper:{generation_id}")),
                up_to_message_count: config.max_chat_history,
                world_info_budget_pct: None,
                world_info_hard_token_cap: None,
                evaluate_ejs: true,
                extension_prompts: Vec::new(),
                include_world_info: true,
            })
            .await?;

        // Append ad-hoc TavernHelper injects into the EphemeralTail before building wire DTO.
        for inject in config.injects {
            if inject.content.trim().is_empty() {
                continue;
            }
            let role = match inject.role.to_ascii_lowercase().as_str() {
                "user" => tt_domain::models::agent::AgentModelRole::User,
                "assistant" => tt_domain::models::agent::AgentModelRole::Assistant,
                _ => tt_domain::models::agent::AgentModelRole::System,
            };
            compiled
                .messages
                .push(tt_domain::models::agent::AgentModelMessage {
                    role,
                    parts: vec![tt_domain::models::agent::AgentModelContentPart::Text {
                        text: inject.content,
                    }],
                    provider_metadata: Value::Null,
                });
        }

        let mut dto = compiled.to_chat_completion_request_dto(config.should_stream)?;
        if !dto.payload.contains_key("chat_completion_source") {
            dto.payload.insert(
                "chat_completion_source".to_string(),
                Value::String("openai".to_string()),
            );
        }
        if !dto.payload.contains_key("model")
            && let Some(model_id) = requested_model_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        {
            dto.payload
                .insert("model".to_string(), Value::String(model_id.to_string()));
        }
        dto.payload.insert("quiet".to_string(), Value::Bool(true));

        Ok((generation_id, config.should_stream, dto))
    }

    pub async fn generate(
        &self,
        ctx: &TavernChatContextDto,
        config: TavernGenerateConfigDto,
    ) -> Result<TavernGenerateResultDto, ApplicationError> {
        let (generation_id, should_stream, dto) = self.prepare_generate(ctx, config).await?;
        self.execute_prepared_generation(generation_id, should_stream, dto)
            .await
    }

    pub async fn prepare_generate_raw(
        &self,
        ctx: &TavernChatContextDto,
        config: TavernGenerateRawConfigDto,
    ) -> Result<(String, bool, ChatCompletionGenerateRequestDto), ApplicationError> {
        let generation_id = config
            .generation_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("th_raw_{}", Uuid::new_v4().simple()));

        let mut payload = Map::new();
        if let Some(inline) = config.inline_preset
            && let Some(obj) = inline.as_object()
        {
            for (k, v) in obj {
                payload.insert(k.clone(), v.clone());
            }
        } else if let Some(preset_name) = config
            .preset_name
            .as_deref()
            .or(ctx.preset_name.as_deref())
            .filter(|s| !s.trim().is_empty())
            && let Ok(Some(doc)) = self
                .preset_repository
                .get_preset(preset_name, &tt_domain::models::preset::PresetType::OpenAI)
                .await
            && let Ok(preset_doc) =
                tt_domain::models::preset::PresetDocument::from_json_document(&doc)
        {
            payload = preset_doc.generation_parameters_map();
        }

        if let (Some(conn_ref), Some(model_id)) = (
            config
                .connection_ref
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
            config.model_id.as_deref().filter(|s| !s.trim().is_empty()),
        ) {
            self.llm_connection_service
                .apply_connection_to_payload(conn_ref, model_id, &mut payload)
                .await?;
        }
        if !payload.contains_key("chat_completion_source") {
            payload.insert(
                "chat_completion_source".to_string(),
                Value::String("openai".to_string()),
            );
        }

        let mut messages: Vec<Value> = config
            .ordered_prompts
            .into_iter()
            .map(|m| json!({ "role": m.role, "content": m.content }))
            .collect();
        if let Some(user_input) = config.user_input.filter(|s| !s.is_empty()) {
            messages.push(json!({ "role": "user", "content": user_input }));
        }
        if messages.is_empty() {
            return Err(ApplicationError::ValidationError(
                "generateRaw requires orderedPrompts or userInput".to_string(),
            ));
        }

        payload.insert("messages".to_string(), Value::Array(messages));
        payload.insert("stream".to_string(), Value::Bool(config.should_stream));
        payload.insert("quiet".to_string(), Value::Bool(true));

        Ok((
            generation_id,
            config.should_stream,
            ChatCompletionGenerateRequestDto { payload },
        ))
    }

    pub async fn generate_raw(
        &self,
        ctx: &TavernChatContextDto,
        config: TavernGenerateRawConfigDto,
    ) -> Result<TavernGenerateResultDto, ApplicationError> {
        let (generation_id, should_stream, dto) = self.prepare_generate_raw(ctx, config).await?;
        self.execute_prepared_generation(generation_id, should_stream, dto)
            .await
    }

    pub async fn execute_prepared_generation(
        &self,
        generation_id: String,
        should_stream: bool,
        dto: ChatCompletionGenerateRequestDto,
    ) -> Result<TavernGenerateResultDto, ApplicationError> {
        {
            let mut active = self
                .active_generations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.insert(
                generation_id.clone(),
                ActiveTavernGeneration {
                    is_stream: should_stream,
                },
            );
        }

        if should_stream {
            let start_result = self
                .chat_completion_service
                .start_stream(generation_id.clone(), dto)
                .await;
            if let Err(err) = start_result {
                self.unregister_generation(&generation_id);
                return Err(err);
            }
            return Ok(TavernGenerateResultDto {
                generation_id: generation_id.clone(),
                streaming: true,
                stream_id: Some(generation_id),
                text: None,
            });
        }

        let registered = match self.generation_runtime.register_request(&generation_id) {
            Ok(reg) => reg,
            Err(err) => {
                self.unregister_generation(&generation_id);
                return Err(err);
            }
        };
        let response = self
            .chat_completion_service
            .generate_request(registered, dto)
            .await;
        self.unregister_generation(&generation_id);
        let value = response?;
        let text = extract_assistant_text_from_response(&value);
        Ok(TavernGenerateResultDto {
            generation_id,
            streaming: false,
            stream_id: None,
            text: Some(text),
        })
    }

    pub async fn stop_generation_by_id(
        &self,
        generation_id: &str,
    ) -> Result<TavernStopGenerationResultDto, ApplicationError> {
        let entry = {
            let mut active = self
                .active_generations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.remove(generation_id)
        };
        let mut stopped = Vec::new();
        if let Some(active_gen) = entry {
            if active_gen.is_stream {
                self.generation_runtime.close_stream(generation_id).await;
            } else {
                self.generation_runtime.cancel_request(generation_id);
            }
            stopped.push(generation_id.to_string());
        } else {
            // Also attempt direct cancel/close on runtime in case stream was already tracked there.
            self.generation_runtime.cancel_request(generation_id);
            self.generation_runtime.close_stream(generation_id).await;
        }
        Ok(TavernStopGenerationResultDto {
            stopped_ids: stopped,
        })
    }

    pub async fn stop_all_generation(
        &self,
    ) -> Result<TavernStopGenerationResultDto, ApplicationError> {
        let entries: Vec<(String, ActiveTavernGeneration)> = {
            let mut active = self
                .active_generations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.drain().collect()
        };
        let mut stopped_ids = Vec::with_capacity(entries.len());
        for (gen_id, active_gen) in entries {
            if active_gen.is_stream {
                self.generation_runtime.close_stream(&gen_id).await;
            } else {
                self.generation_runtime.cancel_request(&gen_id);
            }
            stopped_ids.push(gen_id);
        }
        Ok(TavernStopGenerationResultDto { stopped_ids })
    }

    fn unregister_generation(&self, generation_id: &str) {
        let mut active = self
            .active_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.remove(generation_id);
    }

    // =========================================================================
    // 6. Thin `SillyTavern.getContext()` Data Snapshot & Macro Substitution
    // =========================================================================

    pub async fn get_context_snapshot(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<TavernContextSnapshotDto, ApplicationError> {
        let (header, raw_messages) = if ctx.chat_ref.is_some() {
            self.load_raw_chat_records(ctx).await?
        } else {
            (None, Vec::new())
        };
        let chat: Vec<TavernChatMessageDto> = raw_messages
            .iter()
            .enumerate()
            .map(|(i, rec)| raw_record_to_tavern_message(i, rec, true))
            .collect();

        let all_chars = self.character_repository.find_all(true).await?;
        let character_id = ctx.character_name.as_deref().and_then(|target| {
            all_chars
                .iter()
                .position(|c| c.name == target || c.avatar == target)
        });
        let characters: Vec<Value> = all_chars
            .into_iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect();

        let global_variables = self.chat_state_service.get_global_variables().await?;
        let variables = match ctx.chat_ref.as_ref() {
            Some(_) => {
                self.get_variables(
                    ctx,
                    &TavernVariableOptionDto {
                        scope: TavernVariableScopeDto::Chat,
                        ..Default::default()
                    },
                )
                .await?
                .variables
            }
            None => Map::new(),
        };

        let chat_metadata = header
            .as_ref()
            .and_then(|h| h.get("chat_metadata"))
            .cloned()
            .unwrap_or_else(|| json!({}));

        let group_id = match &ctx.chat_ref {
            Some(AgentChatRef::Group { chat_id }) => Some(chat_id.clone()),
            _ => None,
        };
        let chat_id = match &ctx.chat_ref {
            Some(AgentChatRef::Character { file_name, .. }) => Some(file_name.clone()),
            Some(AgentChatRef::Group { chat_id }) => Some(chat_id.clone()),
            None => ctx.stable_chat_id.clone(),
        };

        Ok(TavernContextSnapshotDto {
            chat,
            characters,
            character_id,
            group_id,
            name1: ctx
                .user_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "User".to_string()),
            name2: ctx
                .character_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Assistant".to_string()),
            chat_id,
            chat_metadata,
            variables,
            global_variables,
        })
    }

    pub async fn substitute_params(
        &self,
        ctx: &TavernChatContextDto,
        text: &str,
    ) -> Result<String, ApplicationError> {
        let macros = self.build_macro_engine(ctx).await?;
        macros
            .render(text, MAX_EXPANDED_TEXT_BYTES)
            .map(std::borrow::Cow::into_owned)
            .map_err(ApplicationError::from)
    }

    // =========================================================================
    // 7. High-Frequency `triggerSlash(command)` Unified Rust Executor
    // =========================================================================

    pub async fn trigger_slash(
        &self,
        ctx: &TavernChatContextDto,
        command: &str,
    ) -> Result<TavernSlashExecuteResultDto, ApplicationError> {
        // Fail-fast parsing: any unsupported command or closure returns DomainError::Unsupported.
        let pipeline = parse_slash_pipeline(command)?;
        let mut pipe = String::new();
        let mut echoes = Vec::new();
        let mut mutated_chat = false;
        let mut mutated_variables = false;
        let mut mutated_world_info = false;
        let mut trigger_requested = false;
        let mut generated_text: Option<String> = None;
        let mut chat_variables: Option<Map<String, Value>> = None;
        let mut global_variables: Option<Map<String, Value>> = None;

        for stage in pipeline.stages {
            let arg = substitute_pipe(&stage.unnamed_arg, &pipe);
            let named = |k: &str| stage.named_args.get(k).map(|v| substitute_pipe(v, &pipe));

            match stage.kind {
                SlashCommandKind::Pass => {
                    pipe = arg;
                }
                SlashCommandKind::Return => {
                    pipe = arg;
                    break;
                }
                SlashCommandKind::Echo => {
                    echoes.push(arg.clone());
                    pipe = arg;
                }
                SlashCommandKind::Send => {
                    let created = self
                        .create_chat_messages(
                            ctx,
                            vec![TavernCreateChatMessageDto {
                                role: "user".to_string(),
                                name: named("name"),
                                message: arg.clone(),
                                is_hidden: false,
                                insert_at: named("at").and_then(|s| s.parse::<usize>().ok()),
                                extra: None,
                            }],
                        )
                        .await?;
                    mutated_chat = true;
                    pipe = created
                        .first()
                        .map(|m| m.message_id.to_string())
                        .unwrap_or_default();
                }
                SlashCommandKind::SendAs => {
                    let created = self
                        .create_chat_messages(
                            ctx,
                            vec![TavernCreateChatMessageDto {
                                role: "assistant".to_string(),
                                name: named("name"),
                                message: arg.clone(),
                                is_hidden: false,
                                insert_at: named("at").and_then(|s| s.parse::<usize>().ok()),
                                extra: None,
                            }],
                        )
                        .await?;
                    mutated_chat = true;
                    pipe = created
                        .first()
                        .map(|m| m.message_id.to_string())
                        .unwrap_or_default();
                }
                SlashCommandKind::Sys => {
                    let created = self
                        .create_chat_messages(
                            ctx,
                            vec![TavernCreateChatMessageDto {
                                role: "system".to_string(),
                                name: named("name"),
                                message: arg.clone(),
                                is_hidden: false,
                                insert_at: named("at").and_then(|s| s.parse::<usize>().ok()),
                                extra: None,
                            }],
                        )
                        .await?;
                    mutated_chat = true;
                    pipe = created
                        .first()
                        .map(|m| m.message_id.to_string())
                        .unwrap_or_default();
                }
                SlashCommandKind::Hide | SlashCommandKind::Unhide => {
                    let hide = stage.kind == SlashCommandKind::Hide;
                    let range = if arg.trim().is_empty() {
                        "last"
                    } else {
                        arg.trim()
                    };
                    let (_h, msgs) = self.load_raw_chat_records(ctx).await?;
                    let indices = parse_message_range(range, msgs.len())?;
                    let patches = indices
                        .into_iter()
                        .map(|id| TavernChatMessagePatchDto {
                            message_id: id,
                            message: None,
                            name: None,
                            role: None,
                            is_hidden: Some(hide),
                            swipe_id: None,
                            swipes: None,
                            extra: None,
                        })
                        .collect();
                    self.set_chat_messages(ctx, patches).await?;
                    mutated_chat = true;
                    pipe = String::new();
                }
                SlashCommandKind::Del => {
                    let (_h, msgs) = self.load_raw_chat_records(ctx).await?;
                    let count = arg.trim().parse::<usize>().unwrap_or(1);
                    let start = msgs.len().saturating_sub(count);
                    let ids: Vec<usize> = (start..msgs.len()).collect();
                    let removed = self.delete_chat_messages(ctx, ids).await?;
                    mutated_chat |= removed > 0;
                    pipe = removed.to_string();
                }
                SlashCommandKind::Trigger => {
                    trigger_requested = true;
                    pipe = arg;
                }
                SlashCommandKind::Abort => {
                    let res = self.stop_all_generation().await?;
                    pipe = res.stopped_ids.join(",");
                }
                SlashCommandKind::Gen => {
                    let res = self
                        .generate(
                            ctx,
                            TavernGenerateConfigDto {
                                user_input: (!arg.trim().is_empty()).then_some(arg),
                                should_stream: false,
                                ..Default::default()
                            },
                        )
                        .await?;
                    let text = res.text.unwrap_or_default();
                    generated_text = Some(text.clone());
                    pipe = text;
                }
                SlashCommandKind::GenRaw => {
                    let res = self
                        .generate_raw(
                            ctx,
                            TavernGenerateRawConfigDto {
                                user_input: (!arg.trim().is_empty()).then_some(arg),
                                should_stream: false,
                                ..Default::default()
                            },
                        )
                        .await?;
                    let text = res.text.unwrap_or_default();
                    generated_text = Some(text.clone());
                    pipe = text;
                }
                SlashCommandKind::SetVar | SlashCommandKind::SetGlobalVar => {
                    let scope = if stage.kind == SlashCommandKind::SetGlobalVar {
                        TavernVariableScopeDto::Global
                    } else {
                        TavernVariableScopeDto::Chat
                    };
                    let key = named("key").ok_or_else(|| {
                        ApplicationError::ValidationError(format!(
                            "/{} requires key=<name>",
                            stage.raw_name
                        ))
                    })?;
                    let val = parse_slash_scalar_or_json(&arg);
                    let res = self
                        .mutate_variables(
                            ctx,
                            &TavernVariableOptionDto {
                                scope,
                                ..Default::default()
                            },
                            move |mut vars| {
                                set_path_value(&mut vars, &key, val);
                                vars
                            },
                        )
                        .await?;
                    mutated_variables = true;
                    match scope {
                        TavernVariableScopeDto::Chat => chat_variables = Some(res.variables),
                        TavernVariableScopeDto::Global => global_variables = Some(res.variables),
                        _ => {}
                    }
                    pipe = arg;
                }
                SlashCommandKind::GetVar | SlashCommandKind::GetGlobalVar => {
                    let scope = if stage.kind == SlashCommandKind::GetGlobalVar {
                        TavernVariableScopeDto::Global
                    } else {
                        TavernVariableScopeDto::Chat
                    };
                    let key = named("key")
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| arg.trim().to_string());
                    let res = self
                        .get_variables(
                            ctx,
                            &TavernVariableOptionDto {
                                scope,
                                ..Default::default()
                            },
                        )
                        .await?;
                    pipe = get_path_value(&res.variables, &key)
                        .map(json_to_slash_string)
                        .unwrap_or_default();
                }
                SlashCommandKind::AddVar => {
                    let key = named("key").ok_or_else(|| {
                        ApplicationError::ValidationError("/addvar requires key=<name>".to_string())
                    })?;
                    let delta = parse_slash_scalar_or_json(&arg);
                    let res = self
                        .mutate_variables(
                            ctx,
                            &TavernVariableOptionDto {
                                scope: TavernVariableScopeDto::Chat,
                                ..Default::default()
                            },
                            |mut vars| {
                                let cur = get_path_value(&vars, &key).cloned();
                                let next = add_json_values(cur, delta);
                                set_path_value(&mut vars, &key, next);
                                vars
                            },
                        )
                        .await?;
                    mutated_variables = true;
                    pipe = get_path_value(&res.variables, &key)
                        .map(json_to_slash_string)
                        .unwrap_or_default();
                    chat_variables = Some(res.variables);
                }
                SlashCommandKind::IncVar | SlashCommandKind::DecVar => {
                    let key = named("key")
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| arg.trim().to_string());
                    let step = if stage.kind == SlashCommandKind::IncVar {
                        1.0
                    } else {
                        -1.0
                    };
                    let res = self
                        .mutate_variables(
                            ctx,
                            &TavernVariableOptionDto {
                                scope: TavernVariableScopeDto::Chat,
                                ..Default::default()
                            },
                            |mut vars| {
                                let cur = get_path_value(&vars, &key)
                                    .and_then(json_as_f64)
                                    .unwrap_or(0.0);
                                let next_num = cur + step;
                                let next_val = if next_num.fract() == 0.0 {
                                    Value::from(next_num as i64)
                                } else {
                                    Value::from(next_num)
                                };
                                set_path_value(&mut vars, &key, next_val);
                                vars
                            },
                        )
                        .await?;
                    mutated_variables = true;
                    pipe = get_path_value(&res.variables, &key)
                        .map(json_to_slash_string)
                        .unwrap_or_default();
                    chat_variables = Some(res.variables);
                }
                SlashCommandKind::FlushVar => {
                    let key = named("key")
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| arg.trim().to_string());
                    let res = self
                        .delete_variable(
                            ctx,
                            &key,
                            &TavernVariableOptionDto {
                                scope: TavernVariableScopeDto::Chat,
                                ..Default::default()
                            },
                        )
                        .await?;
                    mutated_variables = true;
                    chat_variables = Some(res.variables);
                    pipe = String::new();
                }
                SlashCommandKind::GetWi => {
                    let book = named("file").or_else(|| named("book")).ok_or_else(|| {
                        ApplicationError::ValidationError(
                            "/getwi requires file=<lorebook>".to_string(),
                        )
                    })?;
                    let field = named("field").unwrap_or_else(|| "content".to_string());
                    let entries = self.world_info_engine.list_entries(&book).await?;
                    let uid_target = arg.trim().parse::<i64>().ok();
                    let found = entries.into_iter().find(|e| {
                        uid_target.is_some_and(|u| e.uid == u)
                            || e.comment.eq_ignore_ascii_case(arg.trim())
                            || e.keys.iter().any(|k| k.eq_ignore_ascii_case(arg.trim()))
                    });
                    pipe = found
                        .map(|e| read_world_entry_field(&e, &field))
                        .unwrap_or_default();
                }
                SlashCommandKind::SetWi => {
                    let book = named("file").or_else(|| named("book")).ok_or_else(|| {
                        ApplicationError::ValidationError(
                            "/setwi requires file=<lorebook>".to_string(),
                        )
                    })?;
                    let uid = named("uid")
                        .and_then(|s| s.parse::<i64>().ok())
                        .ok_or_else(|| {
                            ApplicationError::ValidationError(
                                "/setwi requires uid=<number>".to_string(),
                            )
                        })?;
                    let field = named("field").unwrap_or_else(|| "content".to_string());
                    let mut entry = self
                        .world_info_engine
                        .get_entry(&book, uid)
                        .await?
                        .ok_or_else(|| {
                            ApplicationError::NotFound(format!(
                                "WorldInfo entry `{book}#{uid}` not found"
                            ))
                        })?;
                    apply_world_entry_field(&mut entry, &field, &arg)?;
                    self.world_info_engine.upsert_entry(&book, entry).await?;
                    mutated_world_info = true;
                    pipe = arg;
                }
                SlashCommandKind::FindEntry => {
                    let book = named("file").or_else(|| named("book")).ok_or_else(|| {
                        ApplicationError::ValidationError(
                            "/findentry requires file=<lorebook>".to_string(),
                        )
                    })?;
                    let field = named("field").unwrap_or_else(|| "key".to_string());
                    let needle = arg.trim().to_ascii_lowercase();
                    let entries = self.world_info_engine.list_entries(&book).await?;
                    let found = entries.into_iter().find(|e| match field.as_str() {
                        "comment" => e.comment.to_ascii_lowercase().contains(&needle),
                        "content" => e.content.to_ascii_lowercase().contains(&needle),
                        _ => e
                            .keys
                            .iter()
                            .any(|k| k.to_ascii_lowercase().contains(&needle)),
                    });
                    pipe = found.map(|e| e.uid.to_string()).unwrap_or_default();
                }
            }
        }

        Ok(TavernSlashExecuteResultDto {
            pipe,
            echoes,
            mutated_chat,
            mutated_variables,
            mutated_world_info,
            trigger_requested,
            generated_text,
            chat_variables,
            global_variables,
        })
    }

    // =========================================================================
    // Internal Helpers
    // =========================================================================

    async fn build_macro_engine(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<MacroEngine, ApplicationError> {
        let character = match ctx
            .character_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            Some(name) => {
                crate::services::prompt_template_service::load_optional_character(
                    self.character_repository.as_ref(),
                    name,
                )
                .await?
            }
            None => None,
        };
        let global_variables = self.chat_state_service.get_global_variables().await?;
        let local_variables = match ctx.chat_ref.as_ref() {
            Some(_) => {
                self.get_variables(
                    ctx,
                    &TavernVariableOptionDto {
                        scope: TavernVariableScopeDto::Chat,
                        ..Default::default()
                    },
                )
                .await?
                .variables
            }
            None => Map::new(),
        };

        Ok(MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name: ctx
                .user_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "User".to_string()),
            char_name: character
                .as_ref()
                .map(|c| c.name.clone())
                .or_else(|| ctx.character_name.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Assistant".to_string()),
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            local_variables,
            global_variables,
            ..Default::default()
        }))
    }

    async fn load_workspace_and_messages(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<(String, Option<Value>, Vec<Value>), ApplicationError> {
        let (workspace_key, header, messages) =
            self.load_workspace_header_and_messages(ctx).await?;
        let meta = header.and_then(|h| h.get("chat_metadata").cloned());
        Ok((workspace_key, meta, messages))
    }

    async fn load_workspace_header_and_messages(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<(String, Option<Value>, Vec<Value>), ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        let (header, messages) = self.load_raw_chat_records(ctx).await?;
        let stable_chat_id =
            resolve_stable_chat_id(&chat_ref, ctx.stable_chat_id.as_deref(), header.as_ref())?;
        let workspace_key = workspace_id_for_stable_chat_id(&chat_ref, &stable_chat_id)?;
        Ok((workspace_key, header, messages))
    }

    async fn load_raw_chat_records(
        &self,
        ctx: &TavernChatContextDto,
    ) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
        let chat_ref = require_chat_ref(ctx)?;
        load_chat_header_and_messages(
            &chat_ref,
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await
    }

    async fn commit_chat_records(
        &self,
        chat_ref: &AgentChatRef,
        header: Option<Value>,
        messages: &[Value],
    ) -> Result<(), ApplicationError> {
        let header_value = header.unwrap_or_else(|| {
            let char_name = match chat_ref {
                AgentChatRef::Character { character_id, .. } => character_id.as_str(),
                AgentChatRef::Group { .. } => "Group",
            };
            json!({
                "user_name": "User",
                "character_name": char_name,
                "chat_metadata": {
                    "integrity": Uuid::new_v4().to_string(),
                }
            })
        });

        let mut jsonl = Vec::new();
        serde_json::to_writer(&mut jsonl, &header_value).map_err(|err| {
            ApplicationError::InternalError(format!("Failed to serialize chat header: {err}"))
        })?;
        for msg in messages {
            jsonl.push(b'\n');
            serde_json::to_writer(&mut jsonl, msg).map_err(|err| {
                ApplicationError::InternalError(format!("Failed to serialize chat message: {err}"))
            })?;
        }

        let locator = match chat_ref {
            AgentChatRef::Character {
                character_id,
                file_name,
            } => ChatHistoryLocator::Character {
                character_id: character_id.clone(),
                file_name: file_name.clone(),
            },
            AgentChatRef::Group { chat_id } => ChatHistoryLocator::Group {
                chat_id: chat_id.clone(),
            },
        };

        let begin = self
            .chat_commit_service
            .begin(
                locator,
                ChatCommitOperation::Payload {
                    force: true,
                    cold_source: None,
                },
            )
            .await?;
        let total = jsonl.len() as u64;
        self.chat_commit_service
            .append(&begin.session_id, 0, &jsonl)
            .await?;
        self.chat_commit_service
            .finish(&begin.session_id, total, CurrentCommitReason::Mutation)
            .await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn world_info_repository(&self) -> &Arc<dyn WorldInfoRepository> {
        &self.world_info_repository
    }
}

fn require_chat_ref(ctx: &TavernChatContextDto) -> Result<AgentChatRef, ApplicationError> {
    ctx.chat_ref.clone().ok_or_else(|| {
        ApplicationError::ValidationError(
            "Active chatRef is required for chat-scoped TavernHelper operations".to_string(),
        )
    })
}

fn resolve_stable_chat_id(
    chat_ref: &AgentChatRef,
    explicit_stable_chat_id: Option<&str>,
    header: Option<&Value>,
) -> Result<String, ApplicationError> {
    if let Some(explicit) = explicit_stable_chat_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(explicit.to_owned());
    }
    match chat_ref {
        AgentChatRef::Group { chat_id } => {
            let trimmed = chat_id.trim();
            if trimmed.is_empty() {
                return Err(ApplicationError::ValidationError(
                    "Group chatRef.chatId is required to derive stableChatId".to_string(),
                ));
            }
            Ok(trimmed.to_owned())
        }
        AgentChatRef::Character {
            character_id,
            file_name,
        } => header
            .and_then(|h| h.pointer("/chat_metadata/integrity"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| {
                ApplicationError::ValidationError(format!(
                    "Character chat `{character_id}/{file_name}` is missing chat_metadata.integrity; pass stableChatId or initialize chat header integrity"
                ))
            }),
    }
}

fn resolve_target_swipe_id(
    message: &Value,
    option_swipe_id: Option<usize>,
    ctx_swipe_id: Option<usize>,
) -> usize {
    option_swipe_id
        .or(ctx_swipe_id)
        .or_else(|| {
            message
                .get("swipe_id")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
        })
        .unwrap_or(0)
}

fn resolve_up_to_index(message_id: Option<i64>, len: usize) -> Option<usize> {
    let idx = message_id?;
    if len == 0 {
        return None;
    }
    let resolved = if idx < 0 {
        (len as i64 + idx).max(0) as usize
    } else {
        (idx as usize).min(len - 1)
    };
    Some(resolved)
}

fn resolve_message_index(message_id: Option<i64>, len: usize) -> Result<usize, ApplicationError> {
    if len == 0 {
        return Err(ApplicationError::NotFound(
            "Chat has no messages".to_string(),
        ));
    }
    let idx = message_id.unwrap_or(-1);
    let resolved = if idx < 0 { len as i64 + idx } else { idx };
    if resolved < 0 || resolved as usize >= len {
        return Err(ApplicationError::NotFound(format!(
            "Message index {idx} out of bounds (len={len})"
        )));
    }
    Ok(resolved as usize)
}

fn parse_message_range(range: &str, len: usize) -> Result<Vec<usize>, ApplicationError> {
    let trimmed = range.trim();
    if len == 0 {
        return Ok(Vec::new());
    }
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok((0..len).collect());
    }
    if trimmed.eq_ignore_ascii_case("last") || trimmed == "-1" {
        return Ok(vec![len - 1]);
    }
    // Single negative or non-negative integer
    if let Ok(single) = trimmed.parse::<i64>() {
        let resolved = if single < 0 {
            len as i64 + single
        } else {
            single
        };
        if resolved < 0 || resolved as usize >= len {
            return Ok(Vec::new());
        }
        return Ok(vec![resolved as usize]);
    }
    // Range `start-end` (supports negative endpoints like `0--1` or `-3--1`)
    let split_pos = trimmed
        .char_indices()
        .skip(1)
        .find(|(_, ch)| *ch == '-')
        .map(|(i, _)| i);
    if let Some(pos) = split_pos {
        let start_str = trimmed[..pos].trim();
        let end_str = trimmed[pos + 1..].trim();
        let start_raw = start_str.parse::<i64>().map_err(|_| {
            ApplicationError::ValidationError(format!("Invalid message range `{range}`"))
        })?;
        let end_raw = end_str.parse::<i64>().map_err(|_| {
            ApplicationError::ValidationError(format!("Invalid message range `{range}`"))
        })?;
        let start = if start_raw < 0 {
            (len as i64 + start_raw).max(0) as usize
        } else {
            start_raw as usize
        };
        let end = if end_raw < 0 {
            (len as i64 + end_raw).max(0) as usize
        } else {
            (end_raw as usize).min(len - 1)
        };
        if start > end || start >= len {
            return Ok(Vec::new());
        }
        return Ok((start..=end).collect());
    }
    Err(ApplicationError::ValidationError(format!(
        "Invalid message range `{range}`"
    )))
}

fn raw_record_to_tavern_message(
    index: usize,
    record: &Value,
    include_swipes: bool,
) -> TavernChatMessageDto {
    let is_user = record
        .get("is_user")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_system = record
        .get("is_system")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let role = record
        .get("role")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if is_user {
                "user".to_string()
            } else if is_system {
                "system".to_string()
            } else {
                "assistant".to_string()
            }
        });
    let message = record
        .get("mes")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let swipe_id = record
        .get("swipe_id")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let swipes = if include_swipes {
        record.get("swipes").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
    } else {
        None
    };

    TavernChatMessageDto {
        message_id: index,
        name: record
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        role,
        is_user,
        is_system,
        is_hidden: is_system,
        message,
        swipe_id,
        swipes,
        extra: record.get("extra").cloned(),
    }
}

fn deep_merge_objects(target: &mut Map<String, Value>, patch: Map<String, Value>) {
    for (key, value) in patch {
        match (target.get_mut(&key), value) {
            (Some(Value::Object(dst)), Value::Object(src)) => deep_merge_objects(dst, src),
            (_, next) => {
                target.insert(key, next);
            }
        }
    }
}

fn parse_slash_scalar_or_json(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Value::String(String::new());
    }
    if trimmed == "true" {
        return Value::Bool(true);
    }
    if trimmed == "false" {
        return Value::Bool(false);
    }
    if trimmed == "null" {
        return Value::Null;
    }
    if let Ok(int_val) = trimmed.parse::<i64>() {
        return Value::from(int_val);
    }
    if let Ok(float_val) = trimmed.parse::<f64>()
        && float_val.is_finite()
    {
        return Value::from(float_val);
    }
    if ((trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        return parsed;
    }
    Value::String(raw.to_string())
}

fn json_to_slash_string(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn json_as_f64(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn add_json_values(current: Option<Value>, delta: Value) -> Value {
    match (current, delta) {
        (None, d) | (Some(Value::Null), d) => d,
        (Some(Value::Array(mut arr)), d) => {
            arr.push(d);
            Value::Array(arr)
        }
        (Some(cur), d) => {
            if let (Some(a), Some(b)) = (json_as_f64(&cur), json_as_f64(&d)) {
                let sum = a + b;
                if sum.fract() == 0.0 {
                    Value::from(sum as i64)
                } else {
                    Value::from(sum)
                }
            } else {
                Value::String(format!(
                    "{}{}",
                    json_to_slash_string(&cur),
                    json_to_slash_string(&d)
                ))
            }
        }
    }
}

fn read_world_entry_field(entry: &WorldEntry, field: &str) -> String {
    match field.to_ascii_lowercase().as_str() {
        "content" => entry.content.clone(),
        "comment" => entry.comment.clone(),
        "key" | "keys" => entry.keys.join(", "),
        "keysecondary" => entry.secondary_keys.join(", "),
        "disable" | "disabled" => entry.disabled.to_string(),
        "constant" => entry.constant.to_string(),
        "order" => entry.display_order.to_string(),
        "depth" => entry.depth.to_string(),
        "uid" => entry.uid.to_string(),
        _ => entry.content.clone(),
    }
}

fn apply_world_entry_field(
    entry: &mut WorldEntry,
    field: &str,
    value: &str,
) -> Result<(), ApplicationError> {
    match field.to_ascii_lowercase().as_str() {
        "content" => entry.content = value.to_string(),
        "comment" => entry.comment = value.to_string(),
        "key" | "keys" => {
            entry.keys = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        "keysecondary" => {
            entry.secondary_keys = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        "disable" | "disabled" => {
            entry.disabled = matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1");
        }
        "constant" => {
            entry.constant = matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "1");
        }
        "order" => {
            entry.display_order = value.trim().parse::<i64>().map_err(|_| {
                ApplicationError::ValidationError(format!("Invalid order value `{value}`"))
            })?;
        }
        "depth" => {
            entry.depth = value.trim().parse::<i32>().map_err(|_| {
                ApplicationError::ValidationError(format!("Invalid depth value `{value}`"))
            })?;
        }
        other => {
            return Err(ApplicationError::ValidationError(format!(
                "Unsupported /setwi field `{other}`"
            )));
        }
    }
    Ok(())
}

fn extract_assistant_text_from_response(value: &Value) -> String {
    if let Some(content) = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    {
        return content.to_string();
    }
    if let Some(text) = value.pointer("/content/0/text").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(text) = value
        .pointer("/candidates/0/content/parts/0/text")
        .and_then(Value::as_str)
    {
        return text.to_string();
    }
    value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}
