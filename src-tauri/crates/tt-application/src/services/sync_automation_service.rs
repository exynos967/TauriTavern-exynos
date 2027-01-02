use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;
use ttsync_contract::dataset::DATASET_POLICY_VERSION;
#[cfg(test)]
use ttsync_contract::dataset::DatasetSelection;
use ttsync_contract::peer::DeviceId;
use ttsync_core::dataset::{lumen_tavern_default_selection, supported_dataset_ids};

use crate::services::lan_sync_service::LanSyncService;
use crate::services::sync_job_coordinator::SyncJobCoordinator;
use crate::services::sync_policy::{validate_scheduled_sync_rule, validate_sync_automation_config};
use crate::services::tt_sync_service::TtSyncService;
use tt_contracts::sync::{
    ResolvedSyncPolicy, SyncEndpointRef, SyncIntent, SyncJobReportResult, SyncJobRequest,
    SyncOperationOptions, SyncOrigin,
};
use tt_contracts::sync_automation::{
    SYNC_AUTOMATION_COLD_START_DELAY_SECS, ScheduledSyncRule, SyncAutomationConfig,
    SyncAutomationStatus, SyncAutomationTarget, SyncAutomationToastEvent, SyncAutomationToastLevel,
    migrate_legacy_scheduled_sync_rule,
};
use tt_domain::errors::DomainError;
use tt_domain::models::lan_sync::LanServerSettings;
pub use tt_ports::lan_sync::LanSyncSettingsRepository;
#[cfg(test)]
use tt_ports::lan_sync::LoadedLanServerSettings;
pub use tt_ports::sync::SyncHostEvents;
#[cfg(test)]
use tt_ports::sync_automation::LoadedScheduledSyncRule;
pub use tt_ports::sync_automation::SyncAutomationRuleRepository;
use ttsync_contract::sync::SyncMode;

enum SyncAutomationPeers {
    Live {
        lan_sync_service: Arc<LanSyncService>,
        tt_sync_service: Arc<TtSyncService>,
        lan_sync_allowed: bool,
    },
    #[cfg(test)]
    AllowAll,
}

impl SyncAutomationPeers {
    fn validate_lan_allowed(&self) -> Result<(), DomainError> {
        match self {
            Self::Live {
                lan_sync_allowed: false,
                ..
            } => Err(DomainError::InvalidData(
                "LAN Sync is not allowed by the current platform policy".to_string(),
            )),
            _ => Ok(()),
        }
    }

    async fn start_lan_server(&self) -> Result<(), DomainError> {
        self.validate_lan_allowed()?;
        match self {
            Self::Live {
                lan_sync_service, ..
            } => lan_sync_service.start_server().await.map(|_| ()),
            #[cfg(test)]
            Self::AllowAll => Ok(()),
        }
    }

    async fn ensure_lan_server_running(&self) -> Result<(), DomainError> {
        self.validate_lan_allowed()?;
        match self {
            Self::Live {
                lan_sync_service, ..
            } => {
                if !lan_sync_service.get_status().await?.running {
                    return Err(DomainError::InvalidData(
                        "LAN Sync server is not running. Start the sync port before using LAN auto upload."
                            .to_string(),
                    ));
                }
                Ok(())
            }
            #[cfg(test)]
            Self::AllowAll => Ok(()),
        }
    }

    async fn validate_target(
        &self,
        target: &SyncAutomationTarget,
        mode: SyncMode,
    ) -> Result<(), DomainError> {
        let (lan_sync_service, tt_sync_service) = match self {
            Self::Live {
                lan_sync_service,
                tt_sync_service,
                ..
            } => (lan_sync_service, tt_sync_service),
            #[cfg(test)]
            Self::AllowAll => return Ok(()),
        };
        match target {
            SyncAutomationTarget::Lan { device_id } => {
                self.validate_lan_allowed()?;
                let devices = lan_sync_service.list_paired_devices().await?;
                devices
                    .iter()
                    .find(|device| device.device_id == *device_id)
                    .ok_or_else(|| {
                        DomainError::NotFound(format!("LAN Sync device not found: {device_id}"))
                    })?;
            }
            SyncAutomationTarget::Tt { server_device_id } => {
                let servers = tt_sync_service.list_servers().await?;
                let server = servers
                    .iter()
                    .find(|server| server.server_device_id.as_str() == server_device_id.as_str())
                    .ok_or_else(|| {
                        DomainError::NotFound(format!(
                            "LT-Sync server not found: {server_device_id}"
                        ))
                    })?;
                if !server.permissions.write {
                    return Err(DomainError::AuthenticationError(
                        "LT-Sync server does not grant write permission".to_string(),
                    ));
                }
                if mode == SyncMode::Mirror && !server.permissions.mirror_delete {
                    return Err(DomainError::AuthenticationError(
                        "LT-Sync server does not grant mirror_delete permission".to_string(),
                    ));
                }
            }
        }
        Ok(())
    }
}

pub struct SyncAutomationService {
    events: Arc<dyn SyncHostEvents>,
    rule_repository: Arc<dyn SyncAutomationRuleRepository>,
    lan_settings_repository: Arc<dyn LanSyncSettingsRepository>,
    peers: SyncAutomationPeers,
    coordinator: Arc<SyncJobCoordinator>,
    status: Mutex<SyncAutomationStatus>,
    notify: Notify,
}

impl SyncAutomationService {
    pub fn new(
        events: Arc<dyn SyncHostEvents>,
        rule_repository: Arc<dyn SyncAutomationRuleRepository>,
        lan_settings_repository: Arc<dyn LanSyncSettingsRepository>,
        lan_sync_service: Arc<LanSyncService>,
        tt_sync_service: Arc<TtSyncService>,
        lan_sync_allowed: bool,
        coordinator: Arc<SyncJobCoordinator>,
    ) -> Self {
        Self {
            events,
            rule_repository,
            lan_settings_repository,
            peers: SyncAutomationPeers::Live {
                lan_sync_service,
                tt_sync_service,
                lan_sync_allowed,
            },
            coordinator,
            status: Mutex::new(SyncAutomationStatus::default()),
            notify: Notify::new(),
        }
    }

    #[cfg(test)]
    fn new_for_test(
        events: Arc<dyn SyncHostEvents>,
        rule_repository: Arc<dyn SyncAutomationRuleRepository>,
        lan_settings_repository: Arc<dyn LanSyncSettingsRepository>,
        coordinator: Arc<SyncJobCoordinator>,
    ) -> Self {
        Self {
            events,
            rule_repository,
            lan_settings_repository,
            peers: SyncAutomationPeers::AllowAll,
            coordinator,
            status: Mutex::new(SyncAutomationStatus::default()),
            notify: Notify::new(),
        }
    }

    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        self.start_lan_server_if_enabled().await;
        self.scheduler_loop(cancel).await;
    }

    pub async fn get_config(&self) -> Result<SyncAutomationConfig, DomainError> {
        let (rule, settings) = self.load_rule_and_settings().await?;
        Ok(SyncAutomationConfig::from_parts(settings.auto_start, rule))
    }

    pub async fn update_config(
        &self,
        config: SyncAutomationConfig,
    ) -> Result<SyncAutomationConfig, DomainError> {
        validate_sync_automation_config(&config)?;

        if config.lan_server_auto_start {
            self.peers.validate_lan_allowed()?;
        }

        let rule = config.clone().into_rule();
        self.validate_rule_target(&rule).await?;

        let mut settings = self
            .lan_settings_repository
            .load_or_create_server_settings()
            .await?
            .settings;
        settings.auto_start = config.lan_server_auto_start;

        self.lan_settings_repository
            .save_server_settings(&settings)
            .await?;
        self.rule_repository.save_rule(&rule).await?;
        self.notify.notify_waiters();

        Ok(SyncAutomationConfig::from_parts(settings.auto_start, rule))
    }

    pub async fn get_status(&self) -> SyncAutomationStatus {
        self.status.lock().await.clone()
    }

    async fn load_rule_and_settings(
        &self,
    ) -> Result<(ScheduledSyncRule, LanServerSettings), DomainError> {
        let loaded_settings = self
            .lan_settings_repository
            .load_or_create_server_settings()
            .await?;
        let mut settings = loaded_settings.settings;
        let mut loaded = self.rule_repository.load_or_create_rule().await?;

        if let Some(auto_start) = loaded.legacy_lan_server_auto_start
            && loaded_settings.created
        {
            settings.auto_start = auto_start;
            self.lan_settings_repository
                .save_server_settings(&settings)
                .await?;
        }

        if loaded.legacy_missing_sync_mode {
            loaded.rule.sync_mode = self
                .lan_settings_repository
                .load_or_create_sync_preferences()
                .await?
                .manual_default_mode;
        }

        if migrate_legacy_policy_selection(&mut loaded.rule) {
            loaded.rewrite_canonical = true;
        }

        validate_scheduled_sync_rule(&loaded.rule)?;

        if loaded.rewrite_canonical {
            self.rule_repository.save_rule(&loaded.rule).await?;
        }

        Ok((loaded.rule, settings))
    }

    async fn scheduler_loop(self: Arc<Self>, cancel: CancellationToken) {
        let mut next_run_at_ms = now_ms() + SYNC_AUTOMATION_COLD_START_DELAY_SECS * 1000;

        loop {
            let rule = match self.load_rule_and_settings().await {
                Ok((rule, _settings)) => rule,
                Err(error) => {
                    self.record_error(error.to_string()).await;
                    if wait_or_cancel(&cancel, Duration::from_secs(60)).await {
                        break;
                    }
                    continue;
                }
            };

            if !rule.enabled || rule.target.is_none() {
                self.set_next_run(None).await;
                tokio::select! {
                    _ = self.notify.notified() => {
                        let interval = self.load_rule_and_settings()
                            .await
                            .map(|(rule, _)| rule.interval_minutes)
                            .unwrap_or(rule.interval_minutes);
                        next_run_at_ms = now_ms() + interval_ms(interval);
                    }
                    _ = cancel.cancelled() => break,
                }
                continue;
            }

            self.set_next_run(Some(next_run_at_ms)).await;
            let wait_ms = next_run_at_ms.saturating_sub(now_ms());

            tokio::select! {
                _ = sleep(Duration::from_millis(wait_ms)) => {}
                _ = self.notify.notified() => {
                    let interval = self.load_rule_and_settings()
                        .await
                        .map(|(rule, _)| rule.interval_minutes)
                        .unwrap_or(rule.interval_minutes);
                    next_run_at_ms = now_ms() + interval_ms(interval);
                    continue;
                }
                _ = cancel.cancelled() => break,
            }

            let rule = match self.load_rule_and_settings().await {
                Ok((rule, _settings)) => rule,
                Err(error) => {
                    self.record_error(error.to_string()).await;
                    next_run_at_ms = now_ms() + 60_000;
                    continue;
                }
            };

            let success = if rule.enabled && rule.target.is_some() {
                self.run_scheduled_upload(rule.clone()).await
            } else {
                None
            };
            let next_rule = self
                .load_rule_and_settings()
                .await
                .map(|(rule, _settings)| rule)
                .unwrap_or(rule);
            next_run_at_ms = now_ms() + interval_ms(next_rule.interval_minutes);
            let scheduled_next_run_at_ms =
                (next_rule.enabled && next_rule.target.is_some()).then_some(next_run_at_ms);
            self.set_next_run(scheduled_next_run_at_ms).await;

            if let Some(success) = success {
                match scheduled_next_run_at_ms {
                    Some(next_run_at_ms) => {
                        self.emit_toast_with_next_run(
                            SyncAutomationToastLevel::Info,
                            success.message(),
                            next_run_at_ms,
                        )
                        .await;
                    }
                    None => {
                        self.emit_toast(SyncAutomationToastLevel::Info, success.message())
                            .await;
                    }
                }
            }
        }
    }

    async fn start_lan_server_if_enabled(&self) {
        let settings = match self.load_rule_and_settings().await {
            Ok((_rule, settings)) => settings,
            Err(error) => {
                self.record_error(error.to_string()).await;
                return;
            }
        };

        if !settings.auto_start {
            return;
        }

        if let Err(error) = self.peers.validate_lan_allowed() {
            self.record_error(error.to_string()).await;
            self.emit_toast(
                SyncAutomationToastLevel::Warning,
                "LAN Sync auto-start failed.",
            )
            .await;
            return;
        }

        if let Err(error) = self.peers.start_lan_server().await {
            self.record_error(error.to_string()).await;
            self.emit_toast(
                SyncAutomationToastLevel::Warning,
                "LAN Sync auto-start failed.",
            )
            .await;
        }
    }

    async fn run_scheduled_upload(&self, rule: ScheduledSyncRule) -> Option<AutomationSuccess> {
        let started_at_ms = now_ms();
        self.update_status(|status| {
            status.running = true;
            status.next_run_at_ms = None;
            status.last_attempt_at_ms = Some(started_at_ms);
            status.last_error = None;
            status.last_error_at_ms = None;
        })
        .await;

        let result = self.run_upload_job(&rule).await;
        match result {
            Ok(success) => {
                let completed_at_ms = now_ms();
                self.update_status(|status| {
                    status.running = false;
                    match success {
                        AutomationSuccess::Completed => {
                            status.last_success_at_ms = Some(completed_at_ms);
                        }
                        AutomationSuccess::RemoteRequestAccepted => {
                            status.last_request_accepted_at_ms = Some(completed_at_ms);
                        }
                    }
                    status.last_error = None;
                    status.last_error_at_ms = None;
                })
                .await;
                Some(success)
            }
            Err(error) => {
                let message = error.to_string();
                let failed_at_ms = now_ms();
                self.update_status(|status| {
                    status.running = false;
                    status.last_error_at_ms = Some(failed_at_ms);
                    status.last_error = Some(message.clone());
                })
                .await;
                self.emit_toast_with_detail(
                    SyncAutomationToastLevel::Warning,
                    "Auto sync upload failed.",
                    Some(message),
                )
                .await;
                None
            }
        }
    }

    async fn run_upload_job(
        &self,
        rule: &ScheduledSyncRule,
    ) -> Result<AutomationSuccess, DomainError> {
        self.validate_rule_target(rule).await?;
        let target = rule
            .target
            .as_ref()
            .ok_or_else(|| DomainError::InvalidData("Auto sync target is required".to_string()))?;
        let overwrite_policy = self
            .lan_settings_repository
            .load_or_create_sync_preferences()
            .await?
            .overwrite_policy;
        let options = SyncOperationOptions {
            selection: rule.selection.clone(),
            overwrite_policy,
            require_bundle_zstd: rule.require_bundle_zstd,
        };

        let request = match target {
            SyncAutomationTarget::Lan { device_id } => {
                self.peers.ensure_lan_server_running().await?;
                let device_id = parse_device_id(device_id)?;
                SyncJobRequest {
                    endpoint: SyncEndpointRef::LanPeer { device_id },
                    intent: SyncIntent::ReplicateLocalToRemote,
                    origin: SyncOrigin::Scheduled,
                    policy: ResolvedSyncPolicy::RemotePullRequest { options },
                }
            }
            SyncAutomationTarget::Tt { server_device_id } => {
                let server_device_id = parse_device_id(server_device_id)?;
                SyncJobRequest {
                    endpoint: SyncEndpointRef::RemoteServer { server_device_id },
                    intent: SyncIntent::ReplicateLocalToRemote,
                    origin: SyncOrigin::Scheduled,
                    policy: ResolvedSyncPolicy::Transfer {
                        mode: rule.sync_mode,
                        options,
                    },
                }
            }
        };

        let report = self.coordinator.run(request).await;
        match report.result {
            SyncJobReportResult::Completed { .. } => Ok(AutomationSuccess::Completed),
            SyncJobReportResult::RemoteRequestAccepted => {
                Ok(AutomationSuccess::RemoteRequestAccepted)
            }
            SyncJobReportResult::Failed { message, .. } => Err(DomainError::InvalidData(message)),
        }
    }

    async fn validate_rule_target(&self, rule: &ScheduledSyncRule) -> Result<(), DomainError> {
        if !rule.enabled {
            return Ok(());
        }

        let Some(target) = &rule.target else {
            return Ok(());
        };
        self.peers.validate_target(target, rule.sync_mode).await
    }

    async fn set_next_run(&self, next_run_at_ms: Option<u64>) {
        self.update_status(|status| {
            status.next_run_at_ms = next_run_at_ms;
        })
        .await;
    }

    async fn record_error(&self, message: String) {
        let failed_at_ms = now_ms();
        self.update_status(|status| {
            status.running = false;
            status.last_error_at_ms = Some(failed_at_ms);
            status.last_error = Some(message);
        })
        .await;
    }

    async fn update_status(&self, update: impl FnOnce(&mut SyncAutomationStatus)) {
        let snapshot = {
            let mut status = self.status.lock().await;
            update(&mut status);
            status.clone()
        };
        self.events.publish_automation_status(snapshot);
    }

    async fn emit_toast(&self, level: SyncAutomationToastLevel, message: impl Into<String>) {
        self.emit_toast_with_detail(level, message, None).await;
    }

    async fn emit_toast_with_detail(
        &self,
        level: SyncAutomationToastLevel,
        message: impl Into<String>,
        detail: Option<String>,
    ) {
        self.emit_toast_event(level, message, detail, None).await;
    }

    async fn emit_toast_with_next_run(
        &self,
        level: SyncAutomationToastLevel,
        message: impl Into<String>,
        next_run_at_ms: u64,
    ) {
        self.emit_toast_event(level, message, None, Some(next_run_at_ms))
            .await;
    }

    async fn emit_toast_event(
        &self,
        level: SyncAutomationToastLevel,
        message: impl Into<String>,
        detail: Option<String>,
        next_run_at_ms: Option<u64>,
    ) {
        let payload = SyncAutomationToastEvent {
            level,
            message: message.into(),
            detail,
            next_run_at_ms,
        };
        self.events.publish_automation_toast(payload);
    }
}

#[derive(Debug, Clone, Copy)]
enum AutomationSuccess {
    Completed,
    RemoteRequestAccepted,
}

impl AutomationSuccess {
    fn message(self) -> &'static str {
        match self {
            Self::Completed => "Auto sync upload has completed as scheduled.",
            Self::RemoteRequestAccepted => {
                "Auto sync upload request has been accepted as scheduled."
            }
        }
    }
}

async fn wait_or_cancel(cancel: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = sleep(duration) => false,
        _ = cancel.cancelled() => true,
    }
}

fn parse_device_id(value: &str) -> Result<DeviceId, DomainError> {
    DeviceId::new(value.to_string()).map_err(|error| DomainError::InvalidData(error.to_string()))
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

fn interval_ms(interval_minutes: u16) -> u64 {
    u64::from(interval_minutes) * 60 * 1000
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex as StdMutex;

    use crate::services::sync_job_coordinator::SyncJobExecutor;
    use crate::services::sync_policy::default_scheduled_sync_rule;
    use async_trait::async_trait;
    use tt_contracts::sync::{
        LocalAppliedChangeSummary, SyncExecutionFailure, SyncExecutionKind, SyncExecutionReport,
        SyncJob, SyncJobSummary,
    };
    use ttsync_contract::sync::{OverwritePolicy, SyncMode};

    #[derive(Default)]
    struct RecordingEvents {
        statuses: StdMutex<Vec<SyncAutomationStatus>>,
        toasts: StdMutex<Vec<SyncAutomationToastEvent>>,
    }

    #[async_trait]
    impl SyncHostEvents for RecordingEvents {
        fn publish_sync_job(&self, _event: tt_contracts::sync::SyncJobEvent) {}

        fn publish_automation_status(&self, status: SyncAutomationStatus) {
            self.statuses.lock().unwrap().push(status);
        }

        fn publish_automation_toast(&self, event: SyncAutomationToastEvent) {
            self.toasts.lock().unwrap().push(event);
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

    use crate::test_support::{NoopSyncJobEvents as NoopJobEvents, TestReconciler};

    struct NoopRuleRepository;

    #[async_trait]
    impl SyncAutomationRuleRepository for NoopRuleRepository {
        async fn load_or_create_rule(&self) -> Result<LoadedScheduledSyncRule, DomainError> {
            Ok(LoadedScheduledSyncRule::new(default_scheduled_sync_rule()))
        }

        async fn save_rule(&self, _rule: &ScheduledSyncRule) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct NoopLanSettingsRepository(OverwritePolicy);

    #[async_trait]
    impl LanSyncSettingsRepository for NoopLanSettingsRepository {
        async fn load_or_create_server_settings(
            &self,
        ) -> Result<LoadedLanServerSettings, DomainError> {
            Ok(LoadedLanServerSettings {
                settings: LanServerSettings {
                    port: 55555,
                    auto_start: false,
                },
                created: false,
            })
        }

        async fn save_server_settings(
            &self,
            _settings: &LanServerSettings,
        ) -> Result<(), DomainError> {
            Ok(())
        }

        async fn load_or_create_sync_preferences(
            &self,
        ) -> Result<tt_domain::models::lan_sync::SyncPreferences, DomainError> {
            Ok(tt_domain::models::lan_sync::SyncPreferences {
                manual_default_mode: SyncMode::Incremental,
                overwrite_policy: self.0,
            })
        }

        async fn save_sync_preferences(
            &self,
            _preferences: &tt_domain::models::lan_sync::SyncPreferences,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct MigratingRuleRepository {
        saved_rules: StdMutex<Vec<ScheduledSyncRule>>,
    }

    impl MigratingRuleRepository {
        fn new() -> Self {
            Self {
                saved_rules: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl SyncAutomationRuleRepository for MigratingRuleRepository {
        async fn load_or_create_rule(&self) -> Result<LoadedScheduledSyncRule, DomainError> {
            Ok(LoadedScheduledSyncRule {
                rule: ScheduledSyncRule {
                    interval_minutes: 15,
                    ..default_scheduled_sync_rule()
                },
                legacy_lan_server_auto_start: Some(true),
                legacy_missing_sync_mode: true,
                rewrite_canonical: true,
            })
        }

        async fn save_rule(&self, rule: &ScheduledSyncRule) -> Result<(), DomainError> {
            self.saved_rules.lock().unwrap().push(rule.clone());
            Ok(())
        }
    }

    struct MigratingLanSettingsRepository {
        saved_settings: StdMutex<Vec<LanServerSettings>>,
        created: bool,
    }

    impl MigratingLanSettingsRepository {
        fn new(created: bool) -> Self {
            Self {
                saved_settings: StdMutex::new(Vec::new()),
                created,
            }
        }
    }

    #[async_trait]
    impl LanSyncSettingsRepository for MigratingLanSettingsRepository {
        async fn load_or_create_server_settings(
            &self,
        ) -> Result<LoadedLanServerSettings, DomainError> {
            Ok(LoadedLanServerSettings {
                settings: LanServerSettings {
                    port: 55555,
                    auto_start: false,
                },
                created: self.created,
            })
        }

        async fn save_server_settings(
            &self,
            settings: &LanServerSettings,
        ) -> Result<(), DomainError> {
            self.saved_settings.lock().unwrap().push(settings.clone());
            Ok(())
        }

        async fn load_or_create_sync_preferences(
            &self,
        ) -> Result<tt_domain::models::lan_sync::SyncPreferences, DomainError> {
            Ok(tt_domain::models::lan_sync::SyncPreferences {
                manual_default_mode: SyncMode::Mirror,
                overwrite_policy: OverwritePolicy::Exact,
            })
        }

        async fn save_sync_preferences(
            &self,
            _preferences: &tt_domain::models::lan_sync::SyncPreferences,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct OutcomeExecutor {
        jobs: Arc<StdMutex<Vec<SyncJob>>>,
    }

    #[async_trait]
    impl SyncJobExecutor for OutcomeExecutor {
        async fn execute(&self, job: SyncJob) -> Result<SyncExecutionReport, SyncExecutionFailure> {
            self.jobs.lock().unwrap().push(job.clone());
            if job.execution == SyncExecutionKind::RequestRemotePull {
                return Ok(SyncExecutionReport::remote_request_accepted());
            }

            Ok(SyncExecutionReport::completed(
                SyncJobSummary::new(1, 64, 0),
                LocalAppliedChangeSummary::default(),
            ))
        }
    }

    fn service_with_repositories(
        rule_repository: Arc<dyn SyncAutomationRuleRepository>,
        lan_settings_repository: Arc<dyn LanSyncSettingsRepository>,
    ) -> SyncAutomationService {
        SyncAutomationService::new_for_test(
            Arc::new(RecordingEvents::default()),
            rule_repository,
            lan_settings_repository,
            Arc::new(SyncJobCoordinator::new(
                Arc::new(OutcomeExecutor::default()),
                TestReconciler::noop(),
                Arc::new(NoopJobEvents),
                Arc::new(tokio::sync::Semaphore::new(1)),
            )),
        )
    }

    fn service() -> SyncAutomationService {
        service_with_repositories(
            Arc::new(NoopRuleRepository),
            Arc::new(NoopLanSettingsRepository(OverwritePolicy::Exact)),
        )
    }

    #[tokio::test]
    async fn legacy_rule_migration_moves_auto_start_and_manual_mode() {
        let rule_repository = Arc::new(MigratingRuleRepository::new());
        let lan_settings_repository = Arc::new(MigratingLanSettingsRepository::new(true));
        let service =
            service_with_repositories(rule_repository.clone(), lan_settings_repository.clone());

        let config = service.get_config().await.expect("migrate config");

        assert!(config.lan_server_auto_start);
        assert_eq!(config.sync_mode, SyncMode::Mirror);
        assert_eq!(
            lan_settings_repository
                .saved_settings
                .lock()
                .unwrap()
                .last()
                .map(|settings| settings.auto_start),
            Some(true),
        );
        assert_eq!(
            rule_repository
                .saved_rules
                .lock()
                .unwrap()
                .last()
                .map(|rule| rule.sync_mode),
            Some(SyncMode::Mirror),
        );
    }

    #[tokio::test]
    async fn lan_request_acceptance_does_not_count_as_success() {
        let service = service();
        let rule = ScheduledSyncRule {
            enabled: true,
            target: Some(SyncAutomationTarget::Lan {
                device_id: "11111111-1111-4111-8111-111111111111".to_string(),
            }),
            ..default_scheduled_sync_rule()
        };

        let result = service.run_scheduled_upload(rule).await;
        let status = service.get_status().await;

        assert!(matches!(
            result,
            Some(AutomationSuccess::RemoteRequestAccepted)
        ));
        assert!(status.last_request_accepted_at_ms.is_some());
        assert!(status.last_success_at_ms.is_none());
        assert!(status.last_error.is_none());
    }

    #[tokio::test]
    async fn completed_transfer_updates_last_success() {
        let service = service();
        let rule = ScheduledSyncRule {
            enabled: true,
            target: Some(SyncAutomationTarget::Tt {
                server_device_id: "22222222-2222-4222-8222-222222222222".to_string(),
            }),
            ..default_scheduled_sync_rule()
        };

        let result = service.run_scheduled_upload(rule).await;
        let status = service.get_status().await;

        assert!(matches!(result, Some(AutomationSuccess::Completed)));
        assert!(status.last_success_at_ms.is_some());
        assert!(status.last_request_accepted_at_ms.is_none());
        assert!(status.last_error.is_none());
    }

    #[tokio::test]
    async fn scheduled_job_uses_current_global_overwrite_policy() {
        let jobs = Arc::new(StdMutex::new(Vec::new()));
        let service = SyncAutomationService::new_for_test(
            Arc::new(RecordingEvents::default()),
            Arc::new(NoopRuleRepository),
            Arc::new(NoopLanSettingsRepository(OverwritePolicy::PreferNewer)),
            Arc::new(SyncJobCoordinator::new(
                Arc::new(OutcomeExecutor { jobs: jobs.clone() }),
                TestReconciler::noop(),
                Arc::new(NoopJobEvents),
                Arc::new(tokio::sync::Semaphore::new(1)),
            )),
        );
        let rule = ScheduledSyncRule {
            enabled: true,
            target: Some(SyncAutomationTarget::Tt {
                server_device_id: "22222222-2222-4222-8222-222222222222".to_string(),
            }),
            ..default_scheduled_sync_rule()
        };

        assert!(matches!(
            service.run_scheduled_upload(rule).await,
            Some(AutomationSuccess::Completed)
        ));
        let job = jobs.lock().unwrap().pop().expect("scheduled job");
        match job.policy {
            ResolvedSyncPolicy::Transfer { options, .. } => {
                assert_eq!(options.overwrite_policy, OverwritePolicy::PreferNewer);
            }
            other => panic!("unexpected policy: {other:?}"),
        }
    }

    // --- Live peer validation mode tests (using SyncAutomationService::new, NOT AllowAll) ---

    struct LiveTestRuleRepository {
        rule: StdMutex<ScheduledSyncRule>,
        save_calls: std::sync::atomic::AtomicUsize,
    }

    impl LiveTestRuleRepository {
        fn new(rule: ScheduledSyncRule) -> Self {
            Self {
                rule: StdMutex::new(rule),
                save_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl SyncAutomationRuleRepository for LiveTestRuleRepository {
        async fn load_or_create_rule(&self) -> Result<LoadedScheduledSyncRule, DomainError> {
            Ok(LoadedScheduledSyncRule::new(
                self.rule.lock().unwrap().clone(),
            ))
        }

        async fn save_rule(&self, rule: &ScheduledSyncRule) -> Result<(), DomainError> {
            self.save_calls
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            *self.rule.lock().unwrap() = rule.clone();
            Ok(())
        }
    }

    struct LiveTestLanSettingsRepository {
        settings: StdMutex<LanServerSettings>,
        save_calls: std::sync::atomic::AtomicUsize,
    }

    impl LiveTestLanSettingsRepository {
        fn new(auto_start: bool) -> Self {
            Self {
                settings: StdMutex::new(LanServerSettings {
                    port: 51_234,
                    auto_start,
                }),
                save_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl LanSyncSettingsRepository for LiveTestLanSettingsRepository {
        async fn load_or_create_server_settings(
            &self,
        ) -> Result<LoadedLanServerSettings, DomainError> {
            Ok(LoadedLanServerSettings {
                settings: self.settings.lock().unwrap().clone(),
                created: false,
            })
        }

        async fn save_server_settings(
            &self,
            settings: &LanServerSettings,
        ) -> Result<(), DomainError> {
            self.save_calls
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            *self.settings.lock().unwrap() = settings.clone();
            Ok(())
        }

        async fn load_or_create_sync_preferences(
            &self,
        ) -> Result<tt_domain::models::lan_sync::SyncPreferences, DomainError> {
            Ok(tt_domain::models::lan_sync::SyncPreferences {
                manual_default_mode: SyncMode::Incremental,
                overwrite_policy: OverwritePolicy::Exact,
            })
        }

        async fn save_sync_preferences(
            &self,
            _preferences: &tt_domain::models::lan_sync::SyncPreferences,
        ) -> Result<(), DomainError> {
            Ok(())
        }
    }

    struct LiveLanPeerRepo {
        peers: StdMutex<Vec<tt_domain::models::lan_sync::LanSyncPairedDevice>>,
    }

    #[async_trait]
    impl crate::services::lan_sync_service::LanPeerRepository for LiveLanPeerRepo {
        async fn set_device_name(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn update_paired_connection(
            &self,
            _: &DeviceId,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn load_or_create_identity(
            &self,
        ) -> Result<tt_domain::models::lan_sync::LanSyncIdentity, DomainError> {
            Ok(tt_domain::models::lan_sync::LanSyncIdentity {
                device_id: DeviceId::new("11111111-1111-4111-8111-111111111111".to_string())
                    .unwrap(),
                device_name: "Local".to_string(),
                platform: "ios".to_string(),
                ed25519_seed: ttsync_core::crypto::random_base64url(32),
            })
        }
        async fn load_paired_devices(
            &self,
        ) -> Result<Vec<tt_domain::models::lan_sync::LanSyncPairedDevice>, DomainError> {
            Ok(self.peers.lock().unwrap().clone())
        }
        async fn upsert_paired_device(
            &self,
            device: tt_domain::models::lan_sync::LanSyncPairedDevice,
        ) -> Result<(), DomainError> {
            self.peers.lock().unwrap().push(device);
            Ok(())
        }
        async fn remove_paired_device(&self, device_id: &DeviceId) -> Result<(), DomainError> {
            self.peers
                .lock()
                .unwrap()
                .retain(|d| &d.grant.device_id != device_id);
            Ok(())
        }
    }

    struct LiveLanServerControl {
        running: Mutex<Option<crate::services::lan_sync_service::LanServerInfo>>,
        start_calls: std::sync::atomic::AtomicUsize,
    }

    impl LiveLanServerControl {
        fn stopped() -> Self {
            Self {
                running: Mutex::new(None),
                start_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl crate::services::lan_sync_service::LanServerControl for LiveLanServerControl {
        async fn start(
            &self,
            port: u16,
        ) -> Result<crate::services::lan_sync_service::LanServerInfo, DomainError> {
            self.start_calls
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let info = crate::services::lan_sync_service::LanServerInfo {
                port,
                spki_sha256: "spki".to_string(),
            };
            *self.running.lock().await = Some(info.clone());
            Ok(info)
        }
        async fn stop(&self) -> Result<(), DomainError> {
            *self.running.lock().await = None;
            Ok(())
        }
        async fn running_info(&self) -> Option<crate::services::lan_sync_service::LanServerInfo> {
            self.running.lock().await.clone()
        }
    }

    struct LiveNoopLanAddresses;
    impl crate::services::lan_sync_service::LanAddressDiscovery for LiveNoopLanAddresses {
        fn local_addresses(
            &self,
            _: u16,
        ) -> Result<crate::services::lan_sync_service::ports::LocalLanAddresses, DomainError>
        {
            Ok(
                crate::services::lan_sync_service::ports::LocalLanAddresses {
                    available: Vec::new(),
                    default: None,
                },
            )
        }
    }

    struct LiveNoopLanDiscovery;
    #[async_trait]
    impl tt_ports::lan_sync::LanDeviceDiscovery for LiveNoopLanDiscovery {
        async fn refresh_if_started(&self) -> Result<(), DomainError> {
            Ok(())
        }
        async fn set_device_name(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn discover_devices(
            &self,
        ) -> Result<Vec<tt_contracts::lan_discovery::LanDiscoveredDevice>, DomainError> {
            Ok(Vec::new())
        }
    }

    struct LiveNoopLanPairingClient;
    #[async_trait]
    impl crate::services::lan_sync_service::LanPairingClient for LiveNoopLanPairingClient {
        async fn probe_device(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<tt_contracts::lan_discovery::LanDiscoveryAnnouncement, DomainError> {
            unreachable!()
        }
        async fn complete_pairing(
            &self,
            _: &[String],
            _: &str,
            _: Option<&DeviceId>,
            _: &tt_contracts::lan_discovery::LanDiscoveryAnnouncement,
            _: &str,
        ) -> Result<(tt_domain::models::lan_sync::LanPairCompleteResponse, String), DomainError>
        {
            unreachable!()
        }
    }

    struct LiveNoopLanApproval;
    #[async_trait]
    impl crate::services::lan_sync_service::PairingApproval for LiveNoopLanApproval {
        async fn request(
            &self,
            _: crate::services::lan_sync_service::LanPairingApprovalRequest,
        ) -> Result<bool, DomainError> {
            unreachable!()
        }
        async fn claim(
            &self,
            _: &str,
        ) -> Result<crate::services::lan_sync_service::LanPairingApprovalRequest, DomainError>
        {
            unreachable!()
        }
        async fn confirm(&self, _: &str, _: bool) -> Result<(), DomainError> {
            Ok(())
        }
        async fn cancel_all(&self) {}
    }

    struct LiveTtSyncRepo {
        servers: StdMutex<Vec<tt_domain::models::tt_sync::TtSyncPairedServer>>,
    }

    #[async_trait]
    impl crate::services::tt_sync_service::TtSyncRepository for LiveTtSyncRepo {
        async fn load_or_create_identity(
            &self,
        ) -> Result<tt_domain::models::tt_sync::TtSyncIdentity, DomainError> {
            Ok(tt_domain::models::tt_sync::TtSyncIdentity {
                device_id: DeviceId::new("11111111-1111-4111-8111-111111111111".to_string())
                    .unwrap(),
                device_name: "Local".to_string(),
                ed25519_seed: ttsync_core::crypto::random_base64url(32),
            })
        }
        async fn load_paired_servers(
            &self,
        ) -> Result<Vec<tt_domain::models::tt_sync::TtSyncPairedServer>, DomainError> {
            Ok(self.servers.lock().unwrap().clone())
        }
        async fn upsert_paired_server(
            &self,
            server: tt_domain::models::tt_sync::TtSyncPairedServer,
        ) -> Result<(), DomainError> {
            self.servers.lock().unwrap().push(server);
            Ok(())
        }
        async fn remove_paired_server(&self, id: &DeviceId) -> Result<(), DomainError> {
            self.servers
                .lock()
                .unwrap()
                .retain(|s| &s.server_device_id != id);
            Ok(())
        }
    }

    struct LiveNoopTtPairingClient;
    #[async_trait]
    impl crate::services::tt_sync_service::TtPairingClient for LiveNoopTtPairingClient {
        async fn complete_pairing(
            &self,
            _: &ttsync_contract::pair::PairUri,
            _: &ttsync_contract::pair::PairCompleteRequest,
        ) -> Result<ttsync_contract::pair::PairCompleteResponse, DomainError> {
            unreachable!()
        }
    }

    struct ScriptedExecutor {
        outcomes:
            StdMutex<std::collections::VecDeque<Result<SyncExecutionReport, SyncExecutionFailure>>>,
        executed_jobs: StdMutex<Vec<SyncJob>>,
    }

    impl ScriptedExecutor {
        fn new(outcomes: Vec<Result<SyncExecutionReport, SyncExecutionFailure>>) -> Self {
            Self {
                outcomes: StdMutex::new(outcomes.into()),
                executed_jobs: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl SyncJobExecutor for ScriptedExecutor {
        async fn execute(&self, job: SyncJob) -> Result<SyncExecutionReport, SyncExecutionFailure> {
            self.executed_jobs.lock().unwrap().push(job);
            if let Some(outcome) = self.outcomes.lock().unwrap().pop_front() {
                return outcome;
            }
            Ok(SyncExecutionReport::completed(
                SyncJobSummary::new(1, 32, 0),
                LocalAppliedChangeSummary::default(),
            ))
        }
    }

    struct LiveFixture {
        service: SyncAutomationService,
        events: Arc<RecordingEvents>,
        rule_repo: Arc<LiveTestRuleRepository>,
        lan_settings_repo: Arc<LiveTestLanSettingsRepository>,
        lan_server: Arc<LiveLanServerControl>,
        executor: Arc<ScriptedExecutor>,
    }

    fn make_live_fixture(
        lan_sync_allowed: bool,
        initial_auto_start: bool,
        lan_peers: Vec<tt_domain::models::lan_sync::LanSyncPairedDevice>,
        tt_servers: Vec<tt_domain::models::tt_sync::TtSyncPairedServer>,
        outcomes: Vec<Result<SyncExecutionReport, SyncExecutionFailure>>,
    ) -> LiveFixture {
        let events = Arc::new(RecordingEvents::default());
        let rule_repo = Arc::new(LiveTestRuleRepository::new(default_scheduled_sync_rule()));
        let lan_settings_repo = Arc::new(LiveTestLanSettingsRepository::new(initial_auto_start));
        let lan_server = Arc::new(LiveLanServerControl::stopped());
        let executor = Arc::new(ScriptedExecutor::new(outcomes));
        let coordinator = Arc::new(SyncJobCoordinator::new(
            executor.clone(),
            TestReconciler::noop(),
            Arc::new(NoopJobEvents),
            Arc::new(tokio::sync::Semaphore::new(1)),
        ));
        let lan_sync_service = Arc::new(LanSyncService::new(
            Arc::new(crate::services::lan_sync_service::LanSyncRuntimeState::new()),
            lan_settings_repo.clone(),
            Arc::new(LiveLanPeerRepo {
                peers: StdMutex::new(lan_peers),
            }),
            lan_server.clone(),
            Arc::new(LiveNoopLanAddresses),
            Arc::new(LiveNoopLanDiscovery),
            Arc::new(LiveNoopLanPairingClient),
            Arc::new(LiveNoopLanApproval),
            coordinator.clone(),
        ));
        let tt_sync_service = Arc::new(TtSyncService::new(
            Arc::new(LiveTtSyncRepo {
                servers: StdMutex::new(tt_servers),
            }),
            Arc::new(LiveNoopTtPairingClient),
            coordinator.clone(),
        ));
        let service = SyncAutomationService::new(
            events.clone(),
            rule_repo.clone(),
            lan_settings_repo.clone(),
            lan_sync_service,
            tt_sync_service,
            lan_sync_allowed,
            coordinator,
        );
        LiveFixture {
            service,
            events,
            rule_repo,
            lan_settings_repo,
            lan_server,
            executor,
        }
    }

    fn paired_tt_server(
        id: &str,
        write: bool,
        mirror_delete: bool,
    ) -> tt_domain::models::tt_sync::TtSyncPairedServer {
        tt_domain::models::tt_sync::TtSyncPairedServer {
            server_device_id: DeviceId::new(id.to_string()).unwrap(),
            server_device_name: "Server".to_string(),
            base_url: "https://sync.example.com:8443".to_string(),
            spki_sha256: "spki".to_string(),
            permissions: ttsync_contract::peer::Permissions {
                read: true,
                write,
                mirror_delete,
            },
            paired_at_ms: 1,
            last_sync_ms: None,
        }
    }

    fn paired_lan_device(id: &str) -> tt_domain::models::lan_sync::LanSyncPairedDevice {
        tt_domain::models::lan_sync::LanSyncPairedDevice {
            grant: ttsync_contract::peer::PeerGrant {
                device_id: DeviceId::new(id.to_string()).unwrap(),
                device_name: "Peer".to_string(),
                public_key: vec![7u8; 32],
                permissions: ttsync_contract::peer::Permissions {
                    read: true,
                    write: false,
                    mirror_delete: true,
                },
                paired_at_ms: 1,
                last_sync_ms: None,
            },
            platform: Some("macos".to_string()),
            base_url: "https://192.168.1.50:51234".to_string(),
            spki_sha256: "peer-spki".to_string(),
        }
    }

    #[tokio::test]
    async fn live_validation_rejects_tt_sync_without_write_or_mirror_delete_permission() {
        let readonly_id = "22222222-2222-4222-8222-222222222222";
        let write_only_id = "33333333-3333-4333-8333-333333333333";
        let full_id = "44444444-4444-4444-8444-444444444444";

        let fixture = make_live_fixture(
            true,
            false,
            Vec::new(),
            vec![
                paired_tt_server(readonly_id, false, true),
                paired_tt_server(write_only_id, true, false),
                paired_tt_server(full_id, true, true),
            ],
            Vec::new(),
        );

        let base_rule = default_scheduled_sync_rule();

        // Missing write permission is rejected even in Incremental mode.
        let no_write = fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: false,
                auto_sync_enabled: true,
                interval_minutes: 30,
                target: Some(SyncAutomationTarget::Tt {
                    server_device_id: readonly_id.to_string(),
                }),
                sync_mode: SyncMode::Incremental,
                selection: base_rule.selection.clone(),
            })
            .await
            .expect_err("TT-Sync without write permission must be rejected");
        assert!(matches!(no_write, DomainError::AuthenticationError(_)));
        assert!(no_write.to_string().contains("write"));

        // Write without mirror_delete is rejected in Mirror mode.
        let no_mirror_delete = fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: false,
                auto_sync_enabled: true,
                interval_minutes: 30,
                target: Some(SyncAutomationTarget::Tt {
                    server_device_id: write_only_id.to_string(),
                }),
                sync_mode: SyncMode::Mirror,
                selection: base_rule.selection.clone(),
            })
            .await
            .expect_err("Mirror mode without mirror_delete permission must be rejected");
        assert!(matches!(
            no_mirror_delete,
            DomainError::AuthenticationError(_)
        ));
        assert!(no_mirror_delete.to_string().contains("mirror_delete"));
        assert_eq!(
            fixture
                .rule_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            0,
            "rejected configs must never persist"
        );

        // Write without mirror_delete succeeds in Incremental mode.
        fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: false,
                auto_sync_enabled: true,
                interval_minutes: 30,
                target: Some(SyncAutomationTarget::Tt {
                    server_device_id: write_only_id.to_string(),
                }),
                sync_mode: SyncMode::Incremental,
                selection: base_rule.selection.clone(),
            })
            .await
            .expect("Incremental mode with write permission succeeds");

        // Write + mirror_delete succeeds in Mirror mode.
        fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: false,
                auto_sync_enabled: true,
                interval_minutes: 30,
                target: Some(SyncAutomationTarget::Tt {
                    server_device_id: full_id.to_string(),
                }),
                sync_mode: SyncMode::Mirror,
                selection: base_rule.selection,
            })
            .await
            .expect("Mirror mode with write + mirror_delete succeeds");
    }

    #[tokio::test]
    async fn live_ios_policy_disallowing_lan_sync_rejects_auto_start_targets_and_alerts_on_startup()
    {
        let lan_peer_id = "22222222-2222-4222-8222-222222222222";
        let fixture = make_live_fixture(
            false,
            true,
            vec![paired_lan_device(lan_peer_id)],
            Vec::new(),
            Vec::new(),
        );
        let base_rule = default_scheduled_sync_rule();

        // 1. Enabling LAN server auto-start is rejected.
        let auto_start_err = fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: true,
                auto_sync_enabled: false,
                interval_minutes: 30,
                target: None,
                sync_mode: SyncMode::Incremental,
                selection: base_rule.selection.clone(),
            })
            .await
            .expect_err("lan_server_auto_start must be rejected when lan_sync_allowed is false");
        assert!(matches!(auto_start_err, DomainError::InvalidData(_)));

        // 2. Enabling a LAN target is rejected.
        let lan_target_err = fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: false,
                auto_sync_enabled: true,
                interval_minutes: 30,
                target: Some(SyncAutomationTarget::Lan {
                    device_id: lan_peer_id.to_string(),
                }),
                sync_mode: SyncMode::Incremental,
                selection: base_rule.selection,
            })
            .await
            .expect_err("LAN target must be rejected when lan_sync_allowed is false");
        assert!(matches!(lan_target_err, DomainError::InvalidData(_)));
        assert_eq!(
            fixture
                .lan_settings_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );

        // 3. Startup with persisted auto_start = true records error, alerts via warning toast, and does not start server.
        fixture.service.start_lan_server_if_enabled().await;
        assert_eq!(
            fixture
                .lan_server
                .start_calls
                .load(std::sync::atomic::Ordering::Acquire),
            0,
            "LAN server must never start when platform policy forbids LAN sync"
        );
        let status = fixture.service.get_status().await;
        assert!(
            status
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("platform policy"))
        );
        assert!(status.last_error_at_ms.is_some());
        let toasts = fixture.events.toasts.lock().unwrap();
        assert_eq!(toasts.len(), 1);
        assert!(matches!(toasts[0].level, SyncAutomationToastLevel::Warning));
        assert_eq!(toasts[0].message, "LAN Sync auto-start failed.");
    }

    #[tokio::test]
    async fn live_scheduled_lan_push_rejects_when_local_lan_server_is_not_running() {
        let lan_peer_id = "22222222-2222-4222-8222-222222222222";
        let fixture = make_live_fixture(
            true,
            false,
            vec![paired_lan_device(lan_peer_id)],
            Vec::new(),
            Vec::new(),
        );
        let rule = ScheduledSyncRule {
            enabled: true,
            target: Some(SyncAutomationTarget::Lan {
                device_id: lan_peer_id.to_string(),
            }),
            ..default_scheduled_sync_rule()
        };

        let result = fixture.service.run_scheduled_upload(rule).await;
        assert!(result.is_none());
        assert!(
            fixture.executor.executed_jobs.lock().unwrap().is_empty(),
            "scheduled LAN push must not dispatch a sync job when local LAN server is stopped"
        );
        let status = fixture.service.get_status().await;
        assert!(!status.running);
        assert!(
            status
                .last_error
                .as_deref()
                .is_some_and(|msg| msg.contains("LAN Sync server is not running"))
        );
        assert!(status.last_error_at_ms.is_some());
        let toasts = fixture.events.toasts.lock().unwrap();
        assert_eq!(toasts.len(), 1);
        assert!(matches!(toasts[0].level, SyncAutomationToastLevel::Warning));
    }

    #[tokio::test]
    async fn live_disabled_rule_allows_saving_targets_referencing_deleted_peers() {
        let fixture = make_live_fixture(true, false, Vec::new(), Vec::new(), Vec::new());
        let base_rule = default_scheduled_sync_rule();

        // Deleted LAN peer can still be saved when auto_sync_enabled is false.
        let saved_lan = fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: false,
                auto_sync_enabled: false,
                interval_minutes: 30,
                target: Some(SyncAutomationTarget::Lan {
                    device_id: "99999999-9999-4999-8999-999999999999".to_string(),
                }),
                sync_mode: SyncMode::Incremental,
                selection: base_rule.selection.clone(),
            })
            .await
            .expect("disabled rule referencing deleted LAN peer should save");
        assert!(!saved_lan.auto_sync_enabled);

        // Deleted TT-Sync server can still be saved when auto_sync_enabled is false.
        let saved_tt = fixture
            .service
            .update_config(SyncAutomationConfig {
                lan_server_auto_start: false,
                auto_sync_enabled: false,
                interval_minutes: 30,
                target: Some(SyncAutomationTarget::Tt {
                    server_device_id: "88888888-8888-4888-8888-888888888888".to_string(),
                }),
                sync_mode: SyncMode::Mirror,
                selection: base_rule.selection,
            })
            .await
            .expect("disabled rule referencing deleted TT-Sync server should save");
        assert!(!saved_tt.auto_sync_enabled);
        assert_eq!(
            fixture
                .rule_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            2
        );
    }

    #[tokio::test]
    async fn failed_upload_resets_running_and_preserves_last_success_timestamp() {
        let server_id = "22222222-2222-4222-8222-222222222222";
        let fixture = make_live_fixture(
            true,
            false,
            Vec::new(),
            vec![paired_tt_server(server_id, true, true)],
            vec![
                Ok(SyncExecutionReport::completed(
                    SyncJobSummary::new(2, 128, 0),
                    LocalAppliedChangeSummary::default(),
                )),
                Err(SyncExecutionFailure::without_local_mutation(
                    DomainError::InternalError("remote timeout".to_string()),
                )),
            ],
        );
        let rule = ScheduledSyncRule {
            enabled: true,
            target: Some(SyncAutomationTarget::Tt {
                server_device_id: server_id.to_string(),
            }),
            ..default_scheduled_sync_rule()
        };

        assert!(matches!(
            fixture.service.run_scheduled_upload(rule.clone()).await,
            Some(AutomationSuccess::Completed)
        ));
        let first_status = fixture.service.get_status().await;
        let first_success_ts = first_status
            .last_success_at_ms
            .expect("initial upload should record last_success_at_ms");
        assert!(!first_status.running);

        // Subsequent failed upload must reset running = false while preserving last_success_at_ms.
        assert!(fixture.service.run_scheduled_upload(rule).await.is_none());
        let failed_status = fixture.service.get_status().await;
        assert!(!failed_status.running);
        assert_eq!(failed_status.last_success_at_ms, Some(first_success_ts));
        assert!(
            failed_status
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("remote timeout"))
        );
        assert!(failed_status.last_error_at_ms.is_some());
        let toasts = fixture.events.toasts.lock().unwrap();
        assert_eq!(toasts.len(), 1);
        assert!(matches!(toasts[0].level, SyncAutomationToastLevel::Warning));
        assert!(
            toasts[0]
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("remote timeout"))
        );
    }

    #[tokio::test]
    async fn policy_v1_automation_rules_pause_safely_migrate_and_persist_canonical() {
        let target = Some(SyncAutomationTarget::Tt {
            server_device_id: "22222222-2222-4222-8222-222222222222".to_string(),
        });

        // Case 1: enabled=true with mixed supported + legacy/unknown dataset IDs.
        let enabled_repo = Arc::new(LiveTestRuleRepository::new(ScheduledSyncRule {
            enabled: true,
            interval_minutes: 15,
            target: target.clone(),
            sync_mode: SyncMode::Incremental,
            selection: DatasetSelection::new(
                1,
                vec![
                    "settings.core".to_string(),
                    "legacy.v1.unknown".to_string(),
                    "chat.character.history".to_string(),
                    "settings.core".to_string(),
                ],
            ),
            require_bundle_zstd: true,
        }));
        let service_enabled = service_with_repositories(
            enabled_repo.clone(),
            Arc::new(NoopLanSettingsRepository(OverwritePolicy::Exact)),
        );
        let config_enabled = service_enabled
            .get_config()
            .await
            .expect("legacy enabled policy v1 rule must migrate cleanly");
        assert!(!config_enabled.auto_sync_enabled);
        assert_eq!(
            config_enabled.selection.policy_version,
            DATASET_POLICY_VERSION
        );
        assert_eq!(
            config_enabled.selection.dataset_ids,
            vec![
                "settings.core".to_string(),
                "chat.character.history".to_string(),
            ]
        );
        assert!(
            !config_enabled
                .selection
                .dataset_ids
                .iter()
                .any(|id| id == "secrets.api_keys" || id == "backups")
        );
        assert_eq!(
            enabled_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            1,
            "migrated policy v1 rule must be persisted canonically"
        );
        assert!(validate_sync_automation_config(&config_enabled).is_ok());

        // Case 2: enabled=false with ONLY unknown/legacy dataset IDs falls back to safe defaults.
        let disabled_repo = Arc::new(LiveTestRuleRepository::new(ScheduledSyncRule {
            enabled: false,
            interval_minutes: 30,
            target: None,
            sync_mode: SyncMode::Mirror,
            selection: DatasetSelection::new(
                1,
                vec![
                    "legacy.removed".to_string(),
                    "tauritavern.default".to_string(),
                ],
            ),
            require_bundle_zstd: true,
        }));
        let service_disabled = service_with_repositories(
            disabled_repo.clone(),
            Arc::new(NoopLanSettingsRepository(OverwritePolicy::Exact)),
        );
        let config_disabled = service_disabled
            .get_config()
            .await
            .expect("legacy disabled policy v1 rule must migrate cleanly");
        assert!(!config_disabled.auto_sync_enabled);
        assert_eq!(config_disabled.selection, lumen_tavern_default_selection());
        assert!(
            !config_disabled
                .selection
                .dataset_ids
                .iter()
                .any(|id| id == "secrets.api_keys" || id == "backups")
        );
        assert_eq!(
            disabled_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(validate_sync_automation_config(&config_disabled).is_ok());
    }

    #[tokio::test]
    async fn policy_v1_migration_excludes_sensitive_datasets_and_preserves_explicit_v2_selection() {
        let target = Some(SyncAutomationTarget::Tt {
            server_device_id: "22222222-2222-4222-8222-222222222222".to_string(),
        });

        // (a) Legacy Policy v1 rule with ["settings.core", "secrets.api_keys", "backups"]
        //     keeps ONLY ["settings.core"], pauses auto-sync, bumps policy_version, and persists.
        let mixed_sensitive_repo = Arc::new(LiveTestRuleRepository::new(ScheduledSyncRule {
            enabled: true,
            interval_minutes: 15,
            target: target.clone(),
            sync_mode: SyncMode::Incremental,
            selection: DatasetSelection::new(
                1,
                vec![
                    "settings.core".to_string(),
                    "secrets.api_keys".to_string(),
                    "backups".to_string(),
                ],
            ),
            require_bundle_zstd: true,
        }));
        let mixed_service = service_with_repositories(
            mixed_sensitive_repo.clone(),
            Arc::new(NoopLanSettingsRepository(OverwritePolicy::Exact)),
        );
        let mixed_config = mixed_service
            .get_config()
            .await
            .expect("v1 rule with mixed sensitive datasets must migrate cleanly");
        assert!(!mixed_config.auto_sync_enabled);
        assert_eq!(
            mixed_config.selection.policy_version,
            DATASET_POLICY_VERSION
        );
        assert_eq!(
            mixed_config.selection.dataset_ids,
            vec!["settings.core".to_string()]
        );
        assert_eq!(
            mixed_sensitive_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(validate_sync_automation_config(&mixed_config).is_ok());

        // (b) Legacy Policy v1 rule with ONLY ["secrets.api_keys", "backups"] falls back to
        //     lumen_tavern_default_selection(), pauses auto-sync, bumps policy_version, and persists.
        let sensitive_only_repo = Arc::new(LiveTestRuleRepository::new(ScheduledSyncRule {
            enabled: true,
            interval_minutes: 20,
            target: target.clone(),
            sync_mode: SyncMode::Incremental,
            selection: DatasetSelection::new(
                1,
                vec!["secrets.api_keys".to_string(), "backups".to_string()],
            ),
            require_bundle_zstd: true,
        }));
        let sensitive_only_service = service_with_repositories(
            sensitive_only_repo.clone(),
            Arc::new(NoopLanSettingsRepository(OverwritePolicy::Exact)),
        );
        let sensitive_only_config = sensitive_only_service
            .get_config()
            .await
            .expect("v1 rule with only sensitive datasets must fall back cleanly");
        assert!(!sensitive_only_config.auto_sync_enabled);
        assert_eq!(
            sensitive_only_config.selection,
            lumen_tavern_default_selection()
        );
        assert_eq!(
            sensitive_only_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            1
        );
        assert!(validate_sync_automation_config(&sensitive_only_config).is_ok());

        // (c) Current Policy v2 rule explicitly selecting ["settings.core", "secrets.api_keys", "backups"]
        //     with enabled=true remains completely untouched (enabled stays true, sensitive IDs stay intact,
        //     and no canonical rewrite is triggered).
        let explicit_v2_repo = Arc::new(LiveTestRuleRepository::new(ScheduledSyncRule {
            enabled: true,
            interval_minutes: 30,
            target,
            sync_mode: SyncMode::Incremental,
            selection: DatasetSelection::new(
                DATASET_POLICY_VERSION,
                vec![
                    "settings.core".to_string(),
                    "secrets.api_keys".to_string(),
                    "backups".to_string(),
                ],
            ),
            require_bundle_zstd: true,
        }));
        let explicit_v2_service = service_with_repositories(
            explicit_v2_repo.clone(),
            Arc::new(NoopLanSettingsRepository(OverwritePolicy::Exact)),
        );
        let explicit_v2_config = explicit_v2_service
            .get_config()
            .await
            .expect("explicit v2 rule with sensitive datasets must load untouched");
        assert!(explicit_v2_config.auto_sync_enabled);
        assert_eq!(
            explicit_v2_config.selection.policy_version,
            DATASET_POLICY_VERSION
        );
        assert_eq!(
            explicit_v2_config.selection.dataset_ids,
            vec![
                "settings.core".to_string(),
                "secrets.api_keys".to_string(),
                "backups".to_string(),
            ]
        );
        assert_eq!(
            explicit_v2_repo
                .save_calls
                .load(std::sync::atomic::Ordering::Acquire),
            0,
            "current Policy v2 rule must not trigger a canonical rewrite"
        );
        assert!(validate_sync_automation_config(&explicit_v2_config).is_ok());
    }
}
