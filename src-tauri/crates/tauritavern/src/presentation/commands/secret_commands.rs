use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error, to_json_value};
use crate::presentation::errors::CommandError;
use tt_application::dto::secret_dto::{
    DeleteSecretDto, FindSecretDto, RenameSecretDto, RotateSecretDto, WriteSecretDto,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SecretRequest {
    Write { dto: WriteSecretDto },
    ReadState,
    ReadSettings,
    View,
    Find { dto: FindSecretDto },
    Delete { dto: DeleteSecretDto },
    Rotate { dto: RotateSecretDto },
    Rename { dto: RenameSecretDto },
}

#[tauri::command]
pub async fn secret_handle(
    request: SecretRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.secret_service;
    match request {
        SecretRequest::Write { dto } => {
            log_command(format!("secret_handle:write {}", dto.key));
            let id = service
                .write_secret(&dto.key, &dto.value, dto.label.as_deref())
                .await
                .map_err(map_command_error(format!(
                    "Failed to write secret {}",
                    dto.key
                )))?;
            to_json_value(id)
        }
        SecretRequest::ReadState => {
            log_command("secret_handle:read_state");
            let state = service
                .read_secret_state()
                .await
                .map_err(map_command_error("Failed to read secret state"))?;
            to_json_value(state)
        }
        SecretRequest::ReadSettings => {
            log_command("secret_handle:read_settings");
            to_json_value(service.read_settings())
        }
        SecretRequest::View => {
            log_command("secret_handle:view");
            let secrets = service
                .view_secrets()
                .await
                .map_err(map_command_error("Failed to view secrets"))?;
            to_json_value(secrets)
        }
        SecretRequest::Find { dto } => {
            log_command(format!("secret_handle:find {}", dto.key));
            let found = service
                .find_secret(&dto.key, dto.id.as_deref())
                .await
                .map_err(map_command_error(format!(
                    "Failed to find secret {}",
                    dto.key
                )))?;
            to_json_value(found)
        }
        SecretRequest::Delete { dto } => {
            log_command(format!("secret_handle:delete {}", dto.key));
            service
                .delete_secret(&dto.key, dto.id.as_deref())
                .await
                .map_err(map_command_error(format!(
                    "Failed to delete secret {}",
                    dto.key
                )))?;
            Ok(Value::Null)
        }
        SecretRequest::Rotate { dto } => {
            log_command(format!("secret_handle:rotate {}", dto.key));
            service
                .rotate_secret(&dto.key, &dto.id)
                .await
                .map_err(map_command_error(format!(
                    "Failed to rotate secret {}",
                    dto.key
                )))?;
            Ok(Value::Null)
        }
        SecretRequest::Rename { dto } => {
            log_command(format!("secret_handle:rename {}", dto.key));
            service
                .rename_secret(&dto.key, &dto.id, &dto.label)
                .await
                .map_err(map_command_error(format!(
                    "Failed to rename secret {}",
                    dto.key
                )))?;
            Ok(Value::Null)
        }
    }
}
