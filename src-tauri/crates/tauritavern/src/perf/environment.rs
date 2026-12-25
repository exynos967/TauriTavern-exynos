//! The host the replay runs in: Tauri's mock runtime, the repository's own bundled resources, and no page, peer,
//! archive or background worker.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tauri::test::{MockRuntime, mock_builder, mock_context, noop_assets};
use tauri::{App, Manager, WebviewWindow, WebviewWindowBuilder};

use crate::app::{AppState, HostEnvironment, SafeMode, StartupProfile};
use crate::infrastructure::agent_extension_tools::AgentExtensionTools;
use crate::infrastructure::assets::{
    BundledResources, list_default_files_under, map_resource_error,
    normalize_resource_relative_path, read_resource_text,
};
use crate::infrastructure::logging::llm_api_logs::new_tauri_llm_api_log_store;
use crate::infrastructure::paths::{RuntimeMode, RuntimePaths};
use crate::presentation::commands as c;
use tt_adapter_http::HttpClientPool;
use tt_adapter_storage_core::commit_stage::PageGeneration;
use tt_application::services::bundled_template_service::BundledTemplateService;
use tt_contracts::lan_discovery::LanDiscoveredDevice;
use tt_contracts::sync::SyncJobEvent;
use tt_contracts::sync_automation::{SyncAutomationStatus, SyncAutomationToastEvent};
use tt_contracts::vector::LocalModelDownloadEvent;
use tt_domain::errors::DomainError;
use tt_ports::bundled_template::BundledTemplateStore;
use tt_ports::data_archive::{
    DataArchiveFileGateway, ExportArchiveExecutionRequest, ImportArchiveExecutionRequest,
    UserBackupArchiveTarget,
};
use tt_ports::lan_sync::{LanPairingApprovalRequest, PairingApproval};
use tt_ports::repositories::vector_repository::LocalModelDownloadEventPublisher;
use tt_ports::sync::SyncHostEvents;

/// `repo` is the checkout whose bundled resources the app ships.
pub(super) fn mock_app(
    repo: &Path,
) -> Result<(App<MockRuntime>, WebviewWindow<MockRuntime>), String> {
    let resources = Arc::new(RepositoryResources::load(repo)?);
    let app = mock_builder()
        .manage(Arc::new(BundledTemplateService::new(resources.clone())))
        .manage(resources)
        .invoke_handler(tauri::generate_handler![
            c::settings_commands::get_tauritavern_settings,
            c::safe_mode_commands::get_safe_mode_prompt,
            c::bridge::get_client_version,
            c::bootstrap_commands::get_bootstrap_metadata,
            c::settings_commands::get_sillytavern_settings,
            c::settings_commands::commit_settings_sections,
            c::extension_commands::get_extensions,
            c::resource_bridge_commands::read_frontend_template,
            c::background_commands::get_all_backgrounds,
            c::image_metadata_commands::image_metadata_handle,
            c::background_commands::get_all_background_metadata,
            c::extension_store_commands::open_extension_store_entry,
            c::extension_store_commands::write_extension_store_entry,
            c::byte_reader_commands::read_bytes,
            c::chunked_commit::begin_chunked_commit,
            c::chunked_commit::append_chunked_commit_chunk,
            c::chunked_commit::finish_chunked_commit,
            c::chunked_commit::abort_chunked_commit,
            c::agent_commands::agent_profile_handle,
            c::skill_commands::list_skills,
            c::mcp_commands::mcp_handle,
            c::character_commands::get_character_chats_by_id,
            c::character_commands::get_character,
            c::chat_commands::open_chat_payload_jsonl,
            c::chat_api_commands::chat_api_handle,
            c::chat_commit_commands::append_chat_message,
            c::chat_completion_commands::compile_chat_context,
            c::agent_commands::agent_run_handle,
            c::agent_session_commands::agent_session_handle,
            c::world_info_commands::get_world_info,
            c::world_info_commands::open_world_info_json,
            c::world_info_commands::world_info_engine_handle,
            c::tokenizer_commands::count_openai_tokens_batch,
            c::avatar_commands::get_personas,
            c::quick_reply_commands::save_quick_reply_set,
            c::secret_commands::secret_handle,
            c::chat_commands::chat_history_generation_started,
            c::chat_commands::chat_history_generation_finished,
        ])
        .build(mock_context(noop_assets()))
        .map_err(|error| error.to_string())?;
    let window = WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .map_err(|error| error.to_string())?;
    Ok((app, window))
}

/// Starts the backend as the app's launch does. `root` holds the data root at `root/data`.
pub(super) async fn start_backend(app: &App<MockRuntime>, root: &Path) -> Result<(), String> {
    let runtime_paths = RuntimePaths::new(RuntimeMode::Standard, root.to_path_buf());
    app.manage(Arc::new(SafeMode::register_launch(&runtime_paths.app_root)));
    let (startup_profile, sqlite_library) =
        StartupProfile::load_with_progress(&runtime_paths.data_root, &|_| {})
            .map_err(|error| error.to_string())?;
    let environment = HostEnvironment {
        http_client_pool: Arc::new(HttpClientPool::new(crate::product::USER_AGENT)),
        page_generation: Arc::new(PageGeneration::default()),
        llm_api_log_store: Arc::new(new_tauri_llm_api_log_store(
            app.handle().clone(),
            runtime_paths.log_root.clone(),
        )),
        agent_extension_tools: Arc::new(AgentExtensionTools::default()),
        bundled_resources: app.state::<Arc<RepositoryResources>>().inner().clone(),
        generation_background_runtime: None,
        data_archive_file_gateway: Arc::new(Detached),
        sync_host_events: Arc::new(Detached),
        pairing_approval: Arc::new(Detached),
        local_model_download_events: Arc::new(Detached),
        startup_status: Arc::new(|_| {}),
        chat_projection_revision_observer: Arc::new(|_, _| {}),
    };
    let state = AppState::new(environment, runtime_paths, startup_profile, sqlite_library)
        .await
        .map_err(|error| error.to_string())?;
    state
        .services
        .library
        .content_service
        .initialize_default_content("default-user")
        .await
        .map_err(|error| error.to_string())?;
    app.manage(Arc::new(state));
    Ok(())
}

/// Bundled resources read from the checkout through the bundle's own source-to-resource mapping.
struct RepositoryResources {
    mappings: Vec<(String, PathBuf)>,
}

impl RepositoryResources {
    fn load(repo: &Path) -> Result<Self, String> {
        let config_dir = repo.join("src-tauri/crates/tauritavern");
        let config_path = config_dir.join("tauri.conf.json");
        let config: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&config_path)
                .map_err(|error| format!("{}: {error}", config_path.display()))?,
        )
        .map_err(|error| format!("{}: {error}", config_path.display()))?;
        let mappings = config["bundle"]["resources"]
            .as_object()
            .ok_or_else(|| format!("{} maps no bundle resources", config_path.display()))?
            .iter()
            .map(|(source, target)| {
                let target = target
                    .as_str()
                    .ok_or("bundle resource target is not a string")?;
                Ok((target.to_string(), config_dir.join(source)))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self { mappings })
    }
}

impl BundledResources for RepositoryResources {
    fn read_bytes(&self, relative_path: &str) -> Result<Vec<u8>, DomainError> {
        let normalized = normalize_resource_relative_path(relative_path)?;
        let path = self
            .mappings
            .iter()
            .find_map(|(target, source)| Some(source.join(normalized.strip_prefix(target)?)))
            .ok_or_else(|| DomainError::NotFound(format!("Resource not found: {normalized}")))?;
        std::fs::read(path).map_err(|error| map_resource_error(&normalized, error))
    }

    fn list_default_files_under(&self, root: &str, prefix: &str) -> Vec<String> {
        list_default_files_under(root, prefix)
    }
}

impl BundledTemplateStore for RepositoryResources {
    fn read_text(&self, relative_path: &str) -> Result<String, DomainError> {
        read_resource_text(self, relative_path)
    }
}

/// No page hears events, and no archive or LAN peer can be reached.
struct Detached;

fn unreachable_in_replay(what: &str) -> DomainError {
    DomainError::InternalError(format!("{what} is not available in the perf replay"))
}

#[async_trait]
impl DataArchiveFileGateway for Detached {
    fn prepare_incoming_import_archive_path(&self) -> Result<PathBuf, DomainError> {
        Err(unreachable_in_replay("Data archive import"))
    }

    fn prepare_import_archive(
        &self,
        _archive_path: &Path,
        _archive_is_temporary: bool,
        _job_id: &str,
    ) -> Result<ImportArchiveExecutionRequest, DomainError> {
        Err(unreachable_in_replay("Data archive import"))
    }

    fn prepare_export_archive(
        &self,
        _job_id: &str,
        _protected_paths: &[PathBuf],
    ) -> Result<ExportArchiveExecutionRequest, DomainError> {
        Err(unreachable_in_replay("Data archive export"))
    }

    fn prepare_user_backup_archive(
        &self,
        _handle: &str,
        _include_secrets: bool,
        _protected_paths: &[PathBuf],
    ) -> Result<UserBackupArchiveTarget, DomainError> {
        Err(unreachable_in_replay("User backup"))
    }

    fn cleanup_directory(&self, _path: &Path) {}

    fn cleanup_export(&self, _archive_path: &Path) -> Result<(), DomainError> {
        Ok(())
    }

    async fn initialize_data_root(&self, _data_root: &Path) -> Result<(), DomainError> {
        Err(unreachable_in_replay("Data archive import"))
    }
}

#[async_trait]
impl SyncHostEvents for Detached {
    fn publish_sync_job(&self, _event: SyncJobEvent) {}

    fn publish_automation_status(&self, _status: SyncAutomationStatus) {}

    fn publish_automation_toast(&self, _event: SyncAutomationToastEvent) {}

    fn report_lan_server_error(&self, _message: String) {}

    fn pairing_completed(&self) {}

    async fn set_lan_discovery_enabled(&self, _enabled: bool) -> Result<(), DomainError> {
        Err(unreachable_in_replay("LAN discovery"))
    }

    fn publish_lan_devices_changed(&self, _devices: Vec<LanDiscoveredDevice>) {}
}

impl LocalModelDownloadEventPublisher for Detached {
    fn publish_local_model_download(&self, _event: LocalModelDownloadEvent) {}
}

#[async_trait]
impl PairingApproval for Detached {
    async fn request(&self, _request: LanPairingApprovalRequest) -> Result<bool, DomainError> {
        Err(unreachable_in_replay("LAN pairing"))
    }

    async fn claim(&self, _request_id: &str) -> Result<LanPairingApprovalRequest, DomainError> {
        Err(unreachable_in_replay("LAN pairing"))
    }

    async fn confirm(&self, _request_id: &str, _accept: bool) -> Result<(), DomainError> {
        Err(unreachable_in_replay("LAN pairing"))
    }

    async fn cancel_all(&self) {}
}
