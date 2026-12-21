use std::sync::Arc;

use serde_json::Value;
use tauri::{State, WebviewWindow};

use crate::app::AppState;
use crate::presentation::commands::helpers::{
    ensure_ios_policy_allows, log_command, normalize_request_id,
};
use crate::presentation::errors::CommandError;
use tt_application::dto::stable_diffusion_dto::SdRouteResponseDto;

const RETIRED_SD_MESSAGE: &str = "Built-in Stable Diffusion backend has been retired; connect ComfyUI or image generation externally via MCP servers or UserEndpointAccess scripts.";

#[tauri::command]
pub async fn sd_handle(
    request_id: String,
    path: String,
    _body: Value,
    _locale: String,
    _window: WebviewWindow,
    app_state: State<'_, Arc<AppState>>,
) -> Result<SdRouteResponseDto, CommandError> {
    let request_id = normalize_request_id(&request_id)?;
    log_command(format!("sd_handle {} {} (retired)", request_id, path));

    ensure_ios_policy_allows(
        &app_state.ios_policy,
        app_state.ios_policy.capabilities.ai.image_generation,
        "ai.image_generation",
    )?;

    Err(CommandError::BadRequest(RETIRED_SD_MESSAGE.to_string()))
}

#[tauri::command]
pub fn cancel_sd_request(
    request_id: String,
    _app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    let request_id = normalize_request_id(&request_id)?;
    log_command(format!("cancel_sd_request {} (retired)", request_id));
    Ok(())
}
