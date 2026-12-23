use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernVariableOptionDto, TavernVariableScopeDto, TavernVariablesResultDto,
};
use tt_domain::models::chat_state::{
    extract_swipe_message_vars, message_valid_swipe_count, validate_message_swipe_index,
};
use tt_domain::models::script::ScriptScopeKind;
use tt_domain::models::settings::revision::validate_variable_payload_size;
use tt_ports::repositories::chat_state_repository::ChatStateBinding;

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::{
    character_scope_lock_key, chat_scope_lock_key, delete_path_value, extension_scope_lock_key,
    global_scope_lock_key, preset_scope_lock_key, script_scope_lock_key,
};

use super::variable_store::{
    deep_insert_missing_objects, deep_merge_objects, require_extension_id,
    resolve_chat_scope_target_checked,
};
use super::{
    TavernHelperService, require_chat_ref, resolve_message_target, resolve_target_swipe_id,
};

impl TavernHelperService {
    // =========================================================================
    // 1. Branch-Aware Variables (`global` / `preset` / `character` / `chat` / `message` / `script` / `extension`)
    // =========================================================================

    pub async fn get_variables(
        &self,
        ctx: &TavernChatContextDto,
        option: &TavernVariableOptionDto,
    ) -> Result<TavernVariablesResultDto, ApplicationError> {
        // Capture global monotonic clock BEFORE reading so a concurrent write can never cause
        // stale read data to be stamped with a newer revision (P1-R3-04).
        let clock_before_read = self.host_scope_coordinator.current_variable_revision();
        match option.scope {
            TavernVariableScopeDto::Global => {
                let scope_key = "global".to_string();
                let rev = self
                    .current_scope_revision(&scope_key)
                    .min(clock_before_read);
                let variables = self.chat_state_service.get_global_variables().await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Global,
                    scope_key,
                    revision: rev,
                    variables,
                    state_id: None,
                    delete_occurred: None,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Preset => {
                let preset_name = self.resolve_context_preset_name(ctx).await?;
                let scope_key = format!("preset:{preset_name}");
                let rev = self
                    .current_scope_revision(&scope_key)
                    .min(clock_before_read);
                let variables = self.load_preset_variables(&preset_name).await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Preset,
                    scope_key,
                    revision: rev,
                    variables,
                    state_id: None,
                    delete_occurred: None,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Character => {
                let character_stem = self.resolve_context_character_stem(ctx).await?;
                let scope_key = format!("character:{character_stem}");
                let rev = self
                    .current_scope_revision(&scope_key)
                    .min(clock_before_read);
                let variables = self.load_character_variables(&character_stem).await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Character,
                    scope_key,
                    revision: rev,
                    variables,
                    state_id: None,
                    delete_occurred: None,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Chat => {
                let (workspace_key, header_meta, messages) =
                    self.load_workspace_and_messages(ctx).await?;
                let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
                let (scope_key, resolved_msg, resolved_sw) = resolve_chat_scope_target_checked(
                    &chat_key,
                    &messages,
                    option.message_id,
                    ctx.message_id,
                    option.swipe_id,
                    ctx.swipe_id,
                )?;
                let effective = self
                    .chat_state_service
                    .resolve_effective_state_for_swipe(
                        &workspace_key,
                        &messages,
                        resolved_msg,
                        resolved_sw,
                        header_meta.as_ref(),
                    )
                    .await?;
                let rev = self
                    .current_scope_revision(&scope_key)
                    .min(clock_before_read);
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Chat,
                    scope_key,
                    revision: rev,
                    variables: effective.variables,
                    state_id: (!effective.state_id.is_empty()).then_some(effective.state_id),
                    delete_occurred: None,
                    resolved_message_id: resolved_msg,
                    resolved_swipe_id: resolved_sw,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Message => {
                let (_header, messages) = self.load_raw_chat_records(ctx).await?;
                let (idx, same_as_ctx) =
                    resolve_message_target(option.message_id, ctx.message_id, messages.len())?;
                let swipe_id = resolve_target_swipe_id(
                    &messages[idx],
                    option.swipe_id,
                    if same_as_ctx { ctx.swipe_id } else { None },
                );
                validate_message_swipe_index(&messages[idx], swipe_id, false)?;
                let variables = extract_swipe_message_vars(&messages[idx], Some(swipe_id));
                let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
                let scope_key = format!("message:{chat_key}:{idx}:{swipe_id}");
                let rev = self
                    .current_scope_revision(&scope_key)
                    .min(clock_before_read);
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Message,
                    scope_key,
                    revision: rev,
                    variables,
                    state_id: None,
                    delete_occurred: None,
                    resolved_message_id: Some(idx),
                    resolved_swipe_id: Some(swipe_id),
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Script => {
                let key = self.resolve_script_key(ctx, option).await?;
                let scope_key = format!("script:{}", key.canonical_instance_key());
                let rev = self
                    .current_scope_revision(&scope_key)
                    .min(clock_before_read);
                let variables = self.load_script_variables(&key).await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Script,
                    scope_key,
                    revision: rev,
                    variables,
                    state_id: None,
                    delete_occurred: None,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Extension => {
                let extension_id = require_extension_id(ctx, option)?;
                let scope_key = format!("extension:{extension_id}");
                let rev = self
                    .current_scope_revision(&scope_key)
                    .min(clock_before_read);
                let variables = self.load_extension_variables(extension_id).await?;
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Extension,
                    scope_key,
                    revision: rev,
                    variables,
                    state_id: None,
                    delete_occurred: None,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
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
        self.mutate_variables(ctx, option, move |_current| Ok((variables, None)))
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
            Ok((current, None))
        })
        .await
    }

    pub async fn insert_variables(
        &self,
        ctx: &TavernChatContextDto,
        patch: Map<String, Value>,
        option: &TavernVariableOptionDto,
    ) -> Result<TavernVariablesResultDto, ApplicationError> {
        self.mutate_variables(ctx, option, move |mut current| {
            deep_insert_missing_objects(&mut current, patch);
            Ok((current, None))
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
            let removed = delete_path_value(&mut current, &key).is_some();
            Ok((current, Some(removed)))
        })
        .await
    }

    pub(super) async fn mutate_variables<F>(
        &self,
        ctx: &TavernChatContextDto,
        option: &TavernVariableOptionDto,
        transform: F,
    ) -> Result<TavernVariablesResultDto, ApplicationError>
    where
        F: FnOnce(
                Map<String, Value>,
            ) -> Result<(Map<String, Value>, Option<bool>), ApplicationError>
            + Send
            + 'static,
    {
        match option.scope {
            TavernVariableScopeDto::Global => {
                let scope_key = "global".to_string();
                let _guard = self
                    .host_scope_coordinator
                    .lock_scope(&global_scope_lock_key())
                    .await;
                self.verify_expected_revision(&scope_key, option.expected_revision)?;
                let current = self.chat_state_service.get_global_variables().await?;
                let (next, delete_occurred) = transform(current)?;
                validate_variable_payload_size(&next)?;
                let settings_revision_transition = self
                    .chat_state_service
                    .set_global_variables(next.clone())
                    .await?;
                let revision = self.advance_scope_revision(&scope_key);
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Global,
                    scope_key,
                    revision,
                    variables: next,
                    state_id: None,
                    delete_occurred,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Preset => {
                let preset_name = self.resolve_context_preset_name(ctx).await?;
                let scope_key = format!("preset:{preset_name}");
                let _guard = self
                    .host_scope_coordinator
                    .lock_scope(&preset_scope_lock_key(&preset_name))
                    .await;
                self.verify_expected_revision(&scope_key, option.expected_revision)?;
                let current = self.load_preset_variables(&preset_name).await?;
                let (next, delete_occurred) = transform(current)?;
                validate_variable_payload_size(&next)?;
                self.save_preset_variables(&preset_name, &next).await?;
                let revision = self.advance_scope_revision(&scope_key);
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Preset,
                    scope_key,
                    revision,
                    variables: next,
                    state_id: None,
                    delete_occurred,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Character => {
                let character_stem = self.resolve_context_character_stem(ctx).await?;
                let scope_key = format!("character:{character_stem}");
                let _guard = self
                    .host_scope_coordinator
                    .lock_scope(&character_scope_lock_key(&character_stem))
                    .await;
                self.verify_expected_revision(&scope_key, option.expected_revision)?;
                let current = self.load_character_variables(&character_stem).await?;
                let (next, delete_occurred) = transform(current)?;
                validate_variable_payload_size(&next)?;
                self.save_character_variables(&character_stem, &next)
                    .await?;
                let revision = self.advance_scope_revision(&scope_key);
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Character,
                    scope_key,
                    revision,
                    variables: next,
                    state_id: None,
                    delete_occurred,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Chat => {
                let chat_ref = require_chat_ref(ctx)?;
                let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
                let _chat_guard = self
                    .host_scope_coordinator
                    .lock_scope(&chat_scope_lock_key(&chat_key))
                    .await;
                let (workspace_key, header_record, messages) =
                    self.load_workspace_header_and_messages(ctx).await?;
                let header_meta = header_record
                    .as_ref()
                    .and_then(|h| h.get("chat_metadata"))
                    .cloned();
                let (scope_key, resolved_msg, resolved_sw) = resolve_chat_scope_target_checked(
                    &chat_key,
                    &messages,
                    option.message_id,
                    ctx.message_id,
                    option.swipe_id,
                    ctx.swipe_id,
                )?;
                self.verify_expected_revision(&scope_key, option.expected_revision)?;

                let effective = self
                    .chat_state_service
                    .resolve_effective_state_for_swipe(
                        &workspace_key,
                        &messages,
                        resolved_msg,
                        resolved_sw,
                        header_meta.as_ref(),
                    )
                    .await?;
                let (next_vars, delete_occurred) = transform(effective.variables.clone())?;
                validate_variable_payload_size(&next_vars)?;

                let binding = if let (Some(msg_idx), Some(swipe_id)) = (resolved_msg, resolved_sw) {
                    // Unconditionally validate swipe bounds on Chat state pointer binding (P0-R2-01).
                    validate_message_swipe_index(&messages[msg_idx], swipe_id, false)?;
                    Some(ChatStateBinding {
                        chat_ref: chat_ref.clone(),
                        message_index: msg_idx,
                        swipe_id,
                        message_variables: None,
                        allow_append_next_swipe: false,
                        bind_chat_state_pointer: true,
                    })
                } else {
                    None
                };

                // Atomic single-SQLite-tx commit of ChatStateVersion + message pointer + metadata
                // projection (never rewriting unrelated chat messages via `force: true`!).
                let outcome = self
                    .chat_state_service
                    .commit_compiled_context_state(
                        binding,
                        &effective,
                        next_vars.clone(),
                        effective.scene_working_set.clone(),
                        None,
                    )
                    .await?;
                let committed_state_id = outcome
                    .state
                    .as_ref()
                    .map(|s| s.state_id.clone())
                    .or_else(|| (!effective.state_id.is_empty()).then_some(effective.state_id));
                let committed_vars = outcome.state.map(|s| s.variables).unwrap_or(next_vars);
                let revision = self.advance_scope_revision(&scope_key);

                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Chat,
                    scope_key,
                    revision,
                    variables: committed_vars,
                    state_id: committed_state_id,
                    delete_occurred,
                    resolved_message_id: resolved_msg,
                    resolved_swipe_id: resolved_sw,
                    settings_revision_transition: None,
                    chat_revision: outcome.chat_revision,
                })
            }
            TavernVariableScopeDto::Message => {
                let chat_ref = require_chat_ref(ctx)?;
                let chat_key = self.resolve_authoritative_chat_key(ctx).await?;
                let _chat_guard = self
                    .host_scope_coordinator
                    .lock_scope(&chat_scope_lock_key(&chat_key))
                    .await;
                let (_header_record, messages) = self.load_raw_chat_records(ctx).await?;
                let (idx, same_as_ctx) =
                    resolve_message_target(option.message_id, ctx.message_id, messages.len())?;
                let swipe_id = resolve_target_swipe_id(
                    &messages[idx],
                    option.swipe_id,
                    if same_as_ctx { ctx.swipe_id } else { None },
                );
                let valid_swipes = message_valid_swipe_count(&messages[idx]);
                if swipe_id >= valid_swipes {
                    return Err(ApplicationError::ValidationError(format!(
                        "Swipe index {swipe_id} does not exist on message {idx} (valid count: {valid_swipes})"
                    )));
                }
                let scope_key = format!("message:{chat_key}:{idx}:{swipe_id}");
                self.verify_expected_revision(&scope_key, option.expected_revision)?;

                let current = extract_swipe_message_vars(&messages[idx], Some(swipe_id));
                let (next, delete_occurred) = transform(current)?;
                validate_variable_payload_size(&next)?;

                // Atomic single-row SQLite update on `chat_messages` (never clobbers full chat!).
                self.chat_state_service
                    .commit_message_variables_only(ChatStateBinding {
                        chat_ref,
                        message_index: idx,
                        swipe_id,
                        message_variables: Some(next.clone()),
                        allow_append_next_swipe: false,
                        bind_chat_state_pointer: false,
                    })
                    .await?;
                let revision = self.advance_scope_revision(&scope_key);

                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Message,
                    scope_key,
                    revision,
                    variables: next,
                    state_id: None,
                    delete_occurred,
                    resolved_message_id: Some(idx),
                    resolved_swipe_id: Some(swipe_id),
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Script => {
                let key = self.resolve_script_key(ctx, option).await?;
                let instance_key = key.canonical_instance_key();
                let scope_key = format!("script:{instance_key}");
                // Acquire `2_character:{owner}` BEFORE `4_script:{instance_key}` (canonical order)
                // when mutating a character-scoped script so it serializes cleanly with
                // `CharacterService::replace_character` / `rename_character` (P1-R6-09).
                let mut lock_keys = Vec::new();
                if key.scope_kind == ScriptScopeKind::Character && !key.owner_id.is_empty() {
                    lock_keys.push(character_scope_lock_key(&key.owner_id));
                }
                lock_keys.push(script_scope_lock_key(&instance_key));
                let _guards = self.host_scope_coordinator.lock_scopes(&lock_keys).await;
                self.verify_expected_revision(&scope_key, option.expected_revision)?;
                let delete_flag = Arc::new(Mutex::new(None::<bool>));
                let delete_flag_clone = Arc::clone(&delete_flag);
                let updated = self
                    .script_repository
                    .mutate_data(
                        &key,
                        Box::new(move |current| {
                            let (next, deleted) = transform(current).map_err(|err| {
                                tt_domain::errors::DomainError::InvalidData(err.to_string())
                            })?;
                            *delete_flag_clone
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) = deleted;
                            Ok(next)
                        }),
                    )
                    .await?
                    .ok_or_else(|| {
                        ApplicationError::NotFound(format!(
                            "Script `{instance_key}` is not registered in SQLite scripts table"
                        ))
                    })?;
                let delete_occurred = *delete_flag
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let revision = self.advance_scope_revision(&scope_key);
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Script,
                    scope_key,
                    revision,
                    variables: updated,
                    state_id: None,
                    delete_occurred,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
            TavernVariableScopeDto::Extension => {
                let extension_id = require_extension_id(ctx, option)?;
                let scope_key = format!("extension:{extension_id}");
                let _guard = self
                    .host_scope_coordinator
                    .lock_scope(&extension_scope_lock_key(extension_id))
                    .await;
                self.verify_expected_revision(&scope_key, option.expected_revision)?;
                let current = self.load_extension_variables(extension_id).await?;
                let (next, delete_occurred) = transform(current)?;
                validate_variable_payload_size(&next)?;
                self.save_extension_variables(extension_id, &next).await?;
                let revision = self.advance_scope_revision(&scope_key);
                Ok(TavernVariablesResultDto {
                    scope: TavernVariableScopeDto::Extension,
                    scope_key,
                    revision,
                    variables: next,
                    state_id: None,
                    delete_occurred,
                    resolved_message_id: None,
                    resolved_swipe_id: None,
                    settings_revision_transition: None,
                    chat_revision: None,
                })
            }
        }
    }
}
