use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, normalize_request_id};
use crate::presentation::errors::CommandError;
use tt_application::dto::horde_dto::HordeTextGenerationRequestDto;

const RETIRED_HORDE_MESSAGE: &str = "AI Horde backend has been retired in TauriTavern; configure an OpenAI-compatible or native LLM provider connection instead.";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HordeRequest {
    CheckStatus,
    GetTextWorkers {
        #[serde(rename = "force")]
        _force: bool,
    },
    GetTextModels {
        #[serde(rename = "force")]
        _force: bool,
    },
    GetUserInfo,
    #[serde(rename_all = "camelCase")]
    StartTextStream {
        stream_id: String,
        #[serde(rename = "dto")]
        _dto: HordeTextGenerationRequestDto,
    },
}

#[tauri::command]
pub async fn horde_handle(
    request: HordeRequest,
    _app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    match request {
        HordeRequest::CheckStatus => log_command("horde_handle:check_status (retired)"),
        HordeRequest::GetTextWorkers { .. } => {
            log_command("horde_handle:get_text_workers (retired)")
        }
        HordeRequest::GetTextModels { .. } => log_command("horde_handle:get_text_models (retired)"),
        HordeRequest::GetUserInfo => log_command("horde_handle:get_user_info (retired)"),
        HordeRequest::StartTextStream { stream_id, .. } => {
            let stream_id = normalize_request_id(&stream_id)?;
            log_command(format!(
                "horde_handle:start_text_stream {stream_id} (retired)"
            ));
        }
    }
    Err(CommandError::BadRequest(RETIRED_HORDE_MESSAGE.to_string()))
}
