use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error, to_json_value};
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
    let service = &app_state.services.group_service;
    match request {
        GroupRequest::GetAll => {
            log_command("group_handle:get_all");
            let groups = service
                .get_all_groups()
                .await
                .map_err(map_command_error("Failed to get all groups"))?;
            to_json_value(groups)
        }
        GroupRequest::Get { id } => {
            log_command(format!("group_handle:get {id}"));
            let group = service
                .get_group(&id)
                .await
                .map_err(map_command_error(format!("Failed to get group {id}")))?;
            to_json_value(group)
        }
        GroupRequest::Create { dto } => {
            log_command(format!("group_handle:create {}", dto.name));
            let group = service
                .create_group(dto)
                .await
                .map_err(map_command_error("Failed to create group"))?;
            to_json_value(group)
        }
        GroupRequest::Update { dto } => {
            log_command(format!("group_handle:update {}", dto.id));
            let group = service
                .update_group(dto)
                .await
                .map_err(map_command_error("Failed to update group"))?;
            to_json_value(group)
        }
        GroupRequest::Delete { dto } => {
            log_command(format!("group_handle:delete {}", dto.id));
            service
                .delete_group(dto)
                .await
                .map_err(map_command_error("Failed to delete group"))?;
            Ok(Value::Null)
        }
    }
}
