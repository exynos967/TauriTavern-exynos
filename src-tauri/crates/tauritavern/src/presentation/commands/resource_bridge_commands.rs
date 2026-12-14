use std::sync::Arc;

use tauri::State;

use crate::presentation::errors::CommandError;
use tt_application::services::bundled_template_service::BundledTemplateService;

/// Read a frontend template file from bundled resources.
#[tauri::command]
pub async fn read_frontend_template(
    name: String,
    templates: State<'_, Arc<BundledTemplateService>>,
) -> Result<String, CommandError> {
    let templates = Arc::clone(templates.inner());
    tauri::async_runtime::spawn_blocking(move || templates.read_frontend_template(&name))
        .await
        .map_err(|error| {
            CommandError::InternalServerError(format!(
                "Frontend template read task failed: {error}"
            ))
        })?
        .map_err(CommandError::from)
}

/// Read a built-in extension template file from bundled resources.
#[tauri::command]
pub async fn read_frontend_extension_template(
    extension: String,
    name: String,
    templates: State<'_, Arc<BundledTemplateService>>,
) -> Result<String, CommandError> {
    let templates = Arc::clone(templates.inner());
    tauri::async_runtime::spawn_blocking(move || {
        templates.read_frontend_extension_template(&extension, &name)
    })
    .await
    .map_err(|error| {
        CommandError::InternalServerError(format!(
            "Frontend extension template read task failed: {error}"
        ))
    })?
    .map_err(CommandError::from)
}
