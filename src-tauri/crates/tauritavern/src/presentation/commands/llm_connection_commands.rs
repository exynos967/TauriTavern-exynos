use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error, to_json_value};
use crate::presentation::errors::CommandError;
use tt_application::dto::llm_connection_dto::{
    ListLlmConnectionsResultDto, LlmConnectionIdDto, LoadLlmConnectionResultDto,
    SaveLlmConnectionDto,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum LlmConnectionRequest {
    List,
    Load { dto: LlmConnectionIdDto },
    Save { dto: Box<SaveLlmConnectionDto> },
    Delete { dto: LlmConnectionIdDto },
}

#[tauri::command]
pub async fn llm_connection_handle(
    request: LlmConnectionRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.llm_connection_service;
    match request {
        LlmConnectionRequest::List => {
            log_command("llm_connection_handle:list");
            let connections = service
                .list_connections()
                .await
                .map_err(map_command_error("Failed to list LLM connections"))?;
            to_json_value(ListLlmConnectionsResultDto { connections })
        }
        LlmConnectionRequest::Load { dto } => {
            log_command("llm_connection_handle:load");
            let connection = service
                .load_connection(&dto.connection_id)
                .await
                .map_err(map_command_error("Failed to load LLM connection"))?;
            to_json_value(LoadLlmConnectionResultDto { connection })
        }
        LlmConnectionRequest::Save { dto } => {
            log_command("llm_connection_handle:save");
            service
                .save_connection(dto.connection)
                .await
                .map_err(map_command_error("Failed to save LLM connection"))?;
            Ok(Value::Null)
        }
        LlmConnectionRequest::Delete { dto } => {
            log_command("llm_connection_handle:delete");
            service
                .delete_connection(&dto.connection_id)
                .await
                .map_err(map_command_error("Failed to delete LLM connection"))?;
            Ok(Value::Null)
        }
    }
}
