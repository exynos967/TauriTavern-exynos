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
