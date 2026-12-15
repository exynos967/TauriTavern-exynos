use async_trait::async_trait;
use tt_contracts::lan_discovery::LanDiscoveredDevice;
use tt_contracts::sync::{SyncExecutionFailure, SyncExecutionReport, SyncJob, SyncJobEvent};
use tt_contracts::sync_automation::{SyncAutomationStatus, SyncAutomationToastEvent};
use tt_domain::errors::DomainError;
use tt_domain::models::tt_sync::{TtSyncIdentity, TtSyncPairedServer};
use ttsync_contract::pair::{PairCompleteRequest, PairCompleteResponse, PairUri};
use ttsync_contract::peer::DeviceId;

#[async_trait]
pub trait DataChangeReconciler: Send + Sync {
    async fn reconcile(&self, reason: &str) -> Result<(), DomainError>;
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
