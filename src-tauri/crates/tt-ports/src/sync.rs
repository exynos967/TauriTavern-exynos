use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tt_contracts::lan_discovery::LanDiscoveredDevice;
use tt_contracts::sync::{
    SyncAppliedEvent, SyncExecutionFailure, SyncExecutionReport, SyncJob, SyncJobEvent,
};
use tt_contracts::sync_automation::{SyncAutomationStatus, SyncAutomationToastEvent};
use tt_domain::errors::DomainError;
use tt_domain::models::tt_sync::{TtSyncIdentity, TtSyncPairedServer};
use ttsync_contract::pair::{PairCompleteRequest, PairCompleteResponse, PairUri};
use ttsync_contract::peer::DeviceId;

#[async_trait]
pub trait DataChangeReconciler: Send + Sync {
    async fn reconcile(&self, reason: &str) -> Result<(), DomainError>;

    /// Reconciles backend caches and emits scoped frontend invalidation events for the given
    /// `ttsync` dataset IDs. Defaults to `reconcile(reason)` for test doubles.
    async fn reconcile_datasets(
        &self,
        reason: &str,
        dataset_ids: &[String],
    ) -> Result<(), DomainError> {
        let _ = dataset_ids;
        self.reconcile(reason).await
    }
}

#[async_trait]
pub trait SyncJobExecutor: Send + Sync {
    async fn execute(&self, job: SyncJob) -> Result<SyncExecutionReport, SyncExecutionFailure>;
}

#[async_trait]
pub trait SyncHostEvents: Send + Sync {
    fn publish_sync_job(&self, event: SyncJobEvent);
    fn publish_automation_status(&self, status: SyncAutomationStatus);
    fn publish_automation_toast(&self, event: SyncAutomationToastEvent);
    fn report_lan_server_error(&self, message: String);
    fn pairing_completed(&self);
    /// Acquire or release host resources required for multicast reception.
    async fn set_lan_discovery_enabled(&self, enabled: bool) -> Result<(), DomainError>;
    fn publish_lan_devices_changed(&self, devices: Vec<LanDiscoveredDevice>);
    fn publish_sync_applied(&self, _event: SyncAppliedEvent) {}
}

#[async_trait]
pub trait TtSyncRepository: Send + Sync {
    async fn load_or_create_identity(&self) -> Result<TtSyncIdentity, DomainError>;
    async fn load_paired_servers(&self) -> Result<Vec<TtSyncPairedServer>, DomainError>;
    async fn upsert_paired_server(&self, server: TtSyncPairedServer) -> Result<(), DomainError>;
    async fn remove_paired_server(&self, server_device_id: &DeviceId) -> Result<(), DomainError>;
}

#[async_trait]
pub trait TtPairingClient: Send + Sync {
    async fn complete_pairing(
        &self,
        pair: &PairUri,
        request: &PairCompleteRequest,
    ) -> Result<PairCompleteResponse, DomainError>;
}

/// Lightweight manifest metadata for one SQLite-backed sync path without holding payload bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncProjectedEntry {
    pub relative_path: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
}

/// One canonical file materialized from SQLite primary storage for selective dataset sync.
#[derive(Clone, Debug)]
pub struct SyncProjectedFile {
    pub relative_path: String,
    pub bytes: Vec<u8>,
    pub modified_ms: u64,
}

/// Reads one disk-staged sync payload through a workspace-bound handle (Phase E1-B),
/// eliminating path-resolution TOCTOU between pull staging writes and transactional SQLite apply.
pub trait SyncStagedPayloadReader: Send + Sync + std::fmt::Debug {
    fn read_bytes(&self) -> Result<Vec<u8>, DomainError>;
}

/// One incoming selective sync mutation targeting SQLite primary storage.
#[derive(Clone, Debug)]
pub enum SyncProjectedMutation {
    Upsert {
        relative_path: String,
        bytes: Vec<u8>,
        modified_ms: u64,
    },
    /// Disk-backed streaming pull staging entry (Phase E1-B): payload bytes live in a private
    /// temporary file on disk rather than accumulating in RAM, and are read one file at a time
    /// inside `apply_mutations` before dropping immediately.
    UpsertStaged {
        relative_path: String,
        staged_path: PathBuf,
        staged_reader: Option<Arc<dyn SyncStagedPayloadReader>>,
        modified_ms: u64,
    },
    Delete {
        relative_path: String,
    },
}

impl SyncProjectedMutation {
    pub fn relative_path(&self) -> &str {
        match self {
            Self::Upsert { relative_path, .. }
            | Self::UpsertStaged { relative_path, .. }
            | Self::Delete { relative_path } => relative_path,
        }
    }
}

/// Outbound port projecting selected datasets out of SQLite primary storage for
/// Sync manifests/transfers and atomically applying incoming dataset-scoped mutations
/// without exposing or overwriting unselected datasets (e.g. `secrets.api_keys`).
pub trait SyncPrimaryStorageProjection: Send + Sync {
    /// Returns `true` when `relative_path` belongs to a structured domain stored in SQLite
    /// rather than a physical file on disk.
    fn owns_sync_path(&self, relative_path: &str) -> bool;

    /// Materializes ONLY SQLite-backed records whose canonical sync paths pass `include_path`.
    ///
    /// When `holds_exclusive_lease` is `false`, the implementation MUST hold a shared
    /// maintenance read lease on primary storage for the full duration of the blocking scan
    /// so concurrent database swaps wait until projection exits. When `true`, the caller
    /// already holds the exclusive maintenance lease on the executing thread and must not re-lock.
    fn project_selected(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedFile>, DomainError>;

    /// Scans lightweight `(relative_path, size_bytes, modified_ms)` entries for manifest
    /// diffing without retaining full payload bytes in memory.
    fn scan_selected_metadata(
        &self,
        include_path: &(dyn Fn(&str) -> bool + Sync),
        holds_exclusive_lease: bool,
    ) -> Result<Vec<SyncProjectedEntry>, DomainError> {
        self.project_selected(include_path, holds_exclusive_lease)
            .map(|files| {
                files
                    .into_iter()
                    .map(|file| SyncProjectedEntry {
                        relative_path: file.relative_path,
                        size_bytes: file.bytes.len() as u64,
                        modified_ms: file.modified_ms,
                    })
                    .collect()
            })
    }

    /// Reads the canonical payload bytes for a single SQLite-owned sync path on demand
    /// (used during Push for files selected by `SyncPlan`).
    fn read_projected_file(
        &self,
        relative_path: &str,
        holds_exclusive_lease: bool,
    ) -> Result<Option<SyncProjectedFile>, DomainError> {
        let mut matches =
            self.project_selected(&|rel| rel == relative_path, holds_exclusive_lease)?;
        Ok(matches
            .drain(..)
            .find(|file| file.relative_path == relative_path))
    }

    /// Applies incoming SQLite-backed upserts and deletes inside a single atomic transaction,
    /// leaving all unselected SQLite tables and rows untouched.
    ///
    /// When `holds_exclusive_lease` is `false`, acquires a shared maintenance lease for the
    /// duration of the blocking write + checkpoint; when `true`, runs under the caller's
    /// exclusive maintenance lease held by the blocking task.
    fn apply_mutations(
        &self,
        mutations: &[SyncProjectedMutation],
        holds_exclusive_lease: bool,
    ) -> Result<(), DomainError>;

    /// Releases any bounded transient scan-to-upload handoff buffers after a sync session ends.
    fn finish_sync_session(&self) {}
}
