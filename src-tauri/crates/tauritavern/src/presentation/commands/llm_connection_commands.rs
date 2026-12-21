use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{run_command, run_json_command, to_json_value};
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
    let service = &app_state.services.providers.llm_connection_service;
    match request {
        LlmConnectionRequest::List => {
            let connections = run_command(
                "llm_connection_handle:list",
                "Failed to list LLM connections",
                service.list_connections(),
            )
            .await?;
            to_json_value(ListLlmConnectionsResultDto { connections })
        }
        LlmConnectionRequest::Load { dto } => {
            let connection = run_command(
                "llm_connection_handle:load",
                "Failed to load LLM connection",
                service.load_connection(&dto.connection_id),
            )
            .await?;
            to_json_value(LoadLlmConnectionResultDto { connection })
        }
        LlmConnectionRequest::Save { dto } => {
            run_json_command(
                "llm_connection_handle:save",
                "Failed to save LLM connection",
                async {
                    service
                        .save_connection_with_secret(dto.connection, dto.create_only, dto.secret)
                        .await
                        .map(|_| ())
                },
            )
            .await
        }
        LlmConnectionRequest::Delete { dto } => {
            run_json_command(
                "llm_connection_handle:delete",
                "Failed to delete LLM connection",
                service.delete_connection(&dto.connection_id),
            )
            .await
        }
    }
}
