use std::sync::Arc;

use tauri::{AppHandle, Emitter, Manager};

use crate::app::HostEnvironment;
use crate::app::backend_readiness::{BackendReadiness, STARTUP_STATUS_EVENT};
use crate::infrastructure::agent_extension_tools::AgentExtensionTools;
use crate::infrastructure::bundled_resources::BundledResourceStore;
use crate::infrastructure::logging::llm_api_logs::LlmApiLogStore;
use crate::infrastructure::persistence::data_archive_adapters::TauriDataArchiveFileGateway;
use crate::infrastructure::{sync_host, vector_host};
use tt_adapter_http::HttpClientPool;
use tt_adapter_storage_core::commit_stage::PageGeneration;

pub(crate) const CHAT_PROJECTION_REVISION_ADVANCED_EVENT: &str =
    "chat:projection-revision-advanced";

pub(crate) fn host_environment(app_handle: &AppHandle) -> HostEnvironment {
    HostEnvironment {
        http_client_pool: app_handle.state::<Arc<HttpClientPool>>().inner().clone(),
        page_generation: app_handle.state::<Arc<PageGeneration>>().inner().clone(),
        llm_api_log_store: app_handle.state::<Arc<LlmApiLogStore>>().inner().clone(),
        agent_extension_tools: app_handle
            .state::<Arc<AgentExtensionTools>>()
            .inner()
            .clone(),
        bundled_resources: Arc::new(BundledResourceStore::new(app_handle.clone())),
        generation_background_runtime: crate::platform::generation_background::runtime(app_handle),
        data_archive_file_gateway: Arc::new(TauriDataArchiveFileGateway::new(app_handle.clone())),
        sync_host_events: sync_host::sync_host_events(app_handle),
        pairing_approval: sync_host::pairing_approval(app_handle),
        local_model_download_events: vector_host::local_model_download_events(app_handle),
        startup_status: {
            let app_handle = app_handle.clone();
            let readiness = app_handle.state::<Arc<BackendReadiness>>().inner().clone();
            Arc::new(move |stage: &str| {
                readiness.set_stage(stage);
                let _ = app_handle.emit(STARTUP_STATUS_EVENT, stage);
            })
        },
        chat_projection_revision_observer: {
            let app_handle = app_handle.clone();
            Arc::new(move |chat_ref, rev| {
                let _ = app_handle.emit(
                    CHAT_PROJECTION_REVISION_ADVANCED_EVENT,
                    serde_json::json!({ "target": chat_ref, "chatRevision": rev }),
                );
            })
        },
    }
}
