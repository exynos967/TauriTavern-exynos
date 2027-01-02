use serde::{Deserialize, Serialize};
use ttsync_contract::dataset::DatasetSelection;
use ttsync_contract::peer::DeviceId;
use ttsync_contract::sync::{OverwritePolicy, SyncMode, SyncPhase};

use tt_domain::errors::DomainError;

pub const PAIRING_REJECTED_MESSAGE: &str = "Pairing rejected";
pub const TAURI_SYNC_APPLIED_EVENT: &str = "sync:applied";

pub const ALL_SYNC_APPLIED_SCOPES: [&str; 8] = [
    "settings",
    "chats",
    "characters",
    "world_info",
    "presets",
    "secrets",
    "extensions",
    "mcp",
];

/// Emitted to the frontend after `DataChangeReconciler` finishes refreshing backend state
/// following a local sync pull or archive import so the frontend immediately invalidates
/// `InvokeBroker` TTL caches, cancels stale debounced saves, and reloads affected views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAppliedEvent {
    pub reason: String,
    pub dataset_ids: Vec<String>,
    pub all_datasets: bool,
    pub scopes: Vec<String>,
    pub applied_at_ms: i64,
}

impl SyncAppliedEvent {
    /// Builds a normalized `SyncAppliedEvent` from a reconciliation reason and selected
    /// LT-Sync Policy v2 (`DATASET_POLICY_VERSION = 2`) dataset IDs. Unknown dataset IDs
    /// fail safe to `all_datasets = true` so future dataset additions never silently skip
    /// frontend cache invalidation.
    pub fn from_reconcile(
        reason: impl Into<String>,
        dataset_ids: &[String],
        all_datasets: bool,
        applied_at_ms: i64,
    ) -> Self {
        let mut effective_all = all_datasets || dataset_ids.is_empty();
        let mut scope_set = std::collections::BTreeSet::<&'static str>::new();

        if !effective_all {
            for raw_id in dataset_ids {
                let id = raw_id.trim();
                if id.is_empty() {
                    continue;
                }
                match id {
                    "settings.core"
                    | "settings.appearance"
                    | "settings.presets"
                    | "settings.layout"
                    | "ui.themes"
                    | "ui.moving"
                    | "quick.replies"
                    | "media.backgrounds"
                    | "media.assets"
                    | "media.thumbnails"
                    | "media.user_images"
                    | "user.files"
                    | "user.workflows" => {
                        scope_set.insert("settings");
                    }
                    "character.avatars" => {
                        scope_set.insert("settings");
                        scope_set.insert("characters");
                    }
                    "character.cards" | "chat.group.metadata" => {
                        scope_set.insert("characters");
                    }
                    "chat.character.history" | "chat.group.history" | "backups" => {
                        scope_set.insert("chats");
                    }
                    "world.info" | "vectors" => {
                        scope_set.insert("world_info");
                        scope_set.insert("settings");
                    }
                    "world.compiler_ir" => {
                        scope_set.insert("world_info");
                    }
                    "mcp" => {
                        scope_set.insert("mcp");
                    }
                    "preset.openai" | "preset.novelai" | "preset.textgen" | "preset.kobold"
                    | "prompt.instruct" | "prompt.context" | "prompt.sysprompt"
                    | "prompt.reasoning" => {
                        scope_set.insert("presets");
                        scope_set.insert("settings");
                    }
                    "secrets.api_keys" => {
                        scope_set.insert("secrets");
                    }
                    "extensions.local"
                    | "extensions.third_party"
                    | "extensions.sources"
                    | "extensions.store"
                    | "extensions.databases"
                    | "agent.profiles"
                    | "agent.llm_connections"
                    | "agent.skills" => {
                        scope_set.insert("extensions");
                        scope_set.insert("mcp");
                        scope_set.insert("settings");
                    }
                    id if id.starts_with("agent.") => {
                        scope_set.insert("chats");
                    }
                    _ => {
                        effective_all = true;
                        break;
                    }
                }
            }
        }

        let scopes = if effective_all {
            ALL_SYNC_APPLIED_SCOPES
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        } else {
            scope_set.into_iter().map(str::to_owned).collect()
        };

        Self {
            reason: reason.into(),
            dataset_ids: if effective_all {
                Vec::new()
            } else {
                dataset_ids.to_vec()
            },
            all_datasets: effective_all,
            scopes,
            applied_at_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncOperationOptions {
    pub selection: DatasetSelection,
    #[serde(default)]
    pub overwrite_policy: OverwritePolicy,
    #[serde(default)]
    pub require_bundle_zstd: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncEndpointRef {
    LanPeer { device_id: DeviceId },
    RemoteServer { server_device_id: DeviceId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncIntent {
    PullToLocal,
    ReplicateLocalToRemote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncExecutionKind {
    Pull,
    DirectPush,
    RequestRemotePull,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncOrigin {
    Manual,
    Scheduled,
    RemoteRequest { peer_id: DeviceId },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResolvedSyncPolicy {
    Transfer {
        mode: SyncMode,
        options: SyncOperationOptions,
    },
    RemotePullRequest {
        options: SyncOperationOptions,
    },
}

#[derive(Debug, Clone)]
pub struct SyncJobRequest {
    pub endpoint: SyncEndpointRef,
    pub intent: SyncIntent,
    pub origin: SyncOrigin,
    pub policy: ResolvedSyncPolicy,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncJob {
    pub id: String,
    pub endpoint: SyncEndpointRef,
    pub intent: SyncIntent,
    pub execution: SyncExecutionKind,
    pub origin: SyncOrigin,
    pub policy: ResolvedSyncPolicy,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncJobContext {
    pub id: String,
    pub endpoint: SyncEndpointRef,
    pub intent: SyncIntent,
    pub execution: SyncExecutionKind,
    pub origin: SyncOrigin,
}

impl SyncJob {
    pub fn context(&self) -> SyncJobContext {
        SyncJobContext {
            id: self.id.clone(),
            endpoint: self.endpoint.clone(),
            intent: self.intent,
            execution: self.execution,
            origin: self.origin.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncJobSummary {
    pub files_total: usize,
    pub bytes_total: u64,
    pub files_deleted: usize,
}

impl SyncJobSummary {
    pub fn new(files_total: usize, bytes_total: u64, files_deleted: usize) -> Self {
        Self {
            files_total,
            bytes_total,
            files_deleted,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct LocalAppliedChangeSummary {
    pub files_written: usize,
    pub bytes_written: u64,
    pub files_deleted: usize,
    #[serde(skip_serializing_if = "is_false")]
    pub target_changed: bool,
}

impl LocalAppliedChangeSummary {
    pub fn changed(&self) -> bool {
        self.files_written > 0 || self.files_deleted > 0 || self.target_changed
    }

    pub fn unchanged(&self) -> bool {
        !self.changed()
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SyncJobOutcome {
    Completed { summary: SyncJobSummary },
    RemoteRequestAccepted,
}

#[derive(Debug)]
pub struct SyncExecutionReport {
    pub outcome: SyncJobOutcome,
    pub local_applied: LocalAppliedChangeSummary,
}

impl SyncExecutionReport {
    pub fn completed(summary: SyncJobSummary, local_applied: LocalAppliedChangeSummary) -> Self {
        Self {
            outcome: SyncJobOutcome::Completed { summary },
            local_applied,
        }
    }

    pub fn remote_request_accepted() -> Self {
        Self {
            outcome: SyncJobOutcome::RemoteRequestAccepted,
            local_applied: LocalAppliedChangeSummary::default(),
        }
    }
}

#[derive(Debug)]
pub struct SyncExecutionFailure {
    pub error: DomainError,
    pub local_applied: LocalAppliedChangeSummary,
}

impl SyncExecutionFailure {
    pub fn new(error: DomainError, local_applied: LocalAppliedChangeSummary) -> Self {
        Self {
            error,
            local_applied,
        }
    }

    pub fn without_local_mutation(error: DomainError) -> Self {
        Self::new(error, LocalAppliedChangeSummary::default())
    }
}

impl From<DomainError> for SyncExecutionFailure {
    fn from(error: DomainError) -> Self {
        Self::without_local_mutation(error)
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncJobFailureKind {
    WithoutLocalMutation,
    AfterPartialLocalMutation,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SyncJobReportResult {
    Completed {
        summary: SyncJobSummary,
    },
    RemoteRequestAccepted,
    #[serde(rename = "failed")]
    Failed {
        message: String,
        failure_kind: SyncJobFailureKind,
        #[serde(skip_serializing_if = "LocalAppliedChangeSummary::unchanged")]
        local_applied: LocalAppliedChangeSummary,
        #[serde(skip_serializing_if = "Option::is_none")]
        reconcile_error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncJobReport {
    pub job: SyncJob,
    pub result: SyncJobReportResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SyncJobProgressDirection {
    Pull,
    Push,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncJobProgress {
    pub direction: SyncJobProgressDirection,
    pub phase: SyncPhase,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncJobEventStatus {
    Progress,
    Completed,
    RemoteRequestAccepted,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncJobEvent {
    pub status: SyncJobEventStatus,
    pub job: SyncJobContext,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<SyncJobProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<SyncJobReportResult>,
}

impl SyncJobReport {
    pub fn from_outcome(job: SyncJob, outcome: SyncJobOutcome) -> Self {
        let result = match outcome {
            SyncJobOutcome::Completed { summary } => SyncJobReportResult::Completed { summary },
            SyncJobOutcome::RemoteRequestAccepted => SyncJobReportResult::RemoteRequestAccepted,
        };
        Self { job, result }
    }

    pub fn failed_without_local_mutation(job: SyncJob, message: impl Into<String>) -> Self {
        Self {
            job,
            result: SyncJobReportResult::Failed {
                message: message.into(),
                failure_kind: SyncJobFailureKind::WithoutLocalMutation,
                local_applied: LocalAppliedChangeSummary::default(),
                reconcile_error: None,
            },
        }
    }

    pub fn failed_after_partial_local_mutation(
        job: SyncJob,
        message: impl Into<String>,
        local_applied: LocalAppliedChangeSummary,
        reconcile_error: Option<String>,
    ) -> Self {
        Self {
            job,
            result: SyncJobReportResult::Failed {
                message: message.into(),
                failure_kind: SyncJobFailureKind::AfterPartialLocalMutation,
                local_applied,
                reconcile_error,
            },
        }
    }

    pub fn failure_message(&self) -> Option<&str> {
        match &self.result {
            SyncJobReportResult::Failed { message, .. } => Some(message.as_str()),
            _ => None,
        }
    }
}

impl SyncJobEvent {
    pub fn progress(job: SyncJobContext, progress: SyncJobProgress) -> Self {
        Self {
            status: SyncJobEventStatus::Progress,
            job,
            progress: Some(progress),
            result: None,
        }
    }

    pub fn from_report(report: SyncJobReport) -> Self {
        let status = match &report.result {
            SyncJobReportResult::Completed { .. } => SyncJobEventStatus::Completed,
            SyncJobReportResult::RemoteRequestAccepted => SyncJobEventStatus::RemoteRequestAccepted,
            SyncJobReportResult::Failed { .. } => SyncJobEventStatus::Failed,
        };

        Self {
            status,
            job: report.job.context(),
            progress: None,
            result: Some(report.result),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ttsync_contract::dataset::{DATASET_POLICY_VERSION, DatasetSelection};
    use ttsync_contract::peer::DeviceId;
    use ttsync_contract::sync::OverwritePolicy;

    fn options() -> SyncOperationOptions {
        SyncOperationOptions {
            selection: DatasetSelection::new(
                DATASET_POLICY_VERSION,
                vec!["chat.character.history".to_string()],
            ),
            overwrite_policy: OverwritePolicy::Exact,
            require_bundle_zstd: false,
        }
    }

    fn job() -> SyncJob {
        SyncJob {
            id: "job-1".to_string(),
            endpoint: SyncEndpointRef::LanPeer {
                device_id: DeviceId::new("11111111-1111-4111-8111-111111111111".to_string())
                    .unwrap(),
            },
            intent: SyncIntent::PullToLocal,
            execution: SyncExecutionKind::Pull,
            origin: SyncOrigin::Manual,
            policy: ResolvedSyncPolicy::RemotePullRequest { options: options() },
        }
    }

    #[test]
    fn failed_report_keeps_legacy_status_with_failure_kind() {
        let report = SyncJobReport::failed_after_partial_local_mutation(
            job(),
            "download failed",
            LocalAppliedChangeSummary {
                files_written: 1,
                bytes_written: 7,
                files_deleted: 0,
                target_changed: false,
            },
            None,
        );
        let value = serde_json::to_value(report).unwrap();

        assert_eq!(value["result"]["status"], "failed");
        assert_eq!(
            value["result"]["failure_kind"],
            "after_partial_local_mutation"
        );
        assert_eq!(value["result"]["local_applied"]["files_written"], 1);
    }

    #[test]
    fn sync_job_event_exposes_top_level_status() {
        let report = SyncJobReport::failed_without_local_mutation(job(), "busy");
        let event = SyncJobEvent::from_report(report);
        let value = serde_json::to_value(event).unwrap();

        assert_eq!(value["status"], "failed");
        assert_eq!(value["result"]["status"], "failed");
        assert_eq!(value["job"]["id"], "job-1");
        assert!(value["job"].get("policy").is_none());
    }

    #[test]
    fn sync_applied_event_maps_selective_datasets_and_unknown_ids_fail_safe() {
        let chats_only = SyncAppliedEvent::from_reconcile(
            "tt_sync_pull",
            &["chat.character.history".to_string()],
            false,
            1234,
        );
        assert!(!chats_only.all_datasets);
        assert_eq!(chats_only.scopes, vec!["chats"]);
        assert_eq!(chats_only.dataset_ids, vec!["chat.character.history"]);

        let settings_and_chars = SyncAppliedEvent::from_reconcile(
            "lan_sync",
            &[
                "settings.appearance".to_string(),
                "character.cards".to_string(),
            ],
            false,
            2345,
        );
        assert!(!settings_and_chars.all_datasets);
        assert_eq!(settings_and_chars.scopes, vec!["characters", "settings"]);

        let unknown = SyncAppliedEvent::from_reconcile(
            "tt_sync_pull",
            &["future.custom.dataset".to_string()],
            false,
            3456,
        );
        assert!(unknown.all_datasets);
        assert_eq!(unknown.scopes.len(), ALL_SYNC_APPLIED_SCOPES.len());

        let full_import = SyncAppliedEvent::from_reconcile("import", &[], true, 4567);
        assert!(full_import.all_datasets);
        assert_eq!(full_import.scopes.len(), ALL_SYNC_APPLIED_SCOPES.len());

        let compiler_ir = SyncAppliedEvent::from_reconcile(
            "tt_sync_pull",
            &["world.compiler_ir".to_string()],
            false,
            5678,
        );
        assert!(!compiler_ir.all_datasets);
        assert_eq!(compiler_ir.scopes, vec!["world_info"]);
        assert_eq!(compiler_ir.dataset_ids, vec!["world.compiler_ir"]);

        let mcp_only =
            SyncAppliedEvent::from_reconcile("tt_sync_pull", &["mcp".to_string()], false, 6789);
        assert!(!mcp_only.all_datasets);
        assert_eq!(mcp_only.scopes, vec!["mcp"]);
        assert_eq!(mcp_only.dataset_ids, vec!["mcp"]);

        let json = serde_json::to_value(&chats_only).unwrap();
        assert_eq!(json["reason"], "tt_sync_pull");
        assert_eq!(json["allDatasets"], false);
        assert_eq!(json["datasetIds"][0], "chat.character.history");
        assert_eq!(json["appliedAtMs"], 1234);
    }
}
