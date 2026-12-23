use std::sync::Arc;

use crate::infrastructure::agent_extension_tools::AgentExtensionTools;
use crate::infrastructure::assets::BundledResources;
use crate::infrastructure::logging::llm_api_logs::LlmApiLogStore;
use tt_adapter_http::HttpClientPool;
use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_ports::data_archive::DataArchiveFileGateway;
use tt_ports::generation_background::GenerationBackgroundRuntime;
use tt_ports::lan_sync::PairingApproval;
use tt_ports::repositories::vector_repository::LocalModelDownloadEventPublisher;
use tt_ports::sync::SyncHostEvents;

/// Host values and adapters that composition wires into services. Managed
/// values are the same instances the host serves to commands.
pub(crate) struct HostEnvironment {
    pub(crate) http_client_pool: Arc<HttpClientPool>,
    pub(crate) page_generation: Arc<PageGeneration>,
    pub(crate) llm_api_log_store: Arc<LlmApiLogStore>,
    pub(crate) agent_extension_tools: Arc<AgentExtensionTools>,
    pub(crate) bundled_resources: Arc<dyn BundledResources>,
    pub(crate) generation_background_runtime: Option<Arc<dyn GenerationBackgroundRuntime>>,
    pub(crate) data_archive_file_gateway: Arc<dyn DataArchiveFileGateway>,
    pub(crate) sync_host_events: Arc<dyn SyncHostEvents>,
    pub(crate) pairing_approval: Arc<dyn PairingApproval>,
    pub(crate) local_model_download_events: Arc<dyn LocalModelDownloadEventPublisher>,
    pub(crate) startup_status: Arc<dyn Fn(&str) + Send + Sync>,
    pub(crate) chat_projection_revision_observer:
        Arc<dyn Fn(tt_domain::models::agent::AgentChatRef, i64) + Send + Sync>,
}
