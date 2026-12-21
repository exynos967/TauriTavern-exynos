use async_trait::async_trait;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;

/// Repository interface for preset management
#[async_trait]
pub trait PresetRepository: Send + Sync {
    /// The stored document carries `name`, in place when it already has one.
    async fn save_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
        preset: JsonDocument,
    ) -> Result<(), DomainError>;

    /// Save a preset with optional optimistic locking (`expected_revision`).
    /// When `Some(expected)` is supplied, atomically validates `current_revision == expected`
    /// (`0` for a brand-new preset) inside the SQLite write transaction and fails with
    /// `DomainError::Conflict` on mismatch. Returns the newly committed revision.
    async fn save_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
        preset: JsonDocument,
        _expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
        self.save_preset(name, preset_type, preset).await?;
        Ok(0)
    }

    /// Delete a preset by name and type
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the preset to delete
    /// * `preset_type` - Type of the preset
    ///
    /// # Returns
    ///
    /// * `Result<(), DomainError>` - Success or error
    async fn delete_preset(&self, name: &str, preset_type: &PresetType) -> Result<(), DomainError>;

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
    async fn preset_exists(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<bool, DomainError>;

    /// Get a preset by name and type
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the preset
    /// * `preset_type` - Type of the preset
    ///
    /// # Returns
    ///
    /// * `Result<Option<JsonDocument>, DomainError>` - The stored document if found, None otherwise
    async fn get_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError>;

    /// Get a stored preset together with its monotonic SQLite revision from one read snapshot.
    async fn get_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<(JsonDocument, i64)>, DomainError> {
        Ok(self
            .get_preset(name, preset_type)
            .await?
            .map(|doc| (doc, 0)))
    }

    /// Read only the current monotonic revision of a stored preset (`None` when absent).
    async fn get_preset_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<i64>, DomainError> {
        Ok(self
            .get_preset_with_revision(name, preset_type)
            .await?
            .map(|(_, rev)| rev))
    }

    /// Get a default preset by name and type from the content system
    ///
    /// # Arguments
    ///
    /// * `name` - Name of the default preset
    /// * `preset_type` - Type of the preset
    ///
    /// # Returns
    ///
    /// * `Result<Option<JsonDocument>, DomainError>` - The bundled document if found, None otherwise
    async fn get_default_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError>;
}
