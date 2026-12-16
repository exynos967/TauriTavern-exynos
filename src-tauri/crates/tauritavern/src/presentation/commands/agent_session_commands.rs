use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::run_json_command;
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
            run_json_command(
                "agent_session_handle:load_profile",
                "Failed to load Session profile",
                service.load_session_profile(),
            )
            .await
        }
        AgentSessionRequest::SaveProfile { dto } => {
            run_json_command(
                "agent_session_handle:save_profile",
                "Failed to save Session profile",
                service.save_session_profile(*dto),
            )
            .await
        }
        AgentSessionRequest::Create => {
            run_json_command(
                "agent_session_handle:create",
                "Failed to create Agent Session",
                service.create_session(),
            )
            .await
        }
        AgentSessionRequest::List => {
            run_json_command(
                "agent_session_handle:list",
                "Failed to list Agent Sessions",
                service.list_sessions(),
            )
            .await
        }
        AgentSessionRequest::Rename { dto } => {
            run_json_command(
                "agent_session_handle:rename",
                "Failed to rename Agent Session",
                service.rename_session(dto),
            )
            .await
        }
        AgentSessionRequest::Delete { dto } => {
            run_json_command(
                "agent_session_handle:delete",
                "Failed to delete Agent Session",
                service.delete_session(dto),
            )
            .await
        }
        AgentSessionRequest::Read { dto } => {
            run_json_command(
                "agent_session_handle:read",
                "Failed to read Agent Session",
                service.read_session(dto),
            )
            .await
        }
        AgentSessionRequest::PrepareRun { dto } => {
            run_json_command(
                "agent_session_handle:prepare_run",
                "Failed to prepare Agent Session run",
                service.prepare_session_run(*dto),
            )
            .await
        }
        AgentSessionRequest::StartRun { dto } => {
            run_json_command(
                "agent_session_handle:start_run",
                "Failed to start Agent Session run",
                service.start_session_run(*dto),
            )
            .await
        }
    }
}
