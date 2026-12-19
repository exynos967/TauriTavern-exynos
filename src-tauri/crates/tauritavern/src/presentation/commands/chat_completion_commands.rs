use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::{State, WebviewWindow};

use crate::app::AppState;
use crate::app::dev_observability;
use crate::presentation::commands::helpers::{
    log_command, map_command_error, normalize_request_id,
};
use crate::presentation::commands::user_endpoint_access::ensure_user_endpoint_access;
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_completion_dto::{
    ChatCompletionGenerateRequestDto, ChatCompletionStatusRequestDto,
};
use tt_application::dto::dev_observability_dto::ChatCompletionRequestPreviewDto;
use tt_application::services::context_compiler_service::CompileChatContextRequest;
use tt_contracts::context_compiler::CompilationMode;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::world_info::WorldBookScope;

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
        .chat_completion_service
        .resolve_status_user_endpoint(&dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.user_endpoint_access_service,
    )
    .await?;

    app_state
        .services
        .chat_completion_service
        .get_status(dto)
        .await
        .map_err(map_command_error("Failed to get chat completions status"))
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
        .generation_runtime
        .register_request(&request_id)?;
    let endpoint = app_state
        .services
        .chat_completion_service
        .resolve_generate_user_endpoint(&dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.user_endpoint_access_service,
    )
    .await?;

    app_state
        .services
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
        .chat_completion_service
        .resolve_generate_user_endpoint(&dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.user_endpoint_access_service,
    )
    .await?;

    app_state
        .services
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
        .chat_completion_service
        .preview_request(dto)
        .await?;

    Ok(dev_observability::preview_chat_completion_request(request))
}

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
}

fn default_generation_type() -> String {
    "normal".to_string()
}

fn default_true() -> bool {
    true
}

fn into_compile_request(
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
    }
}

#[tauri::command]
pub async fn compile_chat_context_preview(
    dto: CompileChatContextDto,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCompletionRequestPreviewDto, CommandError> {
    log_command("compile_chat_context_preview");

    let compiled = app_state
        .services
        .context_compiler_service
        .compile_chat_context(into_compile_request(dto, true))
        .await
        .map_err(map_command_error("Failed to compile chat context preview"))?;
    let request = app_state
        .services
        .chat_completion_service
        .preview_request(compiled.to_chat_completion_request_dto(false))
        .await?;

    let mut preview = dev_observability::preview_chat_completion_request(request);
    preview.provenance = Some(compiled.provenance);
    Ok(preview)
}

#[tauri::command]
pub async fn compile_and_generate_chat_completion(
    dto: CompileChatContextDto,
    request_id: String,
    locale: String,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let request_id = normalize_request_id(&request_id)?;
    log_command(format!("compile_and_generate_chat_completion {request_id}"));

    let compiled = app_state
        .services
        .context_compiler_service
        .compile_chat_context(into_compile_request(dto, false))
        .await
        .map_err(map_command_error("Failed to compile chat context"))?;
    let generate_dto = compiled.to_chat_completion_request_dto(false);

    let request = app_state
        .services
        .generation_runtime
        .register_request(&request_id)?;
    let endpoint = app_state
        .services
        .chat_completion_service
        .resolve_generate_user_endpoint(&generate_dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.user_endpoint_access_service,
    )
    .await?;

    if let Some(next_global) = compiled.next_global_variables {
        app_state
            .services
            .chat_state_service
            .set_global_variables(next_global)
            .await
            .map_err(map_command_error(
                "Failed to persist global template variables",
            ))?;
    }
    if compiled.next_variables != compiled.effective_state.variables
        || compiled.next_scene_working_set != compiled.effective_state.scene_working_set
    {
        let parent_id = (!compiled.effective_state.state_id.is_empty())
            .then_some(compiled.effective_state.state_id.clone());
        app_state
            .services
            .chat_state_service
            .commit_next_state(
                &compiled.effective_state.workspace_key,
                parent_id.as_deref(),
                None,
                compiled.next_variables,
                compiled.next_scene_working_set,
                None,
            )
            .await
            .map_err(map_command_error(
                "Failed to commit chat state version for generation",
            ))?;
    }

    app_state
        .services
        .chat_completion_service
        .generate_request(request, generate_dto)
        .await
        .map_err(map_command_error("Failed to generate chat completion"))
}

#[tauri::command]
pub async fn compile_and_start_chat_completion_stream(
    stream_id: String,
    dto: CompileChatContextDto,
    locale: String,
    window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    let stream_id = normalize_request_id(&stream_id)?;
    log_command(format!(
        "compile_and_start_chat_completion_stream {stream_id}"
    ));

    let compiled = app_state
        .services
        .context_compiler_service
        .compile_chat_context(into_compile_request(dto, false))
        .await
        .map_err(map_command_error("Failed to compile chat context"))?;
    let generate_dto = compiled.to_chat_completion_request_dto(true);

    let endpoint = app_state
        .services
        .chat_completion_service
        .resolve_generate_user_endpoint(&generate_dto)?;
    ensure_user_endpoint_access(
        endpoint.as_ref(),
        &locale,
        &window,
        &app_state.services.user_endpoint_access_service,
    )
    .await?;

    if let Some(next_global) = compiled.next_global_variables {
        app_state
            .services
            .chat_state_service
            .set_global_variables(next_global)
            .await
            .map_err(map_command_error(
                "Failed to persist global template variables",
            ))?;
    }
    if compiled.next_variables != compiled.effective_state.variables
        || compiled.next_scene_working_set != compiled.effective_state.scene_working_set
    {
        let parent_id = (!compiled.effective_state.state_id.is_empty())
            .then_some(compiled.effective_state.state_id.clone());
        app_state
            .services
            .chat_state_service
            .commit_next_state(
                &compiled.effective_state.workspace_key,
                parent_id.as_deref(),
                None,
                compiled.next_variables,
                compiled.next_scene_working_set,
                None,
            )
            .await
            .map_err(map_command_error(
                "Failed to commit chat state version for stream",
            ))?;
    }

    app_state
        .services
        .chat_completion_service
        .start_stream(stream_id, generate_dto)
        .await
        .map_err(map_command_error("Failed to start chat completion stream"))
}
