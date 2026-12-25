use std::sync::Arc;

use serde_json::{Value, json};
use tauri::{State, WebviewWindow};

use crate::app::AppState;
use crate::app::dev_observability;
pub use crate::presentation::commands::chat_completion_compile::CompileChatContextDto;
use crate::presentation::commands::chat_completion_compile::{
    commit_compiled_context_state_and_scopes, into_compile_request,
    resolve_compile_identities_and_locks,
};
use crate::presentation::commands::helpers::{
    log_command, map_command_error, normalize_request_id,
};
use crate::presentation::commands::user_endpoint_access::ensure_user_endpoint_access;
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_completion_dto::{
    ChatCompletionGenerateRequestDto, ChatCompletionStatusRequestDto,
};
use tt_application::dto::dev_observability_dto::ChatCompletionRequestPreviewDto;
use tt_contracts::context_compiler::CompileChatContextResultDto;

fn is_status_check_bypassable(dto: &ChatCompletionStatusRequestDto) -> bool {
    dto.bypass_status_check
        || dto
            .chat_completion_source
            .trim()
            .eq_ignore_ascii_case("custom")
}

#[tauri::command]
pub async fn get_chat_completions_status(
    dto: ChatCompletionStatusRequestDto,
    locale: String,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    log_command("get_chat_completions_status");

    let endpoint = app_state
        .services
        .providers
        .chat_completion_service
        .resolve_status_user_endpoint(&dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.platform.user_endpoint_access_service,
    )
    .await?;

    let status_check_bypassable = is_status_check_bypassable(&dto);
    let result = app_state
        .services
        .providers
        .chat_completion_service
        .get_status(dto)
        .await;

    if status_check_bypassable {
        result.map_err(|error| {
            tracing::warn!(
                target: crate::observability_targets::COMMAND,
                context = "Failed to get chat completions status",
                error = %error,
                "Best-effort status check failed for bypassable source",
            );
            error.into()
        })
    } else {
        result.map_err(map_command_error("Failed to get chat completions status"))
    }
}

#[tauri::command]
pub async fn generate_chat_completion(
    dto: ChatCompletionGenerateRequestDto,
    request_id: String,
    locale: String,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let request_id = normalize_request_id(&request_id)?;
    log_command(format!("generate_chat_completion {}", request_id));

    let request = app_state
        .services
        .runtime
        .generation_runtime
        .register_request(&request_id)?;
    let endpoint = app_state
        .services
        .providers
        .chat_completion_service
        .resolve_generate_user_endpoint(&dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.platform.user_endpoint_access_service,
    )
    .await?;

    app_state
        .services
        .providers
        .chat_completion_service
        .generate_request(request, dto)
        .await
        .map_err(map_command_error("Failed to generate chat completion"))
}

#[tauri::command]
pub async fn start_chat_completion_stream(
    stream_id: String,
    dto: ChatCompletionGenerateRequestDto,
    locale: String,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    let stream_id = normalize_request_id(&stream_id)?;
    log_command(format!("start_chat_completion_stream {}", stream_id));

    let endpoint = app_state
        .services
        .providers
        .chat_completion_service
        .resolve_generate_user_endpoint(&dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.platform.user_endpoint_access_service,
    )
    .await?;

    app_state
        .services
        .providers
        .chat_completion_service
        .start_stream(stream_id, dto)
        .await
        .map_err(map_command_error("Failed to start chat completion stream"))
}

#[tauri::command]
pub async fn preview_chat_completion_request(
    dto: ChatCompletionGenerateRequestDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCompletionRequestPreviewDto, CommandError> {
    log_command("preview_chat_completion_request");

    let request = app_state
        .services
        .providers
        .chat_completion_service
        .preview_request(dto)
        .await?;

    Ok(dev_observability::preview_chat_completion_request(request))
}

#[tauri::command]
pub async fn compile_chat_context_preview(
    dto: CompileChatContextDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCompletionRequestPreviewDto, CommandError> {
    log_command("compile_chat_context_preview");

    let compiled = app_state
        .services
        .runtime
        .context_compiler_service
        .compile_chat_context(into_compile_request(dto, true))
        .await
        .map_err(map_command_error("Failed to compile chat context preview"))?;
    let request_dto = compiled
        .to_chat_completion_request_dto(false)
        .map_err(map_command_error(
            "Failed to build chat completion preview request",
        ))?;
    let request = app_state
        .services
        .providers
        .chat_completion_service
        .preview_request(request_dto)
        .await?;

    let mut preview = dev_observability::preview_chat_completion_request(request);
    preview.provenance = Some(compiled.provenance);
    Ok(preview)
}

#[tauri::command]
pub async fn compile_chat_context(
    mut dto: CompileChatContextDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CompileChatContextResultDto, CommandError> {
    log_command("compile_chat_context");
    let preview = dto.read_only_preview;
    let resolved_scopes =
        resolve_compile_identities_and_locks(&mut dto, preview, &app_state).await?;
    let stable_chat_id = resolved_scopes.stable_chat_id.clone();
    let compiled = app_state
        .services
        .runtime
        .context_compiler_service
        .compile_chat_context(into_compile_request(dto, preview))
        .await
        .map_err(map_command_error("Failed to compile chat context"))?;
    let messages = compiled
        .to_openai_messages()
        .map_err(map_command_error("Failed to compile chat context"))?;
    let entries: Vec<_> = compiled
        .world_info
        .static_constant_entries
        .iter()
        .chain(&compiled.world_info.ephemeral_dynamic_entries)
        .map(|item| {
            let entry = &item.entry;
            json!({
                "world": entry.book_name, "uid": entry.uid, "comment": entry.comment,
                "key": entry.keys, "constant": entry.constant, "position": entry.position,
                "content": entry.content,
            })
        })
        .collect();
    let (committed, committed_scopes) =
        commit_compiled_context_state_and_scopes(&app_state, &stable_chat_id, preview, &compiled)
            .await?;
    let state = committed
        .state
        .as_ref()
        .unwrap_or(&compiled.effective_state);
    Ok(CompileChatContextResultDto {
        messages,
        cache_scope: compiled.cache_scope,
        static_prefix_end_index: compiled.static_prefix_end_index,
        history_end_index: compiled.history_end_index,
        provenance: compiled.provenance,
        world_info_activation: entries,
        effective_state_id: (!state.state_id.is_empty()).then_some(state.state_id.clone()),
        state_changed: committed.state.is_some()
            || committed.settings_revision_transition.is_some()
            || !committed_scopes.is_empty(),
        next_variables: compiled.next_variables,
        next_global_variables: committed
            .global_variables
            .or(compiled.next_global_variables),
        settings_revision_transition: committed.settings_revision_transition,
        chat_revision: committed.chat_revision,
        next_scene_working_set: serde_json::to_value(compiled.next_scene_working_set)
            .map_err(|e| tt_application::errors::ApplicationError::InternalError(e.to_string()))
            .map_err(map_command_error("Failed to compile chat context"))?,
        committed_scopes,
        preset_tool_definitions: compiled.preset_tool_definitions,
    })
}

#[cfg(test)]
mod tests {
    use super::is_status_check_bypassable;
    use tt_application::dto::chat_completion_dto::ChatCompletionStatusRequestDto;

    #[test]
    fn is_status_check_bypassable_matches_flag_or_custom_source() {
        assert!(is_status_check_bypassable(
            &ChatCompletionStatusRequestDto {
                bypass_status_check: true,
                chat_completion_source: "openai".to_string(),
                ..Default::default()
            }
        ));
        assert!(is_status_check_bypassable(
            &ChatCompletionStatusRequestDto {
                bypass_status_check: false,
                chat_completion_source: "custom".to_string(),
                ..Default::default()
            }
        ));
        assert!(is_status_check_bypassable(
            &ChatCompletionStatusRequestDto {
                bypass_status_check: false,
                chat_completion_source: "  CuStOm  ".to_string(),
                ..Default::default()
            }
        ));
        assert!(!is_status_check_bypassable(
            &ChatCompletionStatusRequestDto {
                bypass_status_check: false,
                chat_completion_source: "openai".to_string(),
                ..Default::default()
            }
        ));
        assert!(!is_status_check_bypassable(
            &ChatCompletionStatusRequestDto {
                bypass_status_check: false,
                chat_completion_source: String::new(),
                ..Default::default()
            }
        ));
    }
}
