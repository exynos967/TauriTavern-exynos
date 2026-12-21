use serde_json::{Map, Value, json};
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernGenerateConfigDto, TavernGenerateRawConfigDto,
    TavernGenerateResultDto, TavernStopGenerationResultDto,
};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::settings::revision::GlobalVariablesUpdate;
use uuid::Uuid;

use crate::dto::chat_completion_dto::ChatCompletionGenerateRequestDto;
use crate::errors::ApplicationError;
use crate::services::context_compiler_service::{CompileChatContextRequest, CompiledContext};
use crate::services::prompt_template_service::{
    character_scope_lock_key, chat_scope_lock_key, current_host_variable_revision,
    global_scope_lock_key, lock_host_variable_scopes, preset_scope_lock_key,
};

use super::{TavernHelperService, require_chat_ref, resolve_stable_chat_id};

/// Uncommitted generation compilation result returned by `prepare_generate` so callers can
/// perform endpoint authorization BEFORE persisting any variable/state side effects (P1-R3-11).
pub struct PreparedTavernGeneration {
    pub generation_id: String,
    pub should_stream: bool,
    pub request_dto: ChatCompletionGenerateRequestDto,
    stable_chat_id: String,
    base_clock: u64,
    compiled: CompiledContext,
}

#[derive(Debug)]
pub(super) struct ActiveTavernGeneration {
    pub(super) is_stream: bool,
    pub(super) cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
}

impl TavernHelperService {
    // =========================================================================
    // 5. Concurrent Streaming Generation & Immediate Cancellation
    // =========================================================================

    pub async fn prepare_generate(
        &self,
        ctx: &TavernChatContextDto,
        config: TavernGenerateConfigDto,
    ) -> Result<PreparedTavernGeneration, ApplicationError> {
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
        let explicit_preset = config
            .preset_name
            .as_deref()
            .or(ctx.preset_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let (_resolved_chat_key, char_stem, frozen_preset) = self
            .context_compiler
            .resolve_compile_scope_lock_identities(
                &chat_ref,
                Some(&stable_chat_id),
                ctx.character_id.as_deref(),
                ctx.character_name.as_deref(),
                explicit_preset.as_deref(),
                config.inline_preset.as_ref(),
            )
            .await?;
        let compile_preset_name = if config.inline_preset.is_none() && explicit_preset.is_none() {
            // Freeze EVERY resolved preset (including `Default`) into the compile request so
            // `compile_chat_context` NEVER re-reads active settings after lock acquisition (P1-R6-05).
            frozen_preset.clone()
        } else {
            explicit_preset
        };
        let compile_character_id = ctx
            .character_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| char_stem.clone());

        // Acquire canonical cross-service scope locks BEFORE capturing `base_clock` and reading
        // variables/history inside `compile_chat_context`, then release before endpoint
        // authorization (P1-R5-05).
        let mut pre_lock_keys = vec![
            chat_scope_lock_key(&stable_chat_id),
            global_scope_lock_key(),
        ];
        if let Some(ref stem) = char_stem {
            pre_lock_keys.push(character_scope_lock_key(stem));
        }
        if let Some(ref preset) = frozen_preset {
            pre_lock_keys.push(preset_scope_lock_key(preset));
        }
        let compile_guards = lock_host_variable_scopes(&pre_lock_keys).await;
        let base_clock = current_host_variable_revision();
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
                stable_chat_id: stable_chat_id.clone(),
                generation_type: "quiet".to_string(),
                preset_name: compile_preset_name,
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
                active_character_name: None,
                group_member_names: Vec::new(),
                quiet_prompt: None,
                quiet_image: None,
                impersonate_prompt: None,
                continue_mode: false,
                character_id: compile_character_id,
            })
            .await?;
        drop(compile_guards);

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

        let mut request_dto = compiled.to_chat_completion_request_dto(config.should_stream)?;
        if !request_dto.payload.contains_key("chat_completion_source") {
            request_dto.payload.insert(
                "chat_completion_source".to_string(),
                Value::String("openai".to_string()),
            );
        }
        if !request_dto.payload.contains_key("model")
            && let Some(model_id) = requested_model_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        {
            request_dto
                .payload
                .insert("model".to_string(), Value::String(model_id.to_string()));
        }
        request_dto
            .payload
            .insert("quiet".to_string(), Value::Bool(true));

        Ok(PreparedTavernGeneration {
            generation_id,
            should_stream: config.should_stream,
            request_dto,
            stable_chat_id,
            base_clock,
            compiled,
        })
    }

    /// Commits compiled variable/state side effects under cross-service scope locks and executes
    /// the prepared generation. Called AFTER endpoint authorization succeeds (P1-R3-11, P1-R4-06).
    pub async fn commit_and_execute_prepared_generation(
        &self,
        prepared: PreparedTavernGeneration,
    ) -> Result<TavernGenerateResultDto, ApplicationError> {
        let chat_key = prepared.stable_chat_id.trim();
        let chat_scope_key = if chat_key.is_empty() {
            String::new()
        } else if prepared.compiled.is_live_tail_bound {
            format!("chat:{chat_key}")
        } else if let Some(binding) = prepared
            .compiled
            .state_binding
            .as_ref()
            .filter(|b| b.bind_chat_state_pointer)
        {
            format!(
                "chat:{chat_key}:floor:{}:{}",
                binding.message_index, binding.swipe_id
            )
        } else {
            String::new()
        };
        let msg_scope_key = if let (Some(_), Some(binding)) = (
            &prepared.compiled.next_message_variables,
            &prepared.compiled.state_binding,
        ) && !chat_key.is_empty()
        {
            format!(
                "message:{chat_key}:{}:{}",
                binding.message_index, binding.swipe_id
            )
        } else {
            String::new()
        };

        let mut lock_keys = Vec::new();
        if !chat_key.is_empty() && (!chat_scope_key.is_empty() || !msg_scope_key.is_empty()) {
            lock_keys.push(chat_scope_lock_key(chat_key));
        }
        if !prepared.compiled.next_global_variable_ops.is_empty() {
            lock_keys.push(global_scope_lock_key());
        }
        if let Some((ref stem, _)) = prepared.compiled.next_character_variables {
            lock_keys.push(character_scope_lock_key(stem));
        }
        if let Some((ref preset_name, _)) = prepared.compiled.next_preset_variables {
            lock_keys.push(preset_scope_lock_key(preset_name));
        }
        let _scope_guards = lock_host_variable_scopes(&lock_keys).await;

        // Verify no mutated scope was concurrently modified between `prepare_generate` and
        // post-authorization commit (prevents stale compiled snapshots clobbering newer writes, P1-R4-06).
        let chat_state_mutated = prepared.compiled.next_variables
            != prepared.compiled.effective_state.variables
            || prepared.compiled.next_scene_working_set
                != prepared.compiled.effective_state.scene_working_set;
        let mut mutated_scope_keys = Vec::new();
        if chat_state_mutated && !chat_scope_key.is_empty() {
            mutated_scope_keys.push(chat_scope_key.clone());
        }
        if prepared.compiled.next_message_variables.is_some() && !msg_scope_key.is_empty() {
            mutated_scope_keys.push(msg_scope_key.clone());
        }
        if !prepared.compiled.next_global_variable_ops.is_empty() {
            mutated_scope_keys.push("global".to_string());
        }
        if let Some((ref stem, _)) = prepared.compiled.next_character_variables {
            mutated_scope_keys.push(format!("character:{stem}"));
        }
        if let Some((ref preset_name, _)) = prepared.compiled.next_preset_variables {
            mutated_scope_keys.push(format!("preset:{preset_name}"));
        }
        for scope_key in &mutated_scope_keys {
            let current_rev = self.current_scope_revision(scope_key);
            if current_rev > prepared.base_clock {
                return Err(ApplicationError::Conflict(format!(
                    "Variable scope `{scope_key}` changed while generation authorization was pending (prepared clock {}, current revision {current_rev})",
                    prepared.base_clock
                )));
            }
        }

        let global_update = (!prepared.compiled.next_global_variable_ops.is_empty()).then(|| {
            GlobalVariablesUpdate::Patch(prepared.compiled.next_global_variable_ops.clone())
        });
        let commit_outcome = self
            .chat_state_service
            .commit_compiled_context_state(
                prepared.compiled.state_binding.clone(),
                &prepared.compiled.effective_state,
                prepared.compiled.next_variables.clone(),
                prepared.compiled.next_scene_working_set.clone(),
                global_update,
            )
            .await?;

        // Advance SQLite-committed scope revisions IMMEDIATELY before persisting auxiliary
        // character/preset variables so a partial auxiliary failure can NEVER leave SQLite-committed
        // chat/message/global state with a stale revision (P1-R5-05).
        let mut committed_scopes = Vec::new();
        if commit_outcome.state.is_some() && !chat_scope_key.is_empty() {
            let rev = self.advance_scope_revision(&chat_scope_key);
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "chat".to_string(),
                scope_key: chat_scope_key,
                revision: rev,
                variables: prepared.compiled.next_variables.clone(),
                resolved_message_id: prepared
                    .compiled
                    .state_binding
                    .as_ref()
                    .map(|b| b.message_index),
                resolved_swipe_id: prepared.compiled.state_binding.as_ref().map(|b| b.swipe_id),
            });
        }
        if let (Some(msg_vars), Some(binding)) = (
            &prepared.compiled.next_message_variables,
            &prepared.compiled.state_binding,
        ) && !msg_scope_key.is_empty()
        {
            let rev = self.advance_scope_revision(&msg_scope_key);
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "message".to_string(),
                scope_key: msg_scope_key,
                revision: rev,
                variables: msg_vars.clone(),
                resolved_message_id: Some(binding.message_index),
                resolved_swipe_id: Some(binding.swipe_id),
            });
        }
        if let Some(ref globals) = commit_outcome.global_variables {
            let rev = self.advance_scope_revision("global");
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "global".to_string(),
                scope_key: "global".to_string(),
                revision: rev,
                variables: globals.clone(),
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
        }
        let aux_committed = self
            .context_compiler
            .persist_auxiliary_variable_mutations(&prepared.compiled)
            .await?;
        committed_scopes.extend(aux_committed);
        drop(_scope_guards);

        let mut result = self
            .execute_prepared_generation(
                prepared.generation_id,
                prepared.should_stream,
                prepared.request_dto,
            )
            .await?;
        result.committed_scopes = committed_scopes;
        result.settings_revision_transition = commit_outcome.settings_revision_transition;
        Ok(result)
    }

    pub async fn generate(
        &self,
        ctx: &TavernChatContextDto,
        config: TavernGenerateConfigDto,
    ) -> Result<TavernGenerateResultDto, ApplicationError> {
        let prepared = self.prepare_generate(ctx, config).await?;
        self.commit_and_execute_prepared_generation(prepared).await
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
            ChatCompletionGenerateRequestDto::from_payload(payload),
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
                    cancel_tx: None,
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
                committed_scopes: Vec::new(),
                settings_revision_transition: None,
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
            committed_scopes: Vec::new(),
            settings_revision_transition: None,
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
            if let Some(tx) = active_gen.cancel_tx {
                let _ = tx.send(true);
            }
            if active_gen.is_stream {
                self.generation_runtime.close_stream(generation_id).await;
            } else {
                self.generation_runtime.cancel_request(generation_id);
            }
            stopped.push(generation_id.to_string());
        } else {
            // Also attempt direct cancel/close on runtime in case stream was already tracked there.
            let cancelled_req = self.generation_runtime.cancel_request(generation_id);
            let closed_stream = self.generation_runtime.close_stream(generation_id).await;
            if cancelled_req || closed_stream {
                stopped.push(generation_id.to_string());
            }
        }
        Ok(TavernStopGenerationResultDto {
            stopped_ids: stopped,
        })
    }

    /// Registers an externally started generation stream with a cancellation watch channel so
    /// `stop_generation_by_id`, `stop_all_generation`, and Slash `/abort` share one coordinator.
    pub fn register_external_stream_with_cancel(
        &self,
        stream_id: &str,
    ) -> tokio::sync::watch::Receiver<bool> {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let trimmed = stream_id.trim();
        if !trimmed.is_empty() {
            let mut active = self
                .active_generations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(prev) = active.insert(
                trimmed.to_string(),
                ActiveTavernGeneration {
                    is_stream: true,
                    cancel_tx: Some(tx),
                },
            ) && let Some(prev_tx) = prev.cancel_tx
            {
                let _ = prev_tx.send(true);
            }
        }
        rx
    }

    /// Registers an externally started generation stream (e.g. Native Shell's compiled chat
    /// stream) so `stop_generation_by_id` and `stop_all_generation` / `/stop` cancel it too.
    pub fn register_external_stream(&self, stream_id: &str) {
        let trimmed = stream_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut active = self
            .active_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.insert(
            trimmed.to_string(),
            ActiveTavernGeneration {
                is_stream: true,
                cancel_tx: None,
            },
        );
    }

    pub fn unregister_external_stream(&self, stream_id: &str) {
        self.unregister_generation(stream_id.trim());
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
            if let Some(tx) = active_gen.cancel_tx {
                let _ = tx.send(true);
            }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Map, Value};
    use tokio::sync::watch;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::tavern_helper::TavernChatContextDto;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::agent::AgentChatRef;
    use tt_domain::models::character::Character;
    use tt_domain::models::chat::{Chat, ChatMessage};
    use tt_domain::models::chat_state::ChatStateVersion;
    use tt_domain::models::llm_connection::{
        LlmConnectionDefinition, LlmConnectionId, LlmConnectionSummary,
    };
    use tt_domain::models::persona::Personas;
    use tt_domain::models::preset::PresetType;
    use tt_domain::models::script::{ScriptButton, ScriptKey, ScriptRecord, ScriptScopeKind};
    use tt_domain::models::secret::Secrets;
    use tt_domain::models::settings::revision::{
        GlobalVariablesUpdate, SettingsRevisionTransition, UserSettingsRevision,
    };
    use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};
    use tt_ports::avatar_images::ImageCrop;
    use tt_ports::byte_reader::ByteReader;
    use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
    use tt_ports::prompt_template::{
        PromptTemplateEvalOutput, PromptTemplateEvalRequest, PromptTemplateEvaluator,
        PromptTemplateHost,
    };
    use tt_ports::repositories::character_repository::{
        CharacterChat, CharacterCreateResult, CharacterRepository,
    };
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository, ChatCommitTarget, ChatSwipeSource,
    };
    use tt_ports::repositories::chat_completion_repository::{
        ChatCompletionApiConfig, ChatCompletionRepository,
        ChatCompletionRepositoryGenerateResponse, ChatCompletionSource, ChatCompletionStreamDelta,
        ChatCompletionWireCodec, ChatCompletionWirePayloadRequest, EncodedWirePayload,
        GenerationCall, WireRequest,
    };
    use tt_ports::repositories::chat_repository::{
        CharacterChatIdentity, ChatBackupCatalogEntry, ChatMessageSearchHit,
        ChatMessageSearchQuery, ChatMessagesReadResult, ChatPayloadChunk, ChatPayloadCursor,
        ChatPayloadTail, ChatRepository, ChatSearchResult, FindLastMessageQuery,
        LocatedChatMessage, PinnedCharacterChat, PinnedGroupChat,
    };
    use tt_ports::repositories::chat_state_repository::{
        AtomicOutputSideEffectCommit, AtomicOutputSideEffectOutcome, ChatStateBinding,
        ChatStateCommitOutcome, ChatStateRepository, OutputSideEffectRecord,
    };
    use tt_ports::repositories::group_chat_repository::GroupChatRepository;
    use tt_ports::repositories::llm_connection_repository::LlmConnectionRepository;
    use tt_ports::repositories::preset_repository::PresetRepository;
    use tt_ports::repositories::prompt_cache_repository::{
        PromptCacheKey, PromptCacheRepository, PromptDigestSnapshot,
    };
    use tt_ports::repositories::script_repository::{
        ScriptDataMutator, ScriptRepository, ScriptScopeSnapshot,
    };
    use tt_ports::repositories::secret_repository::SecretRepository;
    use tt_ports::repositories::settings_repository::{
        PresetsSettingsSnapshot, SettingsAggregateSignature, SettingsCommitResult,
        SettingsRepository, StoredUserSettings,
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

    use super::TavernHelperService;
    use crate::services::chat_commit_service::ChatCommitService;
    use crate::services::chat_completion_service::ChatCompletionService;
    use crate::services::chat_history_coordinator::ChatHistoryCoordinator;
    use crate::services::chat_state_service::ChatStateService;
    use crate::services::context_compiler_service::ContextCompilerService;
    use crate::services::embedding_service::EmbeddingService;
    use crate::services::generation_runtime::GenerationRuntime;
    use crate::services::llm_connection_service::LlmConnectionService;
    use crate::services::prompt_template_service::PromptTemplateService;
    use crate::services::regex_service::RegexService;
    use crate::services::tokenization_service::TokenizationService;
    use crate::services::world_info_engine_service::WorldInfoEngineService;

    struct NoopDeps;

    #[async_trait]
    impl ChatStateRepository for NoopDeps {
        async fn get_state(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<ChatStateVersion>, DomainError> {
            unimplemented!()
        }
        async fn list_states(&self, _: &str) -> Result<Vec<ChatStateVersion>, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn update_output_side_effect_pending_aux(
            &self,
            _: &str,
            _: &str,
            _: Option<String>,
        ) -> Result<(), DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn prune_unreachable_states(
            &self,
            _: &str,
            _: &BTreeSet<String>,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn prune_unreachable_states_for_chat(
            &self,
            _: &AgentChatRef,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn delete_workspace_states(&self, _: &str) -> Result<usize, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl WorldInfoRepository for NoopDeps {
        async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            unimplemented!()
        }
        async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
            unimplemented!()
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
        async fn import_world_info(
            &self,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            unimplemented!()
        }
        async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
            unimplemented!()
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            unimplemented!()
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            unimplemented!()
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
        async fn delete_world_info(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn list_entries(&self, _: &str) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn list_entries_for_books(
            &self,
            _: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn get_entry(&self, _: &str, _: i64) -> Result<Option<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn upsert_entry(&self, _: &str, _: WorldEntry) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn upsert_entries_batch(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn replace_book_entries(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn list_book_edges(&self, _: &str) -> Result<Vec<WorldEdge>, DomainError> {
            unimplemented!()
        }
        async fn list_edges_for_entries(
            &self,
            _: &[(String, i64)],
            _: &[String],
            _: usize,
        ) -> Result<Vec<WorldEdge>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl VectorRepository for NoopDeps {
        async fn list_hashes(&self, _: &VectorScope) -> Result<Vec<i64>, DomainError> {
            unimplemented!()
        }
        async fn upsert(&self, _: &VectorScope, _: Vec<VectorRecord>) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_hashes(&self, _: &VectorScope, _: &[i64]) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn query(
            &self,
            _: &VectorScope,
            _: Vec<f32>,
            _: usize,
        ) -> Result<Vec<VectorMatch>, DomainError> {
            unimplemented!()
        }
        async fn purge_collection(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn purge_all(&self) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl RemoteEmbeddingRepository for NoopDeps {
        async fn embed(
            &self,
            _: RemoteEmbeddingRequest,
        ) -> Result<RemoteEmbeddingBatch, DomainError> {
            unimplemented!()
        }
        async fn list_models(&self, _: RemoteEmbeddingCatalog) -> Result<Vec<Value>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl LocalEmbeddingRepository for NoopDeps {
        async fn embed(&self, _: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SecretRepository for NoopDeps {
        async fn save(&self, _: &Secrets) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load(&self) -> Result<Secrets, DomainError> {
            unimplemented!()
        }
        async fn write_secret(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn read_secret(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Option<String>, DomainError> {
            unimplemented!()
        }
        async fn delete_secret(&self, _: &str, _: Option<&str>) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rotate_secret(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename_secret(&self, _: &str, _: &str, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl TokenizerRepository for NoopDeps {
        async fn ensure_model_ready(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        fn encode(&self, _: &str, _: &str) -> Result<Vec<u32>, DomainError> {
            unimplemented!()
        }
        fn decode(&self, _: &str, _: &[u32]) -> Result<String, DomainError> {
            unimplemented!()
        }
        fn estimate_messages(
            &self,
            _: &str,
            _: &[&[Value]],
        ) -> Result<Estimated<Vec<usize>>, DomainError> {
            unimplemented!()
        }
        fn estimate_text(&self, _: &str, _: &str) -> Result<Estimated<usize>, DomainError> {
            unimplemented!()
        }
        fn estimate_text_prefixes(
            &self,
            _: &str,
            _: &str,
            _: &[String],
            _: Option<usize>,
        ) -> Result<Estimated<Vec<usize>>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ChatRepository for NoopDeps {
        async fn save(&self, _: &Chat) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn get_chat(&self, _: &str, _: &str) -> Result<Chat, DomainError> {
            unimplemented!()
        }
        async fn delete_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn list_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn list_recent_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
            _: usize,
            _: &[PinnedCharacterChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn backup_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn backup_chat_automatic(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn list_chat_backup_catalog(
            &self,
        ) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn get_chat_payload(&self, _: &str, _: &str) -> Result<Vec<Value>, DomainError> {
            unimplemented!()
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
            unimplemented!()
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
            unimplemented!()
        }
        async fn list_character_chat_identities(
            &self,
            _: &str,
        ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
            unimplemented!()
        }
        async fn has_character_chat_with_integrity(
            &self,
            _: &str,
            _: &str,
        ) -> Result<bool, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn find_last_character_chat_message(
            &self,
            _: &str,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn search_character_chat_messages(
            &self,
            _: &str,
            _: &str,
            _: ChatMessageSearchQuery,
        ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl GroupChatRepository for NoopDeps {
        async fn list_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn list_recent_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
            _: usize,
            _: &[PinnedGroupChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn search_group_chats(
            &self,
            _: &str,
            _: Option<&[String]>,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_payload_tail_lines(
            &self,
            _: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn delete_group_chat_payload(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn update_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename_group_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn list_group_chat_store_keys(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn find_last_group_chat_message(
            &self,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn search_group_chat_messages(
            &self,
            _: &str,
            _: ChatMessageSearchQuery,
        ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ChatCommitRepository for NoopDeps {
        async fn open_payload_jsonl(
            &self,
            _: ChatCommitTarget,
        ) -> Result<Box<dyn ByteReader>, DomainError> {
            unimplemented!()
        }
        async fn open_payload_json(
            &self,
            _: ChatCommitTarget,
        ) -> Result<Box<dyn ByteReader>, DomainError> {
            unimplemented!()
        }
        async fn open_swipe_source(
            &self,
            _: ChatCommitTarget,
        ) -> Result<Arc<dyn ChatSwipeSource>, DomainError> {
            unimplemented!()
        }
        async fn begin(
            &self,
            _: ChatCommitTarget,
            _: ChatCommitOperation,
        ) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish(
            &self,
            _: &str,
            _: u64,
        ) -> Result<
            (
                ChatCommitTarget,
                Option<tt_contracts::chat::ChatVariableProjection>,
            ),
            DomainError,
        > {
            unimplemented!()
        }
        async fn abort(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl CharacterRepository for NoopDeps {
        async fn find_by_name(&self, _: &str) -> Result<Character, DomainError> {
            unimplemented!()
        }
        async fn find_all(&self, _: bool) -> Result<Vec<Character>, DomainError> {
            unimplemented!()
        }
        async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn delete(&self, _: &str, _: bool) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn write_character_card_json(
            &self,
            _: &str,
            _: &str,
            _: Option<&Path>,
            _: Option<ImageCrop>,
        ) -> Result<Character, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn clear_cache(&self) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl PresetRepository for NoopDeps {
        async fn save_preset(
            &self,
            _: &str,
            _: &PresetType,
            _: JsonDocument,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_preset(&self, _: &str, _: &PresetType) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn preset_exists(&self, _: &str, _: &PresetType) -> Result<bool, DomainError> {
            unimplemented!()
        }
        async fn get_preset(
            &self,
            _: &str,
            _: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            unimplemented!()
        }
        async fn get_default_preset(
            &self,
            _: &str,
            _: &PresetType,
        ) -> Result<Option<JsonDocument>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ScriptRepository for NoopDeps {
        async fn list_by_scope(
            &self,
            _: ScriptScopeKind,
            _: &str,
        ) -> Result<Vec<ScriptRecord>, DomainError> {
            unimplemented!()
        }
        async fn get(&self, _: &ScriptKey) -> Result<Option<ScriptRecord>, DomainError> {
            unimplemented!()
        }
        async fn upsert(&self, _: ScriptRecord) -> Result<ScriptRecord, DomainError> {
            unimplemented!()
        }
        async fn replace_scope_with_data_guard(
            &self,
            _: ScriptScopeKind,
            _: &str,
            _: Vec<ScriptRecord>,
            _: Option<&str>,
        ) -> Result<Vec<ScriptRecord>, DomainError> {
            unimplemented!()
        }
        async fn snapshot_scope(
            &self,
            _: ScriptScopeKind,
            _: &str,
        ) -> Result<ScriptScopeSnapshot, DomainError> {
            unimplemented!()
        }
        async fn restore_scope_snapshot(
            &self,
            _: ScriptScopeKind,
            _: &str,
            _: ScriptScopeSnapshot,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn seed_scope_once(
            &self,
            _: ScriptScopeKind,
            _: &str,
            _: Vec<ScriptRecord>,
        ) -> Result<Vec<ScriptRecord>, DomainError> {
            unimplemented!()
        }
        async fn is_scope_seeded(&self, _: ScriptScopeKind, _: &str) -> Result<bool, DomainError> {
            unimplemented!()
        }
        async fn clear_scope_seed_state(
            &self,
            _: ScriptScopeKind,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_scope(&self, _: ScriptScopeKind, _: &str) -> Result<usize, DomainError> {
            unimplemented!()
        }
        async fn rename_scope_owner(
            &self,
            _: ScriptScopeKind,
            _: &str,
            _: &str,
        ) -> Result<usize, DomainError> {
            unimplemented!()
        }
        async fn delete(&self, _: &ScriptKey) -> Result<usize, DomainError> {
            unimplemented!()
        }
        async fn approve(&self, _: &ScriptKey, _: &str) -> Result<ScriptRecord, DomainError> {
            unimplemented!()
        }
        async fn revoke_approval(&self, _: &ScriptKey) -> Result<ScriptRecord, DomainError> {
            unimplemented!()
        }
        async fn update_buttons(
            &self,
            _: &ScriptKey,
            _: Vec<ScriptButton>,
        ) -> Result<ScriptRecord, DomainError> {
            unimplemented!()
        }
        async fn get_data(&self, _: &ScriptKey) -> Result<Option<Map<String, Value>>, DomainError> {
            unimplemented!()
        }
        async fn mutate_data(
            &self,
            _: &ScriptKey,
            _: ScriptDataMutator,
        ) -> Result<Option<Map<String, Value>>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl SettingsRepository for NoopDeps {
        async fn save_tauritavern_settings(
            &self,
            _: &TauriTavernSettings,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
            unimplemented!()
        }
        async fn reset_tauritavern_settings(
            &self,
            _: ChatBackupSettings,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn save_user_settings(&self, _: JsonDocument) -> Result<Personas, DomainError> {
            unimplemented!()
        }
        async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
            unimplemented!()
        }
        async fn reset_user_settings(&self, _: &[String]) -> Result<(), DomainError> {
            unimplemented!()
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
            unimplemented!()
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
            unimplemented!()
        }
        async fn get_moving_ui_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_quick_reply_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_instruct_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_context_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_sysprompt_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_reasoning_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            unimplemented!()
        }
        async fn get_koboldai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            unimplemented!()
        }
        async fn get_novelai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            unimplemented!()
        }
        async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            unimplemented!()
        }
        async fn get_textgen_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            unimplemented!()
        }
        async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError> {
            unimplemented!()
        }
        async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn update_global_worldbooks(
            &self,
            _: Vec<String>,
        ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl LlmConnectionRepository for NoopDeps {
        async fn list_connections(&self) -> Result<Vec<LlmConnectionSummary>, DomainError> {
            unimplemented!()
        }
        async fn load_connection(
            &self,
            _: &LlmConnectionId,
        ) -> Result<Option<LlmConnectionDefinition>, DomainError> {
            unimplemented!()
        }
        async fn save_connection(&self, _: &LlmConnectionDefinition) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_connection(&self, _: &LlmConnectionId) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl PromptTemplateEvaluator for NoopDeps {
        fn has_template_syntax(&self, _: &str) -> bool {
            false
        }
        async fn evaluate(
            &self,
            _: PromptTemplateEvalRequest,
            _: Arc<dyn PromptTemplateHost>,
            _: watch::Receiver<bool>,
        ) -> Result<PromptTemplateEvalOutput, DomainError> {
            unimplemented!()
        }
    }

    impl ChatCompletionWireCodec for NoopDeps {
        fn encode_request(
            &self,
            _: ChatCompletionWirePayloadRequest,
        ) -> Result<EncodedWirePayload, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl ChatCompletionRepository for NoopDeps {
        async fn list_models(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
        ) -> Result<Value, DomainError> {
            unimplemented!()
        }
        async fn generate(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
            _: &str,
            _: &Value,
        ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
            unimplemented!()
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
            unimplemented!()
        }
        async fn generate_with_deltas(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
            _: &str,
            _: &Value,
            _: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
        ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
            unimplemented!()
        }
        async fn close_provider_session(&self, _: &str) {}
        fn describe_request<'a>(
            &self,
            _: ChatCompletionSource,
            _: &ChatCompletionApiConfig,
            _: &str,
            _: &'a Value,
            _: GenerationCall,
        ) -> Result<WireRequest<'a>, DomainError> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl PromptCacheRepository for NoopDeps {
        async fn load_prompt_digests(
            &self,
            _: PromptCacheKey,
        ) -> Result<Option<PromptDigestSnapshot>, DomainError> {
            unimplemented!()
        }
        async fn save_prompt_digests(
            &self,
            _: PromptCacheKey,
            _: PromptDigestSnapshot,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
    }

    fn build_test_service() -> TavernHelperService {
        let noop = Arc::new(NoopDeps);
        let ios_policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .expect("ignored ios policy");
        let embedding = Arc::new(EmbeddingService::new(
            noop.clone(),
            noop.clone(),
            noop.clone(),
            ios_policy.clone(),
        ));
        let tokenization = Arc::new(TokenizationService::new(noop.clone()));
        let world_info_engine = Arc::new(WorldInfoEngineService::new(
            noop.clone(),
            noop.clone(),
            embedding,
            tokenization.clone(),
        ));
        let chat_state_service = Arc::new(ChatStateService::new(noop.clone(), noop.clone()));
        let history_coordinator = Arc::new(ChatHistoryCoordinator::new(noop.clone(), noop.clone()));
        let chat_commit_service =
            Arc::new(ChatCommitService::new(noop.clone(), history_coordinator));
        let regex_service = Arc::new(RegexService::new(noop.clone(), noop.clone(), noop.clone()));
        let prompt_template_service = Arc::new(PromptTemplateService::new(
            noop.clone(),
            chat_state_service.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
        ));
        let llm_connection_service =
            Arc::new(LlmConnectionService::new(noop.clone(), noop.clone()));
        let context_compiler = Arc::new(ContextCompilerService::new(
            world_info_engine.clone(),
            chat_state_service.clone(),
            prompt_template_service,
            regex_service.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            tokenization,
            llm_connection_service.clone(),
        ));
        let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
        let chat_completion_service = Arc::new(ChatCompletionService::new(
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            generation_runtime.clone(),
            ios_policy,
        ));

        TavernHelperService::new(
            chat_state_service,
            world_info_engine,
            noop.clone(),
            noop.clone(),
            noop.clone(),
            chat_commit_service,
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop.clone(),
            regex_service,
            context_compiler,
            chat_completion_service,
            generation_runtime,
            llm_connection_service,
        )
    }

    #[tokio::test]
    async fn external_stream_registration_duplicate_replacement_unregister_and_abort_cancellation()
    {
        let service = build_test_service();

        // 1. Blank stream IDs are ignored and never registered.
        let blank_rx = service.register_external_stream_with_cancel("   ");
        assert!(!*blank_rx.borrow());
        assert!(
            service
                .stop_all_generation()
                .await
                .unwrap()
                .stopped_ids
                .is_empty()
        );

        // 2. Registering an external stream starts uncancelled (`false`); re-registering the same
        //    stream ID cancels the prior channel immediately while keeping the replacement live.
        let rx_first = service.register_external_stream_with_cancel("ext-stream-1");
        assert!(!*rx_first.borrow());

        let rx_replaced = service.register_external_stream_with_cancel(" ext-stream-1 ");
        assert!(
            *rx_first.borrow(),
            "duplicate stream_id must cancel prior watch channel"
        );
        assert!(
            !*rx_replaced.borrow(),
            "replacement watch channel must start false"
        );

        // 3. Unregistering removes the stream without setting cancel=true and excludes it from stops.
        service.unregister_external_stream("ext-stream-1");
        assert!(!*rx_replaced.borrow());
        let after_unregister = service.stop_all_generation().await.unwrap();
        assert!(after_unregister.stopped_ids.is_empty());
        assert!(!*rx_replaced.borrow());

        // 4. `stop_all_generation` flips all registered external stream receivers to `true`
        //    and returns every stopped stream ID.
        let rx_a = service.register_external_stream_with_cancel("ext-batch-a");
        let rx_b = service.register_external_stream_with_cancel("ext-batch-b");
        let stopped_all = service.stop_all_generation().await.unwrap();
        assert!(*rx_a.borrow());
        assert!(*rx_b.borrow());
        let mut stopped_ids = stopped_all.stopped_ids;
        stopped_ids.sort();
        assert_eq!(stopped_ids, vec!["ext-batch-a", "ext-batch-b"]);

        // 5. Slash `/abort` coordinates through `stop_all_generation`, sets the external stream's
        //    cancel receiver to `true`, and returns the stopped stream ID in `pipe`.
        let rx_abort = service.register_external_stream_with_cancel("ext-slash-abort");
        assert!(!*rx_abort.borrow());

        let slash_res = service
            .trigger_slash(&TavernChatContextDto::default(), "/abort")
            .await
            .expect("/abort slash command must succeed");
        assert!(
            *rx_abort.borrow(),
            "slash /abort must signal external stream cancel receiver"
        );
        assert_eq!(slash_res.pipe, "ext-slash-abort");

        // Subsequent `/abort` has nothing left to stop.
        let second_abort = service
            .trigger_slash(&TavernChatContextDto::default(), "/abort")
            .await
            .expect("second /abort must succeed");
        assert_eq!(second_abort.pipe, "");
    }
}
