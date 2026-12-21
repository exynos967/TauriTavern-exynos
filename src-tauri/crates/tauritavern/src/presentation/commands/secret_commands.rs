use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, run_json_command, to_json_value};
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
    let service = &app_state.services.library.secret_service;
    match request {
        SecretRequest::Write { dto } => {
            run_json_command(
                format!("secret_handle:write {}", dto.key),
                format!("Failed to write secret {}", dto.key),
                service.write_secret(&dto.key, &dto.value, dto.label.as_deref()),
            )
            .await
        }
        SecretRequest::ReadState => {
            run_json_command(
                "secret_handle:read_state",
                "Failed to read secret state",
                service.read_secret_state(),
            )
            .await
        }
        SecretRequest::ReadSettings => {
            log_command("secret_handle:read_settings");
            to_json_value(service.read_settings())
        }
        SecretRequest::View => {
            run_json_command(
                "secret_handle:view",
                "Failed to view secrets",
                service.view_secrets(),
            )
            .await
        }
        SecretRequest::Find { dto } => {
            run_json_command(
                format!("secret_handle:find {}", dto.key),
                format!("Failed to find secret {}", dto.key),
                service.find_secret(&dto.key, dto.id.as_deref()),
            )
            .await
        }
        SecretRequest::Delete { dto } => {
            run_json_command(
                format!("secret_handle:delete {}", dto.key),
                format!("Failed to delete secret {}", dto.key),
                service.delete_secret(&dto.key, dto.id.as_deref()),
            )
            .await
        }
        SecretRequest::Rotate { dto } => {
            run_json_command(
                format!("secret_handle:rotate {}", dto.key),
                format!("Failed to rotate secret {}", dto.key),
                service.rotate_secret(&dto.key, &dto.id),
            )
            .await
        }
        SecretRequest::Rename { dto } => {
            run_json_command(
                format!("secret_handle:rename {}", dto.key),
                format!("Failed to rename secret {}", dto.key),
                service.rename_secret(&dto.key, &dto.id, &dto.label),
            )
            .await
        }
    }
}
