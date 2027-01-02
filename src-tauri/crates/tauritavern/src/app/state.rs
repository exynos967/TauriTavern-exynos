use std::sync::Arc;

use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::infrastructure::paths::RuntimePaths;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_application::services::agent_profile_diagnostic_service::AgentProfileDiagnosticService;
use tt_application::services::agent_profile_service::AgentProfileService;
use tt_application::services::agent_run_history_service::AgentRunHistoryService;
use tt_application::services::agent_run_retention_automation_service::AgentRunRetentionAutomationService;
use tt_application::services::agent_runtime_service::AgentRuntimeService;
use tt_application::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
use tt_application::services::asset_service::AssetService;
use tt_application::services::avatar_service::AvatarService;
use tt_application::services::background_service::BackgroundService;
use tt_application::services::character_service::CharacterService;
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
use tt_application::services::chat_service::ChatService;
use tt_application::services::chat_state_service::ChatStateService;
use tt_application::services::compiled_turn_coordinator::CompiledTurnCoordinator;
use tt_application::services::content_service::ContentService;
use tt_application::services::context_compiler_service::ContextCompilerService;
use tt_application::services::cors_proxy_service::CorsProxyService;
use tt_application::services::data_archive_service::DataArchiveService;
use tt_application::services::extension_service::ExtensionService;
use tt_application::services::extension_store_service::ExtensionStoreService;
use tt_application::services::external_import_service::ImportSourceAccessService;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::group_chat_service::GroupChatService;
use tt_application::services::group_service::GroupService;
use tt_application::services::image_metadata_service::ImageMetadataService;
use tt_application::services::lan_sync_service::LanSyncService;
use tt_application::services::llm_connection_service::LlmConnectionService;
use tt_application::services::mcp_service::McpService;
use tt_application::services::preset_service::PresetService;
use tt_application::services::prompt_template_service::{
    HostVariableScopeCoordinator, PromptTemplateService,
};
use tt_application::services::provider_metadata_service::ProviderMetadataService;
use tt_application::services::quick_reply_service::QuickReplyService;
use tt_application::services::searxng_search_service::SearxngSearchService;
use tt_application::services::secret_service::SecretService;
use tt_application::services::settings_service::SettingsService;
use tt_application::services::skill_service::SkillService;
use tt_application::services::sprite_service::SpriteService;
use tt_application::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator;
use tt_application::services::sync_automation_service::SyncAutomationService;
use tt_application::services::theme_service::ThemeService;
use tt_application::services::tokenization_service::TokenizationService;
use tt_application::services::translate_service::TranslateService;
use tt_application::services::tt_sync_service::TtSyncService;
use tt_application::services::tts_service::TtsService;
use tt_application::services::update_service::UpdateService;
use tt_application::services::user_endpoint_access_service::UserEndpointAccessService;
use tt_application::services::vector_service::VectorService;
use tt_application::services::world_compiler_service::WorldCompilerService;
use tt_application::services::world_info_engine_service::WorldInfoEngineService;
use tt_application::services::world_info_service::WorldInfoService;
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::IosPolicyActivationReport;

use super::{HostEnvironment, StartupProfile, composition};

pub struct AppState {
    pub(crate) services: AppServices,
    pub(crate) lifecycle: AppLifecycle,
    pub(crate) ios_policy: IosPolicyActivationReport,
    /// Serializes request-proxy persistence, HTTP pool switch, and page WebView proxy application
    /// so concurrent updates never apply out of order.
    pub(crate) request_proxy_apply_lock: Mutex<()>,
}

pub(crate) struct AppLifecycle {
    pub(crate) sync_automation_cancel: CancellationToken,
    pub(crate) agent_run_retention_automation_cancel: CancellationToken,
    pub(crate) chat_history_cancel: CancellationToken,
}

impl AppLifecycle {
    fn new() -> Self {
        Self {
            sync_automation_cancel: CancellationToken::new(),
            agent_run_retention_automation_cancel: CancellationToken::new(),
            chat_history_cancel: CancellationToken::new(),
        }
    }
}

/// Domain-grouped service registry replacing the legacy flat 57-field `AppServices` bag.
pub(crate) struct AppServices {
    pub(crate) library: LibraryServices,
    pub(crate) runtime: RuntimeServices,
    pub(crate) providers: ProviderServices,
    pub(crate) sync: SyncServices,
    pub(crate) platform: PlatformServices,
}

/// Core user library, assets, settings, presets, chats, and worlds.
pub(crate) struct LibraryServices {
    pub(crate) character_service: Arc<CharacterService>,
    pub(crate) chat_service: Arc<ChatService>,
    pub(crate) group_chat_service: Arc<GroupChatService>,
    pub(crate) chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    pub(crate) chat_commit_service: Arc<ChatCommitService>,
    pub(crate) settings_service: Arc<SettingsService>,
    pub(crate) secret_service: Arc<SecretService>,
    pub(crate) skill_service: Arc<SkillService>,
    pub(crate) sprite_service: Arc<SpriteService>,
    pub(crate) content_service: Arc<ContentService>,
    pub(crate) asset_service: Arc<AssetService>,
    pub(crate) extension_service: Arc<ExtensionService>,
    pub(crate) extension_store_service: Arc<ExtensionStoreService>,
    pub(crate) avatar_service: Arc<AvatarService>,
    pub(crate) group_service: Arc<GroupService>,
    pub(crate) background_service: Arc<BackgroundService>,
    pub(crate) image_metadata_service: Arc<ImageMetadataService>,
    pub(crate) theme_service: Arc<ThemeService>,
    pub(crate) preset_service: Arc<PresetService>,
    pub(crate) quick_reply_service: Arc<QuickReplyService>,
    pub(crate) world_info_service: Arc<WorldInfoService>,
    #[allow(dead_code)]
    pub world_compiler_service: Arc<WorldCompilerService>,
}

/// Native Agent runtime, Context Compiler, Prompt Template, MCP, and Vector/Token engines.
pub(crate) struct RuntimeServices {
    pub(crate) agent_profile_service: Arc<AgentProfileService>,
    pub(crate) agent_profile_diagnostic_service: Arc<AgentProfileDiagnosticService>,
    pub(crate) agent_run_history_service: Arc<AgentRunHistoryService>,
    pub(crate) agent_run_retention_automation_service: Arc<AgentRunRetentionAutomationService>,
    pub(crate) agent_runtime_service: Arc<AgentRuntimeService>,
    pub(crate) agent_workspace_lifecycle_service: Arc<AgentWorkspaceLifecycleService>,
    pub(crate) chat_state_service: Arc<ChatStateService>,
    pub(crate) context_compiler_service: Arc<ContextCompilerService>,
    pub(crate) prompt_template_service: Arc<PromptTemplateService>,
    #[allow(dead_code)]
    pub(crate) host_scope_coordinator: Arc<HostVariableScopeCoordinator>,
    pub(crate) compiled_turn_coordinator: Arc<CompiledTurnCoordinator>,
    pub(crate) world_info_engine_service: Arc<WorldInfoEngineService>,
    pub(crate) generation_runtime: Arc<GenerationRuntime>,
    pub(crate) mcp_service: Arc<McpService>,
    pub(crate) vector_service: Arc<VectorService>,
    pub(crate) tokenization_service: Arc<TokenizationService>,
}

/// Outbound LLM, completion, metadata, search, proxy, TTS, and translate provider services.
pub(crate) struct ProviderServices {
    pub(crate) chat_completion_service: Arc<ChatCompletionService>,
    pub(crate) llm_connection_service: Arc<LlmConnectionService>,
    pub(crate) provider_metadata_service: Arc<ProviderMetadataService>,
    pub(crate) searxng_search_service: Arc<SearxngSearchService>,
    pub(crate) cors_proxy_service: Arc<CorsProxyService>,
    pub(crate) translate_service: Arc<TranslateService>,
    pub(crate) tts_service: Arc<TtsService>,
}

/// Synchronization (LAN Sync, TT-Sync, automation) and backup archive services.
pub(crate) struct SyncServices {
    pub(crate) lan_sync_service: Arc<LanSyncService>,
    pub(crate) tt_sync_service: Arc<TtSyncService>,
    pub(crate) sync_automation_service: Arc<SyncAutomationService>,
    pub(crate) data_archive_service: Arc<DataArchiveService>,
}

/// Host security grants, storage engines, and application update services.
pub(crate) struct PlatformServices {
    pub(crate) user_endpoint_access_service: Arc<UserEndpointAccessService>,
    pub(crate) import_source_access_service: Arc<ImportSourceAccessService>,
    #[allow(dead_code)]
    pub(crate) storage_maintenance: Arc<StorageMaintenanceCoordinator>,
    pub(crate) update_service: Arc<UpdateService>,
    pub(crate) sqlite_library: Arc<SqliteLibrary>,
}

impl AppState {
    pub(crate) async fn shutdown_storage_async(&self) {
        if let Err(error) = self
            .services
            .platform
            .sqlite_library
            .checkpoint_truncate(false)
        {
            tracing::warn!("Failed to checkpoint SQLite WAL on shutdown: {error}");
        }
    }

    pub(crate) fn shutdown_storage(&self) {
        tauri::async_runtime::block_on(self.shutdown_storage_async());
    }

    pub(crate) async fn new(
        environment: HostEnvironment,
        runtime_paths: RuntimePaths,
        startup_profile: StartupProfile,
        sqlite_library: Option<Arc<SqliteLibrary>>,
    ) -> Result<Self, DomainError> {
        tracing::info!(
            "Initializing application in {:?} mode with data root: {:?}",
            runtime_paths.mode,
            runtime_paths.data_root
        );

        let data_directory =
            composition::initialize_data_directory(&runtime_paths.data_root).await?;
        let services = composition::build_services(
            &environment,
            &runtime_paths.app_root,
            &data_directory,
            &startup_profile,
            sqlite_library,
        )
        .await?;

        tracing::info!("Application initialized successfully");

        Ok(Self {
            services,
            lifecycle: AppLifecycle::new(),
            ios_policy: startup_profile.ios_policy,
            request_proxy_apply_lock: Mutex::new(()),
        })
    }
}
