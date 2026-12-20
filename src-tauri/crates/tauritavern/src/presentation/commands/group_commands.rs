use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::run_json_command;
use crate::presentation::errors::CommandError;
use tt_application::dto::group_dto::{CreateGroupDto, DeleteGroupDto, UpdateGroupDto};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum GroupRequest {
    GetAll,
    Get { id: String },
    Create { dto: CreateGroupDto },
    Update { dto: UpdateGroupDto },
    Delete { dto: DeleteGroupDto },
}

#[tauri::command]
pub async fn group_handle(
    request: GroupRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.library.group_service;
    match request {
        GroupRequest::GetAll => {
            run_json_command(
                "group_handle:get_all",
                "Failed to get all groups",
                service.get_all_groups(),
            )
            .await
        }
        GroupRequest::Get { id } => {
            run_json_command(
                format!("group_handle:get {id}"),
                format!("Failed to get group {id}"),
                service.get_group(&id),
            )
            .await
        }
        GroupRequest::Create { dto } => {
            run_json_command(
                format!("group_handle:create {}", dto.name),
                "Failed to create group",
                service.create_group(dto),
            )
            .await
        }
        GroupRequest::Update { dto } => {
            run_json_command(
                format!("group_handle:update {}", dto.id),
                "Failed to update group",
                service.update_group(dto),
            )
            .await
        }
        GroupRequest::Delete { dto } => {
            run_json_command(
                format!("group_handle:delete {}", dto.id),
                "Failed to delete group",
                service.delete_group(dto),
            )
            .await
        }
    }
}
