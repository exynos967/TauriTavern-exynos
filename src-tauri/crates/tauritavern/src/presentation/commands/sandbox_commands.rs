use tauri::State;

use crate::presentation::commands::helpers::log_command;
use crate::presentation::errors::CommandError;
use crate::presentation::web_resources::sandbox_protocol::{
    SandboxDocumentError, SandboxDocumentStore,
};

#[tauri::command]
pub fn register_sandbox_document(
    state: State<'_, SandboxDocumentStore>,
    html: String,
) -> Result<String, CommandError> {
    log_command("register_sandbox_document");
    state.register(html).map_err(|error| match error {
        SandboxDocumentError::DocumentTooLarge { .. } => {
            CommandError::BadRequest(error.to_string())
        }
        SandboxDocumentError::ResourceExhausted { .. } => {
            CommandError::TooManyRequests(error.to_string())
        }
    })
}

#[tauri::command]
pub fn revoke_sandbox_document(
    state: State<'_, SandboxDocumentStore>,
    token: String,
) -> Result<(), CommandError> {
    log_command("revoke_sandbox_document");
    state.revoke(&token);
    Ok(())
}
