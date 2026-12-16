use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{normalize_request_id, run_command, run_json_command};
use crate::presentation::errors::CommandError;
use tt_application::dto::horde_dto::HordeTextGenerationRequestDto;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HordeRequest {
    CheckStatus,
    GetTextWorkers {
        force: bool,
    },
    GetTextModels {
        force: bool,
    },
    GetUserInfo,
    #[serde(rename_all = "camelCase")]
    StartTextStream {
        stream_id: String,
        dto: HordeTextGenerationRequestDto,
    },
}

#[tauri::command]
pub async fn horde_handle(
    request: HordeRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.horde_service;
    match request {
        HordeRequest::CheckStatus => {
            run_json_command(
                "horde_handle:check_status",
                "Failed to reach the AI Horde",
                service.check_status(),
            )
            .await
        }
        HordeRequest::GetTextWorkers { force } => {
            run_command(
                "horde_handle:get_text_workers",
                "Failed to get Horde text workers",
                service.text_workers(force),
            )
            .await
        }
        HordeRequest::GetTextModels { force } => {
            run_command(
                "horde_handle:get_text_models",
                "Failed to get Horde text models",
                service.text_models(force),
            )
            .await
        }
        HordeRequest::GetUserInfo => {
            run_json_command(
                "horde_handle:get_user_info",
                "Failed to get Horde user info",
                service.user_info(),
            )
            .await
        }
        HordeRequest::StartTextStream { stream_id, dto } => {
            let stream_id = normalize_request_id(&stream_id)?;
            run_json_command(
                format!("horde_handle:start_text_stream {stream_id}"),
                "Failed to start Horde text generation",
                service.start_text_stream(stream_id, dto),
            )
            .await
        }
    }
}
