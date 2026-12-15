use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{
    log_command, map_command_error, normalize_request_id, to_json_value,
};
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
            log_command("horde_handle:check_status");
            service
                .check_status()
                .await
                .map_err(map_command_error("Failed to reach the AI Horde"))?;
            Ok(Value::Null)
        }
        HordeRequest::GetTextWorkers { force } => {
            log_command("horde_handle:get_text_workers");
            service
                .text_workers(force)
                .await
                .map_err(map_command_error("Failed to get Horde text workers"))
        }
        HordeRequest::GetTextModels { force } => {
            log_command("horde_handle:get_text_models");
            service
                .text_models(force)
                .await
                .map_err(map_command_error("Failed to get Horde text models"))
        }
        HordeRequest::GetUserInfo => {
            log_command("horde_handle:get_user_info");
            let info = service
                .user_info()
                .await
                .map_err(map_command_error("Failed to get Horde user info"))?;
            to_json_value(info)
        }
        HordeRequest::StartTextStream { stream_id, dto } => {
            let stream_id = normalize_request_id(&stream_id)?;
            log_command(format!("horde_handle:start_text_stream {stream_id}"));
            service
                .start_text_stream(stream_id, dto)
                .await
                .map_err(map_command_error("Failed to start Horde text generation"))?;
            Ok(Value::Null)
        }
    }
}
