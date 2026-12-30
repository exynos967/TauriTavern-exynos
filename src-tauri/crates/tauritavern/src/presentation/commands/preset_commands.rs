use std::sync::Arc;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{
    log_command, log_user_visible_error, map_command_error,
};
use crate::presentation::errors::CommandError;
use tt_application::dto::preset_dto::{
    DeletePresetDto, RestorePresetDto, RestorePresetResponseDto, SavePresetDto,
    SavePresetResponseDto,
};
use tt_domain::models::preset::PresetType;

const SKILL_SOURCE_KIND_PRESET: &str = "preset";

/// Read only the revision to bind an import confirmation to one stored preset.
#[tauri::command]
pub async fn get_preset_revision(
    app_state: State<'_, Arc<AppState>>,
    api_id: String,
    name: String,
) -> Result<Option<i64>, CommandError> {
    let preset_type = preset_type_from_api_id(&api_id)?;
    app_state
        .services
        .library
        .preset_service
        .get_preset_revision(&name, &preset_type)
        .await
        .map_err(map_command_error("Failed to read preset revision"))
}

/// Save a preset
#[tauri::command]
pub async fn save_preset(
    app_state: State<'_, Arc<AppState>>,
    dto: SavePresetDto,
) -> Result<SavePresetResponseDto, CommandError> {
    log_command(format!("save_preset {} {}", dto.api_id, dto.name));

    // Validate input
    if dto.name.trim().is_empty() {
        tracing::warn!("Preset name is empty");
        return Err(CommandError::BadRequest(
            "Preset name cannot be empty".to_string(),
        ));
    }
    if let Some(expected_revision) = dto.expected_revision
        && expected_revision < 0
    {
        tracing::warn!("Negative preset expected_revision: {}", expected_revision);
        return Err(CommandError::BadRequest(
            "expected_revision cannot be negative".to_string(),
        ));
    }

    let preset_type = preset_type_from_api_id(&dto.api_id)?;

    // Save preset (with optional optimistic locking via `expected_revision`)
    let revision = app_state
        .services
        .library
        .preset_service
        .save_preset_with_revision(
            &dto.name,
            &preset_type,
            &dto.preset_json,
            dto.expected_revision,
        )
        .await
        .map_err(map_command_error("Failed to save preset"))?;

    tracing::debug!("Preset saved successfully: {} (rev={})", dto.name, revision);
    Ok(SavePresetResponseDto::with_revision(dto.name, revision))
}

/// Delete a preset
#[tauri::command]
pub async fn delete_preset(
    app_state: State<'_, Arc<AppState>>,
    dto: DeletePresetDto,
) -> Result<(), CommandError> {
    log_command(format!("delete_preset {} {}", dto.api_id, dto.name));

    // Validate input
    if dto.name.trim().is_empty() {
        tracing::warn!("Preset name is empty");
        return Err(CommandError::BadRequest(
            "Preset name cannot be empty".to_string(),
        ));
    }

    // Get preset type
    let preset_type = preset_type_from_api_id(&dto.api_id)?;

    // Delete preset
    app_state
        .services
        .library
        .preset_service
        .delete_preset(&dto.name, &preset_type)
        .await
        .map_err(map_command_error("Failed to delete preset"))?;

    let source_id = preset_skill_source_id(preset_type.to_api_id(), &dto.name);
    let deleted_skills = app_state
        .services
        .library
        .skill_service
        .delete_skills_for_source(SKILL_SOURCE_KIND_PRESET, &source_id)
        .await
        .map_err(map_command_error(format!(
            "Failed to delete Agent Skills linked to preset '{}'",
            dto.name
        )))?;
    if !deleted_skills.is_empty() {
        tracing::debug!(
            "Deleted {} Agent Skill(s) linked to preset '{}': {}",
            deleted_skills.len(),
            dto.name,
            deleted_skills.join(", ")
        );
    }

    tracing::debug!("Preset deleted successfully: {}", dto.name);
    Ok(())
}

/// Restore a default preset
#[tauri::command]
pub async fn restore_preset(
    app_state: State<'_, Arc<AppState>>,
    dto: RestorePresetDto,
) -> Result<RestorePresetResponseDto, CommandError> {
    log_command(format!("restore_preset {} {}", dto.api_id, dto.name));

    // Validate input
    if dto.name.trim().is_empty() {
        tracing::warn!("Preset name is empty");
        return Err(CommandError::BadRequest(
            "Preset name cannot be empty".to_string(),
        ));
    }

    // Get preset type
    let preset_type = preset_type_from_api_id(&dto.api_id)?;

    // Try to restore default preset
    match app_state
        .services
        .library
        .preset_service
        .restore_default_preset(&dto.name, &preset_type)
        .await
    {
        Ok(Some(default_preset)) => {
            tracing::debug!("Default preset found for restoration: {}", dto.name);
            Ok(RestorePresetResponseDto::new(true, default_preset))
        }
        Ok(None) => {
            tracing::debug!("Default preset not found: {}", dto.name);
            Ok(RestorePresetResponseDto::not_found())
        }
        Err(e) => Err(map_command_error("Failed to restore preset")(e)),
    }
}

fn preset_type_from_api_id(api_id: &str) -> Result<PresetType, CommandError> {
    PresetType::from_api_id(api_id).ok_or_else(|| {
        let message = format!("Unknown API ID: {}", api_id);
        log_user_visible_error(&message);
        CommandError::BadRequest(message)
    })
}

fn preset_skill_source_id(api_id: &str, name: &str) -> String {
    format!("preset:{}:{}", api_id.trim(), name.trim())
}
