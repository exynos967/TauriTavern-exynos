use std::path::PathBuf;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use ttsync_contract::dataset::DATASET_POLICY_VERSION;
use ttsync_core::dataset::{lumen_tavern_default_selection, supported_dataset_ids};

use crate::json_file::{read_json_file, write_json_file};
use tt_contracts::sync_automation::{
    ScheduledSyncRule, SyncAutomationConfig, migrate_legacy_scheduled_sync_rule,
};
use tt_domain::errors::DomainError;
use tt_ports::sync_automation::{LoadedScheduledSyncRule, SyncAutomationRuleRepository};

pub struct SyncAutomationStore {
    config_path: PathBuf,
}

impl SyncAutomationStore {
    pub fn new(default_user_dir: PathBuf) -> Self {
        Self {
            config_path: default_user_dir
                .join("user")
                .join("lan-sync")
                .join("automation.json"),
        }
    }

    pub async fn load_or_create_rule(&self) -> Result<LoadedScheduledSyncRule, DomainError> {
        if self.config_path.is_file() {
            let value = read_json_file::<Value>(&self.config_path).await?;
            let loaded = decode_rule(value)?;
            return Ok(loaded);
        }

        let rule = default_scheduled_sync_rule();
        write_json_file(&self.config_path, &rule).await?;
        Ok(LoadedScheduledSyncRule::new(rule))
    }

    pub async fn save_rule(&self, rule: &ScheduledSyncRule) -> Result<(), DomainError> {
        write_json_file(&self.config_path, rule).await
    }
}

#[async_trait]
impl SyncAutomationRuleRepository for SyncAutomationStore {
    async fn load_or_create_rule(&self) -> Result<LoadedScheduledSyncRule, DomainError> {
        SyncAutomationStore::load_or_create_rule(self).await
    }

    async fn save_rule(&self, rule: &ScheduledSyncRule) -> Result<(), DomainError> {
        SyncAutomationStore::save_rule(self, rule).await
    }
}

#[derive(Deserialize)]
struct LegacySyncAutomationConfig {
    #[serde(default, alias = "lanServerAutoStart")]
    lan_server_auto_start: bool,
    #[serde(default, alias = "autoSyncEnabled")]
    auto_sync_enabled: bool,
    #[serde(default = "legacy_default_interval_minutes", alias = "intervalMinutes")]
    interval_minutes: u16,
    #[serde(default)]
    target: Option<tt_contracts::sync_automation::SyncAutomationTarget>,
    #[serde(default, alias = "syncMode")]
    sync_mode: ttsync_contract::sync::SyncMode,
    #[serde(default = "lumen_tavern_default_selection")]
    selection: ttsync_contract::dataset::DatasetSelection,
}

impl From<LegacySyncAutomationConfig> for SyncAutomationConfig {
    fn from(value: LegacySyncAutomationConfig) -> Self {
        SyncAutomationConfig {
            lan_server_auto_start: value.lan_server_auto_start,
            auto_sync_enabled: value.auto_sync_enabled,
            interval_minutes: value.interval_minutes,
            target: value.target,
            sync_mode: value.sync_mode,
            selection: value.selection,
        }
    }
}

fn decode_rule(value: Value) -> Result<LoadedScheduledSyncRule, DomainError> {
    let is_legacy = value.get("auto_sync_enabled").is_some()
        || value.get("lan_server_auto_start").is_some()
        || value.get("lanServerAutoStart").is_some()
        || value.get("autoSyncEnabled").is_some();
    let legacy_missing_sync_mode =
        value.get("sync_mode").is_none() && value.get("syncMode").is_none();

    if is_legacy {
        let legacy: LegacySyncAutomationConfig =
            serde_json::from_value(value).map_err(|error| {
                DomainError::InvalidData(format!("Invalid sync automation config: {error}"))
            })?;
        let lan_server_auto_start = legacy.lan_server_auto_start;
        let mut rule = SyncAutomationConfig::from(legacy).into_rule();
        migrate_legacy_policy_selection(&mut rule);
        return Ok(LoadedScheduledSyncRule {
            rule,
            legacy_lan_server_auto_start: Some(lan_server_auto_start),
            legacy_missing_sync_mode,
            rewrite_canonical: true,
        });
    }

    let mut rule: ScheduledSyncRule = serde_json::from_value(value).map_err(|error| {
        DomainError::InvalidData(format!("Invalid scheduled sync rule: {error}"))
    })?;
    let migrated_policy = migrate_legacy_policy_selection(&mut rule);
    let mut loaded = LoadedScheduledSyncRule::new(rule);
    loaded.rewrite_canonical = migrated_policy;
    Ok(loaded)
}

fn migrate_legacy_policy_selection(rule: &mut ScheduledSyncRule) -> bool {
    let supported = supported_dataset_ids();
    let Some(previous_version) =
        migrate_legacy_scheduled_sync_rule(rule, &supported, lumen_tavern_default_selection())
    else {
        return false;
    };

    tracing::warn!(
        previous_policy_version = previous_version,
        target_policy_version = DATASET_POLICY_VERSION,
        dataset_count = rule.selection.dataset_ids.len(),
        "Migrated legacy sync automation selection to current dataset policy and paused auto-sync"
    );
    true
}

fn legacy_default_interval_minutes() -> u16 {
    30
}

fn default_scheduled_sync_rule() -> ScheduledSyncRule {
    ScheduledSyncRule {
        enabled: false,
        interval_minutes: legacy_default_interval_minutes(),
        target: None,
        sync_mode: ttsync_contract::sync::SyncMode::Incremental,
        selection: lumen_tavern_default_selection(),
        require_bundle_zstd: true,
    }
}

#[cfg(test)]
mod tests {
    use super::SyncAutomationStore;

    #[tokio::test]
    async fn load_or_create_rule_writes_default_local_config() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());

        let loaded = store.load_or_create_rule().await.expect("create rule");

        assert!(!loaded.rule.enabled);
        assert_eq!(loaded.rule.interval_minutes, 30);
        assert!(
            temp.path()
                .join("user")
                .join("lan-sync")
                .join("automation.json")
                .is_file()
        );
    }

    #[tokio::test]
    async fn old_camel_case_config_reports_canonical_rewrite() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());
        let path = temp
            .path()
            .join("user")
            .join("lan-sync")
            .join("automation.json");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create dir");
        tokio::fs::write(
            &path,
            br#"{"lanServerAutoStart":true,"autoSyncEnabled":false,"intervalMinutes":15,"selection":{"policy_version":1,"dataset_ids":["chat.character.history"]}}"#,
        )
        .await
        .expect("write old config");

        let loaded = store.load_or_create_rule().await.expect("load old config");

        assert_eq!(loaded.legacy_lan_server_auto_start, Some(true));
        assert_eq!(loaded.rule.interval_minutes, 15);
        assert!(!loaded.rule.enabled);
        assert_eq!(
            loaded.rule.selection.policy_version,
            ttsync_contract::dataset::DATASET_POLICY_VERSION
        );
        assert_eq!(
            loaded.rule.selection.dataset_ids,
            vec!["chat.character.history".to_string()]
        );
        assert!(loaded.rewrite_canonical);
    }

    #[tokio::test]
    async fn old_config_without_selection_is_migrated() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());
        let path = temp
            .path()
            .join("user")
            .join("lan-sync")
            .join("automation.json");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create dir");
        tokio::fs::write(
            &path,
            br#"{"lan_server_auto_start":true,"auto_sync_enabled":false,"interval_minutes":15}"#,
        )
        .await
        .expect("write old config");

        let loaded = store.load_or_create_rule().await.expect("load old config");

        assert_eq!(loaded.rule.interval_minutes, 15);
        assert_eq!(
            loaded.rule.selection,
            ttsync_core::dataset::lumen_tavern_default_selection()
        );
        assert!(loaded.rewrite_canonical);
    }

    #[tokio::test]
    async fn policy_v1_canonical_rule_pauses_intersects_and_marks_canonical_rewrite() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());
        let path = temp
            .path()
            .join("user")
            .join("lan-sync")
            .join("automation.json");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create dir");
        tokio::fs::write(
            &path,
            br#"{"enabled":true,"interval_minutes":20,"target":{"type":"tt","server_device_id":"22222222-2222-4222-8222-222222222222"},"sync_mode":"Incremental","selection":{"policy_version":1,"dataset_ids":["chat.character.history","legacy.removed.dataset","chat.character.history"]},"require_bundle_zstd":true}"#,
        )
        .await
        .expect("write v1 rule");

        let loaded = store.load_or_create_rule().await.expect("load v1 rule");

        assert!(!loaded.rule.enabled);
        assert_eq!(
            loaded.rule.selection.policy_version,
            ttsync_contract::dataset::DATASET_POLICY_VERSION
        );
        assert_eq!(
            loaded.rule.selection.dataset_ids,
            vec!["chat.character.history".to_string()]
        );
        assert!(
            !loaded
                .rule
                .selection
                .dataset_ids
                .iter()
                .any(|id| id == "secrets.api_keys" || id == "backups")
        );
        assert!(loaded.rewrite_canonical);
    }

    #[tokio::test]
    async fn policy_v1_rule_with_only_unknown_datasets_falls_back_to_safe_default() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());
        let path = temp
            .path()
            .join("user")
            .join("lan-sync")
            .join("automation.json");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create dir");
        tokio::fs::write(
            &path,
            br#"{"enabled":true,"interval_minutes":30,"target":null,"sync_mode":"Incremental","selection":{"policy_version":1,"dataset_ids":["legacy.only","tauritavern.default"]},"require_bundle_zstd":true}"#,
        )
        .await
        .expect("write unknown v1 rule");

        let loaded = store
            .load_or_create_rule()
            .await
            .expect("load unknown v1 rule");

        assert!(!loaded.rule.enabled);
        assert_eq!(
            loaded.rule.selection,
            ttsync_core::dataset::lumen_tavern_default_selection()
        );
        assert!(
            !loaded
                .rule
                .selection
                .dataset_ids
                .iter()
                .any(|id| id == "secrets.api_keys" || id == "backups")
        );
        assert!(loaded.rewrite_canonical);
    }

    #[tokio::test]
    async fn policy_v1_rule_strips_sensitive_datasets_and_keeps_safe_datasets() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());
        let path = temp
            .path()
            .join("user")
            .join("lan-sync")
            .join("automation.json");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create dir");
        tokio::fs::write(
            &path,
            br#"{"enabled":true,"interval_minutes":20,"target":null,"sync_mode":"Incremental","selection":{"policy_version":1,"dataset_ids":["settings.core","secrets.api_keys","backups"]},"require_bundle_zstd":true}"#,
        )
        .await
        .expect("write v1 rule with sensitive datasets");

        let loaded = store
            .load_or_create_rule()
            .await
            .expect("load v1 rule with sensitive datasets");

        assert!(!loaded.rule.enabled);
        assert_eq!(
            loaded.rule.selection.policy_version,
            ttsync_contract::dataset::DATASET_POLICY_VERSION
        );
        assert_eq!(
            loaded.rule.selection.dataset_ids,
            vec!["settings.core".to_string()]
        );
        assert!(loaded.rewrite_canonical);
    }

    #[tokio::test]
    async fn policy_v1_rule_with_only_sensitive_datasets_falls_back_to_safe_default() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());
        let path = temp
            .path()
            .join("user")
            .join("lan-sync")
            .join("automation.json");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create dir");
        tokio::fs::write(
            &path,
            br#"{"enabled":true,"interval_minutes":20,"target":null,"sync_mode":"Incremental","selection":{"policy_version":1,"dataset_ids":["secrets.api_keys","backups"]},"require_bundle_zstd":true}"#,
        )
        .await
        .expect("write sensitive-only v1 rule");

        let loaded = store
            .load_or_create_rule()
            .await
            .expect("load sensitive-only v1 rule");

        assert!(!loaded.rule.enabled);
        assert_eq!(
            loaded.rule.selection,
            ttsync_core::dataset::lumen_tavern_default_selection()
        );
        assert!(loaded.rewrite_canonical);
    }

    #[tokio::test]
    async fn policy_v2_rule_explicitly_selecting_sensitive_datasets_remains_untouched() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = SyncAutomationStore::new(temp.path().to_path_buf());
        let path = temp
            .path()
            .join("user")
            .join("lan-sync")
            .join("automation.json");
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .expect("create dir");
        let v2_json = format!(
            r#"{{"enabled":true,"interval_minutes":20,"target":null,"sync_mode":"Incremental","selection":{{"policy_version":{},"dataset_ids":["settings.core","secrets.api_keys","backups"]}},"require_bundle_zstd":true}}"#,
            ttsync_contract::dataset::DATASET_POLICY_VERSION
        );
        tokio::fs::write(&path, v2_json.as_bytes())
            .await
            .expect("write v2 rule");

        let loaded = store.load_or_create_rule().await.expect("load v2 rule");

        assert!(loaded.rule.enabled);
        assert_eq!(
            loaded.rule.selection.policy_version,
            ttsync_contract::dataset::DATASET_POLICY_VERSION
        );
        assert_eq!(
            loaded.rule.selection.dataset_ids,
            vec![
                "settings.core".to_string(),
                "secrets.api_keys".to_string(),
                "backups".to_string(),
            ]
        );
        assert!(!loaded.rewrite_canonical);
    }
}
