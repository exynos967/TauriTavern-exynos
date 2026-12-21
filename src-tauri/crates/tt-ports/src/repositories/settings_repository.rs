use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::value::RawValue;
use tt_contracts::byte_commit::CommitBegin;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::Personas;
use tt_domain::models::settings::revision::{SettingsRevisionTransition, UserSettingsRevision};
use tt_domain::models::settings::{ChatBackupSettings, SettingsSnapshot, TauriTavernSettings};

pub struct SettingsCommitResult {
    pub revision: UserSettingsRevision,
    pub section_hashes: BTreeMap<String, String>,
    pub personas: Personas,
}

/// User settings as read, with the revision of the files they were read from.
pub struct StoredUserSettings {
    pub settings: JsonDocument,
    pub revision: UserSettingsRevision,
    pub section_hashes: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SettingsAggregateSignature(String);

impl SettingsAggregateSignature {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

/// Point-in-time consistent snapshot of all SQLite-backed preset collections (merged with
/// any unmigrated legacy flat preset files) together with their matching authoritative
/// optimistic-locking `preset_revisions`.
#[derive(Debug, Default)]
pub struct PresetsSettingsSnapshot {
    pub koboldai_settings: Vec<String>,
    pub koboldai_setting_names: Vec<String>,
    pub novelai_settings: Vec<String>,
    pub novelai_setting_names: Vec<String>,
    pub openai_settings: Vec<String>,
    pub openai_setting_names: Vec<String>,
    pub textgen_settings: Vec<String>,
    pub textgen_setting_names: Vec<String>,
    pub instruct_presets: Vec<Box<RawValue>>,
    pub context_presets: Vec<Box<RawValue>>,
    pub sysprompt_presets: Vec<Box<RawValue>>,
    pub reasoning_presets: Vec<Box<RawValue>>,
    pub preset_revisions: BTreeMap<String, BTreeMap<String, i64>>,
}

#[async_trait]
pub trait SettingsRepository: Send + Sync {
    async fn save_tauritavern_settings(
        &self,
        settings: &TauriTavernSettings,
    ) -> Result<(), DomainError>;
    async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError>;
    /// Writes the initial settings with `chat_backups`, keeping the originals.
    async fn reset_tauritavern_settings(
        &self,
        chat_backups: ChatBackupSettings,
    ) -> Result<(), DomainError>;

    /// Persona tables in the document are returned, not stored.
    async fn save_user_settings(&self, settings: JsonDocument) -> Result<Personas, DomainError>;
    async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError>;
    /// Writes the factory settings except the Persona state, with `firstRun` false and
    /// `disabled_extensions` added to the disabled list.
    async fn reset_user_settings(&self, disabled_extensions: &[String]) -> Result<(), DomainError>;

    async fn begin_commit(
        &self,
        expected: Option<UserSettingsRevision>,
    ) -> Result<CommitBegin, DomainError>;
    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError>;
    async fn finish_commit(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<SettingsCommitResult, DomainError>;
    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError>;

    /// Atomically persists a subset of user settings sections, validating optimistic-lock hashes
    /// only for the submitted sections so concurrent edits to disjoint sections never conflict.
    async fn commit_sections(
        &self,
        _sections: BTreeMap<String, JsonDocument>,
        _expected_section_hashes: BTreeMap<String, String>,
    ) -> Result<SettingsCommitResult, DomainError> {
        Err(DomainError::InternalError(
            "commit_sections is not supported by this SettingsRepository".to_string(),
        ))
    }

    /// Reads the authoritative decoupled global variables map without acquiring a write lock or
    /// merging unrelated settings sections.
    async fn load_global_variables(
        &self,
    ) -> Result<serde_json::Map<String, serde_json::Value>, DomainError> {
        let stored = self.load_user_settings().await?;
        stored
            .settings
            .get(&["extension_settings", "variables", "global"])
            .map_err(|e| DomainError::InvalidData(format!("Invalid global variables: {e}")))
            .map(Option::unwrap_or_default)
    }

    /// Reads the authoritative decoupled global variables map together with the current settings
    /// revision from a single consistent snapshot.
    async fn load_global_variables_and_revision(
        &self,
    ) -> Result<
        (
            serde_json::Map<String, serde_json::Value>,
            UserSettingsRevision,
        ),
        DomainError,
    > {
        let stored = self.load_user_settings().await?;
        let vars = stored
            .settings
            .get(&["extension_settings", "variables", "global"])
            .map_err(|e| DomainError::InvalidData(format!("Invalid global variables: {e}")))?
            .unwrap_or_default();
        Ok((vars, stored.revision))
    }

    async fn create_snapshot(&self, settings: JsonDocument) -> Result<String, DomainError>;
    async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError>;
    async fn load_snapshot(&self, name: &str) -> Result<JsonDocument, DomainError>;

    async fn get_sillytavern_settings_signature(
        &self,
    ) -> Result<SettingsAggregateSignature, DomainError>;

    async fn get_themes(&self) -> Result<Vec<Box<RawValue>>, DomainError>;
    async fn get_moving_ui_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError>;
    async fn get_quick_reply_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError>;
    async fn get_instruct_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError>;
    async fn get_context_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError>;
    async fn get_sysprompt_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError>;
    async fn get_reasoning_presets(&self) -> Result<Vec<Box<RawValue>>, DomainError>;

    async fn get_koboldai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError>;
    async fn get_novelai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError>;
    async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError>;
    async fn get_textgen_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError>;

    /// Authoritative optimistic-locking revisions for presets grouped by canonical API ID
    /// (`PresetType::to_api_id()`) and preset name (`0` for unmigrated legacy flat files).
    async fn get_preset_revisions(
        &self,
    ) -> Result<BTreeMap<String, BTreeMap<String, i64>>, DomainError> {
        Ok(BTreeMap::new())
    }

    /// Reads all preset payloads together with their authoritative `preset_revisions` from a
    /// single consistent snapshot so preset bodies and revisions can never diverge across
    /// concurrent writes.
    async fn get_presets_snapshot(&self) -> Result<PresetsSettingsSnapshot, DomainError>;

    async fn get_world_names(&self) -> Result<Vec<String>, DomainError>;

    /// Reads an arbitrary JSON blob from `native_settings` (e.g. `template_global_vars`).
    async fn load_native_json(&self, _key: &str) -> Result<Option<String>, DomainError> {
        Ok(None)
    }

    /// Writes an arbitrary JSON blob into `native_settings`.
    async fn save_native_json(&self, _key: &str, _raw_json: &str) -> Result<(), DomainError> {
        Ok(())
    }

    /// Atomically updates `world_info_settings.world_info.globalSelect` inside a single settings
    /// transaction without overwriting unrelated concurrent settings updates, returning the updated
    /// list together with the authoritative settings revision transition.
    async fn update_global_worldbooks(
        &self,
        names: Vec<String>,
    ) -> Result<(Vec<String>, SettingsRevisionTransition), DomainError>;
}
