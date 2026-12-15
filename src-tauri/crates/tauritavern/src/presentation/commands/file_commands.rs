use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::presentation::commands::helpers::{log_command, map_command_error, to_json_value};
use crate::presentation::errors::CommandError;
use tt_application::services::user_file_service::UserFileService;
use tt_domain::models::filename::sanitize_filename as sanitize_filename_contract;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum UserFileRequest {
    #[serde(rename_all = "camelCase")]
    SanitizeFilename {
        file_name: String,
    },
    #[serde(rename_all = "camelCase")]
    Upload {
        name: String,
        data_base64: String,
    },
    Delete {
        path: String,
    },
    Verify {
        urls: Vec<String>,
    },
}

#[tauri::command]
pub async fn user_file_handle(
    request: UserFileRequest,
    user_files: State<'_, Arc<UserFileService>>,
) -> Result<Value, CommandError> {
    match request {
        UserFileRequest::SanitizeFilename { file_name } => {
            log_command(format!("user_file_handle:sanitize_filename {file_name}"));
            if file_name.is_empty() {
                return Err(CommandError::BadRequest(
                    "No fileName specified".to_string(),
                ));
            }
            to_json_value(sanitize_filename_contract(&file_name))
        }
        UserFileRequest::Upload { name, data_base64 } => {
            log_command(format!("user_file_handle:upload {name}"));
            let result = user_files
                .upload_user_file(&name, &data_base64)
                .await
                .map_err(map_command_error("Failed to upload user file"))?;
            to_json_value(result)
        }
        UserFileRequest::Delete { path } => {
            log_command(format!("user_file_handle:delete {path}"));
            user_files
                .delete_user_file(&path)
                .await
                .map_err(map_command_error("Failed to delete user file"))?;
            Ok(Value::Null)
        }
        UserFileRequest::Verify { urls } => {
            log_command(format!("user_file_handle:verify {}", urls.len()));
            let result = user_files
                .verify_user_files(urls)
                .await
                .map_err(map_command_error("Failed to verify user files"))?;
            to_json_value(result)
        }
    }
}
