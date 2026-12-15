use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;

use crate::errors::ApplicationError;
use crate::services::agent_workspace_lifecycle_service::AgentRunActivity;
use crate::services::data_change_reconciler::DataChangeReconciler;
use crate::services::sync_job_coordinator::SyncHostEvents;
use tt_contracts::sync::SyncJobEvent;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::preset::PresetType;
use tt_domain::models::secret::Secrets;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::secret_repository::SecretRepository;

pub(crate) struct TestSecretRepository {
    fallback: Option<String>,
    entries: HashMap<(String, Option<String>), String>,
    ignore_id: bool,
}

impl TestSecretRepository {
    pub(crate) fn empty() -> Self {
        Self {
            fallback: None,
            entries: HashMap::new(),
            ignore_id: false,
        }
    }

    pub(crate) fn always(value: impl Into<String>) -> Self {
        Self {
            fallback: Some(value.into()),
            entries: HashMap::new(),
            ignore_id: false,
        }
    }

    pub(crate) fn active(key: &str, value: &str) -> Self {
        Self::with_entries(&[(key, None, value)])
    }

    pub(crate) fn with_entries(entries: &[(&str, Option<&str>, &str)]) -> Self {
        Self {
            fallback: None,
            entries: entries
                .iter()
                .map(|(key, id, value)| {
                    (
                        ((*key).to_string(), (*id).map(str::to_string)),
                        (*value).to_string(),
                    )
                })
                .collect(),
            ignore_id: false,
        }
    }

    pub(crate) fn from_active_pairs(entries: &[(&str, &str)]) -> Self {
        Self {
            fallback: None,
            entries: entries
                .iter()
                .map(|(key, value)| (((*key).to_string(), None), (*value).to_string()))
                .collect(),
            ignore_id: true,
        }
    }
}

#[async_trait]
impl SecretRepository for TestSecretRepository {
    async fn save(&self, _secrets: &Secrets) -> Result<(), DomainError> {
        unreachable!("unexpected SecretRepository::save in test")
    }

    async fn load(&self) -> Result<Secrets, DomainError> {
        unreachable!("unexpected SecretRepository::load in test")
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        Ok(())
    }

    async fn write_secret(
        &self,
        _key: &str,
        _value: &str,
        _label: &str,
    ) -> Result<String, DomainError> {
        unreachable!("unexpected SecretRepository::write_secret in test")
    }

    async fn read_secret(
        &self,
        key: &str,
        id: Option<&str>,
    ) -> Result<Option<String>, DomainError> {
        let lookup_id = if self.ignore_id {
            None
        } else {
            id.map(str::to_string)
        };
        if let Some(value) = self.entries.get(&(key.to_string(), lookup_id)) {
            return Ok(Some(value.clone()));
        }
        Ok(self.fallback.clone())
    }

    async fn delete_secret(&self, _key: &str, _id: Option<&str>) -> Result<(), DomainError> {
        unreachable!("unexpected SecretRepository::delete_secret in test")
    }

    async fn rotate_secret(&self, _key: &str, _id: &str) -> Result<(), DomainError> {
        unreachable!("unexpected SecretRepository::rotate_secret in test")
    }

    async fn rename_secret(&self, _key: &str, _id: &str, _label: &str) -> Result<(), DomainError> {
        unreachable!("unexpected SecretRepository::rename_secret in test")
    }
}

pub(crate) enum TestReconciler {
    Noop,
    Unused,
    Fail(String),
}

impl TestReconciler {
    pub(crate) fn noop() -> Arc<Self> {
        Arc::new(Self::Noop)
    }

    pub(crate) fn unused() -> Arc<Self> {
        Arc::new(Self::Unused)
    }

    pub(crate) fn failing(message: impl Into<String>) -> Arc<Self> {
        Arc::new(Self::Fail(message.into()))
    }
}

#[async_trait]
impl DataChangeReconciler for TestReconciler {
    async fn reconcile(&self, _reason: &str) -> Result<(), DomainError> {
        match self {
            Self::Noop => Ok(()),
            Self::Unused => unreachable!("unexpected DataChangeReconciler::reconcile in test"),
            Self::Fail(message) => Err(DomainError::InternalError(message.clone())),
        }
    }
}

pub(crate) struct NoopSyncJobEvents;

#[async_trait]
impl SyncHostEvents for NoopSyncJobEvents {
    fn publish_sync_job(&self, _event: SyncJobEvent) {}

    fn publish_automation_status(
        &self,
        _status: tt_contracts::sync_automation::SyncAutomationStatus,
    ) {
    }

    fn publish_automation_toast(
        &self,
        _event: tt_contracts::sync_automation::SyncAutomationToastEvent,
    ) {
    }

    fn report_lan_server_error(&self, _message: String) {}

    fn pairing_completed(&self) {}

    async fn set_lan_discovery_enabled(&self, _enabled: bool) -> Result<(), DomainError> {
        Ok(())
    }

    fn publish_lan_devices_changed(
        &self,
        _devices: Vec<tt_contracts::lan_discovery::LanDiscoveredDevice>,
    ) {
    }
}

pub(crate) struct StaticRunActivity {
    active_run_ids: Vec<String>,
}

impl StaticRunActivity {
    pub(crate) fn none() -> Arc<Self> {
        Arc::new(Self {
            active_run_ids: Vec::new(),
        })
    }

    pub(crate) fn with_active(run_ids: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            active_run_ids: run_ids,
        })
    }
}

#[async_trait]
impl AgentRunActivity for StaticRunActivity {
    async fn active_run_ids(&self) -> Result<Vec<String>, ApplicationError> {
        Ok(self.active_run_ids.clone())
    }

    async fn active_run_ids_for_workspace(
        &self,
        _workspace_id: &str,
    ) -> Result<Vec<String>, ApplicationError> {
        Ok(self.active_run_ids.clone())
    }
}

#[derive(Default)]
pub(crate) struct StubPresetRepository {
    pub(crate) user_openai: BTreeSet<String>,
    pub(crate) default_openai: BTreeSet<String>,
    pub(crate) document: Option<JsonDocument>,
}

impl StubPresetRepository {
    pub(crate) fn with_user_openai(name: &str) -> Self {
        let mut user_openai = BTreeSet::new();
        user_openai.insert(name.to_string());
        Self {
            user_openai,
            default_openai: BTreeSet::new(),
            document: None,
        }
    }

    fn preset_document(&self) -> JsonDocument {
        self.document.clone().unwrap_or_else(|| {
            JsonDocument::parse(br#"{"chat_completion_source":"openai"}"#).unwrap()
        })
    }
}

#[async_trait]
impl PresetRepository for StubPresetRepository {
    async fn save_preset(
        &self,
        _name: &str,
        _preset_type: &PresetType,
        _preset: JsonDocument,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    async fn delete_preset(
        &self,
        _name: &str,
        _preset_type: &PresetType,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    async fn preset_exists(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<bool, DomainError> {
        Ok(*preset_type == PresetType::OpenAI && self.user_openai.contains(name))
    }

    async fn get_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        if *preset_type == PresetType::OpenAI && self.user_openai.contains(name) {
            return Ok(Some(self.preset_document()));
        }
        Ok(None)
    }

    async fn get_default_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        if *preset_type == PresetType::OpenAI && self.default_openai.contains(name) {
            return Ok(Some(self.preset_document()));
        }
        Ok(None)
    }
}
