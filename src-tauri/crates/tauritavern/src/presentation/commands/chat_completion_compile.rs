use serde::Deserialize;
use serde_json::Value;

use crate::app::AppState;
use crate::presentation::commands::helpers::map_command_error;
use crate::presentation::errors::CommandError;
use tt_application::services::context_compiler_service::{
    CompileChatContextRequest, CompiledContext,
};
use tt_application::services::prompt_template_service::{
    advance_host_scope_revision, character_scope_lock_key, chat_scope_lock_key,
    global_scope_lock_key, lock_host_variable_scopes, preset_scope_lock_key,
};
use tt_contracts::context_compiler::{CompilationMode, ExtensionPromptDto};
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::settings::revision::GlobalVariablesUpdate;
use tt_domain::models::world_info::WorldBookScope;
use tt_ports::repositories::chat_state_repository::ChatStateCommitOutcome;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileChatContextDto {
    pub chat_ref: AgentChatRef,
    pub stable_chat_id: String,
    #[serde(default = "default_generation_type")]
    pub generation_type: String,
    #[serde(default)]
    pub preset_name: Option<String>,
    #[serde(default)]
    pub inline_preset: Option<Value>,
    #[serde(default)]
    pub connection_ref: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub persona_description: Option<String>,
    #[serde(default)]
    pub extra_world_books: Vec<String>,
    #[serde(default)]
    pub compilation_mode: CompilationMode,
    #[serde(default)]
    pub up_to_message_count: Option<usize>,
    #[serde(default)]
    pub world_info_budget_pct: Option<f64>,
    #[serde(default)]
    pub world_info_hard_token_cap: Option<usize>,
    #[serde(default = "default_true")]
    pub include_world_info: bool,
    #[serde(default = "default_true")]
    pub evaluate_ejs: bool,
    #[serde(default)]
    pub read_only_preview: bool,
    #[serde(default)]
    pub extension_prompts: Vec<ExtensionPromptDto>,
    #[serde(default)]
    pub active_character_name: Option<String>,
    #[serde(default)]
    pub group_member_names: Vec<String>,
    #[serde(default)]
    pub quiet_prompt: Option<String>,
    #[serde(default)]
    pub quiet_image: Option<String>,
    #[serde(default)]
    pub impersonate_prompt: Option<String>,
    #[serde(default)]
    pub continue_mode: bool,
    #[serde(default)]
    pub character_id: Option<String>,
}

fn default_generation_type() -> String {
    "normal".to_string()
}

fn default_true() -> bool {
    true
}

pub(crate) fn chat_locator_lock_key(character_id: &str, file_name: &str) -> String {
    format!("chat_locator:{}:{}", character_id.trim(), file_name.trim())
}

pub(crate) fn into_compile_request(
    dto: CompileChatContextDto,
    read_only_preview: bool,
) -> CompileChatContextRequest {
    CompileChatContextRequest {
        chat_ref: dto.chat_ref,
        stable_chat_id: dto.stable_chat_id,
        generation_type: dto.generation_type,
        preset_name: dto.preset_name,
        inline_preset: dto.inline_preset,
        connection_ref: dto.connection_ref,
        model_id: dto.model_id,
        user_name: dto.user_name,
        persona_description: dto.persona_description,
        extra_world_books: dto
            .extra_world_books
            .into_iter()
            .map(|name| (WorldBookScope::Global, name))
            .collect(),
        compilation_mode: dto.compilation_mode,
        read_only_preview,
        agent_system_prompt: None,
        agent_task_prompt: None,
        cache_scope_suffix: None,
        up_to_message_count: dto.up_to_message_count,
        world_info_budget_pct: dto.world_info_budget_pct,
        world_info_hard_token_cap: dto.world_info_hard_token_cap,
        include_world_info: dto.include_world_info,
        extension_prompts: dto.extension_prompts,
        evaluate_ejs: dto.evaluate_ejs,
        active_character_name: dto.active_character_name,
        group_member_names: dto.group_member_names,
        quiet_prompt: dto.quiet_prompt,
        quiet_image: dto.quiet_image,
        impersonate_prompt: dto.impersonate_prompt,
        continue_mode: dto.continue_mode,
        character_id: dto.character_id,
    }
}

pub(crate) struct ResolvedCompileScopes {
    pub(crate) stable_chat_id: String,
    pub(crate) lock_keys: Vec<String>,
    pub(crate) _guards: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

pub(crate) async fn resolve_compile_identities_and_locks(
    dto: &mut CompileChatContextDto,
    preview: bool,
    app_state: &AppState,
) -> Result<ResolvedCompileScopes, CommandError> {
    // Resolve and freeze the canonical `(chat_key, character_stem, preset_name)` ONCE BEFORE
    // acquiring cross-service locks, computing workspace keys, or calling `compile_chat_context`
    // so lock keys, workspace keys, character lookup, and preset loading (including `Default`)
    // can NEVER diverge (P1-R4-06, P1-R5-05, P1-R6-04, P1-R6-05).
    let (chat_key, char_stem, frozen_preset) = app_state
        .services
        .runtime
        .context_compiler_service
        .resolve_compile_scope_lock_identities(
            &dto.chat_ref,
            Some(&dto.stable_chat_id),
            dto.character_id.as_deref(),
            dto.active_character_name.as_deref(),
            dto.preset_name.as_deref(),
            dto.inline_preset.as_ref(),
        )
        .await
        .map_err(map_command_error(
            "Failed to resolve compile scope identities",
        ))?;
    let trimmed_chat_key = chat_key.trim().to_string();
    if trimmed_chat_key.is_empty() {
        return Err(CommandError::BadRequest(
            "Unable to resolve authoritative stableChatId for context compilation".to_string(),
        ));
    }
    dto.stable_chat_id = trimmed_chat_key.clone();
    if dto
        .character_id
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
        && let Some(ref stem) = char_stem
    {
        dto.character_id = Some(stem.clone());
    }
    if dto.inline_preset.is_none()
        && dto
            .preset_name
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        && let Some(ref preset) = frozen_preset
    {
        dto.preset_name = Some(preset.clone());
    }
    let mut keys = vec![
        chat_scope_lock_key(&trimmed_chat_key),
        global_scope_lock_key(),
    ];
    if let AgentChatRef::Character {
        character_id,
        file_name,
    } = &dto.chat_ref
        && !character_id.trim().is_empty()
        && !file_name.trim().is_empty()
    {
        keys.push(chat_locator_lock_key(character_id, file_name));
    }
    if let Some(ref stem) = char_stem {
        keys.push(character_scope_lock_key(stem));
    }
    if let Some(ref preset) = frozen_preset {
        keys.push(preset_scope_lock_key(preset));
    }
    let guards = if preview {
        Vec::new()
    } else {
        lock_host_variable_scopes(&keys).await
    };
    Ok(ResolvedCompileScopes {
        stable_chat_id: trimmed_chat_key,
        lock_keys: keys,
        _guards: guards,
    })
}

pub(crate) async fn commit_compiled_context_state_and_scopes(
    app_state: &AppState,
    stable_chat_id: &str,
    preview: bool,
    compiled: &CompiledContext,
) -> Result<(ChatStateCommitOutcome, Vec<CommittedScopeUpdateDto>), CommandError> {
    let mut committed_scopes = Vec::new();
    let committed = if preview {
        ChatStateCommitOutcome::default()
    } else {
        let chat_key = stable_chat_id.trim();
        let chat_scope_key = if chat_key.is_empty() {
            String::new()
        } else if compiled.is_live_tail_bound {
            format!("chat:{chat_key}")
        } else if let Some(binding) = compiled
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
        let msg_scope_key = if let (Some(_), Some(binding)) =
            (&compiled.next_message_variables, &compiled.state_binding)
            && !chat_key.is_empty()
        {
            format!(
                "message:{chat_key}:{}:{}",
                binding.message_index, binding.swipe_id
            )
        } else {
            String::new()
        };

        let global_update = (!compiled.next_global_variable_ops.is_empty())
            .then(|| GlobalVariablesUpdate::Patch(compiled.next_global_variable_ops.clone()));
        let outcome = app_state
            .services
            .runtime
            .chat_state_service
            .commit_compiled_context_state(
                compiled.state_binding.clone(),
                &compiled.effective_state,
                compiled.next_variables.clone(),
                compiled.next_scene_working_set.clone(),
                global_update,
            )
            .await?;

        if outcome.state.is_some() && !chat_scope_key.is_empty() {
            let rev = advance_host_scope_revision(&chat_scope_key);
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "chat".to_string(),
                scope_key: chat_scope_key,
                revision: rev,
                variables: compiled.next_variables.clone(),
                resolved_message_id: compiled.state_binding.as_ref().map(|b| b.message_index),
                resolved_swipe_id: compiled.state_binding.as_ref().map(|b| b.swipe_id),
            });
        }
        if let (Some(msg_vars), Some(binding)) =
            (&compiled.next_message_variables, &compiled.state_binding)
            && !msg_scope_key.is_empty()
        {
            let rev = advance_host_scope_revision(&msg_scope_key);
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
            let rev = advance_host_scope_revision("global");
            committed_scopes.push(CommittedScopeUpdateDto {
                scope: "global".to_string(),
                scope_key: "global".to_string(),
                revision: rev,
                variables: globals.clone(),
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
        }

        let primary_committed = outcome.state.is_some()
            || outcome.global_variables.is_some()
            || (compiled.next_message_variables.is_some() && compiled.state_binding.is_some());
        let aux_committed = app_state
            .services
            .runtime
            .context_compiler_service
            .persist_auxiliary_variable_mutations(compiled)
            .await
            .map_err(|err| {
                if primary_committed {
                    CommandError::InternalServerError(format!(
                        "generation_commit.partial_state_committed: auxiliary variable commit failed after primary state commit: {err}"
                    ))
                } else {
                    CommandError::from(err)
                }
            })?;
        committed_scopes.extend(aux_committed);
        outcome
    };
    Ok((committed, committed_scopes))
}
