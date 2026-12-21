use std::sync::Arc;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;
use tt_domain::models::script::ScriptScopeKind;
use tt_ports::repositories::preset_repository::PresetRepository;

use crate::services::script_service::ScriptService;

/// Service for managing presets
pub struct PresetService {
    preset_repository: Arc<dyn PresetRepository>,
    script_service: Option<Arc<ScriptService>>,
}

impl PresetService {
    /// Create a new PresetService
    pub fn new(preset_repository: Arc<dyn PresetRepository>) -> Self {
        Self {
            preset_repository,
            script_service: None,
        }
    }

    pub fn with_script_service(mut self, script_service: Arc<ScriptService>) -> Self {
        self.script_service = Some(script_service);
        self
    }

    pub async fn save_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
        preset_json: &str,
    ) -> Result<(), DomainError> {
        self.save_preset_with_revision(name, preset_type, preset_json, None)
            .await
            .map(|_| ())
    }

    pub async fn save_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
        preset_json: &str,
        expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
        tracing::debug!("Saving preset: {} (type: {})", name, preset_type);

        let preset = JsonDocument::parse(preset_json.as_bytes())
            .map_err(|error| DomainError::InvalidData(format!("Invalid preset JSON: {error}")))?;
        let revision = self
            .preset_repository
            .save_preset_with_revision(name, preset_type, preset, expected_revision)
            .await?;

        tracing::debug!("Preset saved successfully: {} (rev={})", name, revision);
        Ok(revision)
    }

    pub async fn get_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<(JsonDocument, i64)>, DomainError> {
        self.preset_repository
            .get_preset_with_revision(name, preset_type)
            .await
    }

    pub async fn get_preset_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<i64>, DomainError> {
        self.preset_repository
            .get_preset_revision(name, preset_type)
            .await
    }

    /// Delete a preset
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the preset to delete
    /// * `preset_type` - Type of the preset
    ///
    /// # Returns
    ///
    /// * `Result<(), DomainError>` - Success or error
    pub async fn delete_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<(), DomainError> {
        tracing::debug!("Deleting preset: {} (type: {})", name, preset_type);

        if !self
            .preset_repository
            .preset_exists(name, preset_type)
            .await?
        {
            return Err(DomainError::NotFound(format!("Preset not found: {}", name)));
        }

        // Delete preset scripts first so a SQLite script-cleanup error fails fast without
        // leaving orphaned scripts behind a deleted preset (P1-R3-09).
        if *preset_type == PresetType::OpenAI
            && let Some(script_service) = &self.script_service
        {
            script_service
                .delete_scope_exact(ScriptScopeKind::Preset, name)
                .await
                .map_err(|err| {
                    DomainError::InternalError(format!(
                        "Failed to clean up preset `{name}` scripts before deletion: {err}"
                    ))
                })?;
        }

        // Delete the preset
        self.preset_repository
            .delete_preset(name, preset_type)
            .await?;

        tracing::debug!("Preset deleted successfully: {}", name);
        Ok(())
    }

    /// Restore a default preset
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the preset to restore
    /// * `preset_type` - Type of the preset
    ///
    /// # Returns
    ///
    /// * `Result<Option<JsonDocument>, DomainError>` - The bundled document if found, None otherwise
    pub async fn restore_default_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        tracing::debug!("Restoring default preset: {} (type: {})", name, preset_type);

        let default_preset = self
            .preset_repository
            .get_default_preset(name, preset_type)
            .await?;

        if default_preset.is_some() {
            tracing::debug!("Default preset found for restoration: {}", name);
        } else {
            tracing::debug!("Default preset not found: {}", name);
        }

        Ok(default_preset)
    }

    /// Check if a preset exists
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the preset
    /// * `preset_type` - Type of the preset
    ///
    /// # Returns
    ///
    /// * `Result<bool, DomainError>` - True if preset exists, false otherwise
    pub async fn preset_exists(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<bool, DomainError> {
        tracing::debug!(
            "Checking if preset exists: {} (type: {})",
            name,
            preset_type
        );

        let exists = self
            .preset_repository
            .preset_exists(name, preset_type)
            .await?;

        tracing::debug!("Preset {} exists: {}", name, exists);

        Ok(exists)
    }
}
