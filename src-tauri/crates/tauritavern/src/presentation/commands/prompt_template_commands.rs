use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;
use tt_contracts::prompt_template::{OutputSideEffectRequestDto, PromptTemplatePreviewRequestDto};

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error};
use crate::presentation::errors::CommandError;

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PromptTemplateRequest {
    /// Strictly read-only dry-run evaluation returning rendered output, variable mutation diff, and `@INJECT`s.
    PreviewTemplate {
        request: PromptTemplatePreviewRequestDto,
    },
    /// Single-commit idempotent AI-output side-effect evaluation keyed by `(chat, msg, swipe, sha256)`.
    ApplyOutputSideEffects { request: OutputSideEffectRequestDto },
}

#[tauri::command]
pub async fn prompt_template_handle(
    request: PromptTemplateRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.runtime.prompt_template_service;
    match request {
        PromptTemplateRequest::PreviewTemplate { request } => {
            log_command("prompt_template_handle preview_template");
            let res = service
                .preview_template(request)
                .await
                .map_err(map_command_error("Failed to preview prompt template"))?;
            serde_json::to_value(res).map_err(|e| CommandError::InternalServerError(e.to_string()))
        }
        PromptTemplateRequest::ApplyOutputSideEffects { request } => {
            log_command("prompt_template_handle apply_output_side_effects");
            let res =
                service
                    .apply_output_side_effects(request)
                    .await
                    .map_err(map_command_error(
                        "Failed to apply output prompt template side effects",
                    ))?;
            serde_json::to_value(res).map_err(|e| CommandError::InternalServerError(e.to_string()))
        }
    }
}
