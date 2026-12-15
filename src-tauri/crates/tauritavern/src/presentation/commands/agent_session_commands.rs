use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error, to_json_value};
use crate::presentation::errors::CommandError;
use tt_application::dto::agent_dto::{
    AgentDeleteSessionDto, AgentPrepareSessionRunDto, AgentReadSessionDto, AgentRenameSessionDto,
    AgentSaveProfileDto, AgentStartSessionRunDto,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentSessionRequest {
    LoadProfile,
    SaveProfile { dto: Box<AgentSaveProfileDto> },
    Create,
    List,
    Rename { dto: AgentRenameSessionDto },
    Delete { dto: AgentDeleteSessionDto },
    Read { dto: AgentReadSessionDto },
    PrepareRun { dto: Box<AgentPrepareSessionRunDto> },
    StartRun { dto: Box<AgentStartSessionRunDto> },
}

#[tauri::command]
pub async fn agent_session_handle(
    request: AgentSessionRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.agent_runtime_service;
    match request {
        AgentSessionRequest::LoadProfile => {
            log_command("agent_session_handle:load_profile");
            let result = service
                .load_session_profile()
                .await
                .map_err(map_command_error("Failed to load Session profile"))?;
            to_json_value(result)
        }
        AgentSessionRequest::SaveProfile { dto } => {
            log_command("agent_session_handle:save_profile");
            service
                .save_session_profile(*dto)
                .await
                .map_err(map_command_error("Failed to save Session profile"))?;
            Ok(Value::Null)
        }
        AgentSessionRequest::Create => {
            log_command("agent_session_handle:create");
            let session = service
                .create_session()
                .await
                .map_err(map_command_error("Failed to create Agent Session"))?;
            to_json_value(session)
        }
        AgentSessionRequest::List => {
            log_command("agent_session_handle:list");
            let list = service
                .list_sessions()
                .await
                .map_err(map_command_error("Failed to list Agent Sessions"))?;
            to_json_value(list)
        }
        AgentSessionRequest::Rename { dto } => {
            log_command("agent_session_handle:rename");
            let session = service
                .rename_session(dto)
                .await
                .map_err(map_command_error("Failed to rename Agent Session"))?;
            to_json_value(session)
        }
        AgentSessionRequest::Delete { dto } => {
            log_command("agent_session_handle:delete");
            service
                .delete_session(dto)
                .await
                .map_err(map_command_error("Failed to delete Agent Session"))?;
            Ok(Value::Null)
        }
        AgentSessionRequest::Read { dto } => {
            log_command("agent_session_handle:read");
            let session = service
                .read_session(dto)
                .await
                .map_err(map_command_error("Failed to read Agent Session"))?;
            to_json_value(session)
        }
        AgentSessionRequest::PrepareRun { dto } => {
            log_command("agent_session_handle:prepare_run");
            let prepared = service
                .prepare_session_run(*dto)
                .await
                .map_err(map_command_error("Failed to prepare Agent Session run"))?;
            to_json_value(prepared)
        }
        AgentSessionRequest::StartRun { dto } => {
            log_command("agent_session_handle:start_run");
            let handle = service
                .start_session_run(*dto)
                .await
                .map_err(map_command_error("Failed to start Agent Session run"))?;
            to_json_value(handle)
        }
    }
}
