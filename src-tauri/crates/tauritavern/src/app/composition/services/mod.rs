mod agent;
pub(in crate::app) mod archive;
mod sync;

use std::path::Path;
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::app::{
    AppServices, LibraryServices, PlatformServices, ProviderServices, RuntimeServices,
    StartupProfile, SyncServices,
};
use tt_adapter_external_import::{HttpExternalImportDownloader, SiteImportContentResolver};
use tt_adapter_llm_http::ProviderWirePayloadBuilder;
use tt_adapter_mcp::RmcpMcpGateway;
use tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator;
use tt_adapter_storage_core::file_system::DataDirectory;
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_adapter_storage_userdata::PngCharacterCardEmbedder;
use tt_adapter_workspace_shell::WorkspaceShellEngine;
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
use tt_application::services::embedding_service::EmbeddingService;
use tt_application::services::extension_service::ExtensionService;
use tt_application::services::extension_store_service::ExtensionStoreService;
use tt_application::services::external_import_service::ExternalImportDownloader;
use tt_application::services::external_import_service::ImportSourceAccessService;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::group_chat_service::GroupChatService;
use tt_application::services::group_service::GroupService;
use tt_application::services::image_metadata_service::ImageMetadataService;
use tt_application::services::llm_connection_service::LlmConnectionService;
use tt_application::services::mcp_service::McpService;
use tt_application::services::preset_service::PresetService;
use tt_application::services::prompt_template_service::{
    HostVariableScopeCoordinator, PromptTemplateService,
};
use tt_application::services::provider_metadata_service::ProviderMetadataService;
use tt_application::services::quick_reply_service::QuickReplyService;
use tt_application::services::regex_service::RegexService;
use tt_application::services::script_service::ScriptService;
use tt_application::services::searxng_search_service::SearxngSearchService;
use tt_application::services::secret_service::SecretService;
use tt_application::services::settings_service::{HttpClientPoolRuntime, SettingsService};
use tt_application::services::skill_service::SkillService;
use tt_application::services::sprite_service::SpriteService;
use tt_application::services::storage_maintenance_coordinator::StorageMaintenanceCoordinator;
use tt_application::services::tavern_helper_service::TavernHelperService;
use tt_application::services::theme_service::ThemeService;
use tt_application::services::tokenization_service::TokenizationService;
use tt_application::services::translate_service::TranslateService;
use tt_application::services::tts_service::TtsService;
use tt_application::services::update_service::UpdateService;
use tt_application::services::user_endpoint_access_service::UserEndpointAccessService;
use tt_application::services::vector_service::VectorService;
use tt_application::services::world_info_engine_service::WorldInfoEngineService;
use tt_application::services::world_info_service::WorldInfoService;
use tt_domain::errors::DomainError;
use tt_ports::database::PrimaryStorageMaintenance;

use super::{HostEnvironment, adapters, repositories};

pub(super) async fn build(
    environment: &HostEnvironment,
    app_root: &Path,
    data_directory: &DataDirectory,
    startup_profile: &StartupProfile,
    sqlite_library: Option<Arc<tt_adapter_storage_core::sqlite::SqliteLibrary>>,
) -> Result<AppServices, DomainError> {
    let tauritavern_settings = &startup_profile.tauritavern_settings;
    let repositories = repositories::build(
        environment,
        app_root,
        data_directory,
        tauritavern_settings,
        sqlite_library,
    )
    .await?;
    let ios_policy = startup_profile.ios_policy.clone();

    let http_client_pool = environment.http_client_pool.clone();
    let external_import_downloader: Arc<dyn ExternalImportDownloader> =
        Arc::new(HttpExternalImportDownloader::new(http_client_pool.clone()));
    let request_proxy_runtime: Arc<dyn HttpClientPoolRuntime> = http_client_pool.clone();

    let content_service = Arc::new(ContentService::new(
        repositories.content_repository.clone(),
        external_import_downloader.clone(),
        Arc::new(SiteImportContentResolver::new(
            external_import_downloader.clone(),
        )),
        Arc::new(PngCharacterCardEmbedder::new(Arc::new(
            tt_adapter_media::MediaAvatarImageProcessor,
        ))),
    ));
    let asset_service = Arc::new(AssetService::new(
        repositories.asset_repository.clone(),
        external_import_downloader.clone(),
    ));
    let local_mutation_gate = Arc::new(Semaphore::new(1));
    let host_scope_coordinator = Arc::new(
        HostVariableScopeCoordinator::new().with_chat_projection_revision_observer(
            environment.chat_projection_revision_observer.clone(),
        ),
    );
    let extension_service = Arc::new(ExtensionService::new(
        repositories.extension_repository.clone(),
        local_mutation_gate.clone(),
    ));
    let extension_store_service = Arc::new(ExtensionStoreService::new(
        repositories.extension_store_repository.clone(),
    ));
    let avatar_service = Arc::new(AvatarService::new(repositories.avatar_repository.clone()));
    let image_metadata_service = Arc::new(ImageMetadataService::new(
        repositories.image_metadata_repository.clone(),
    ));
    let background_service = Arc::new(BackgroundService::new(
        repositories.background_repository.clone(),
        repositories.image_metadata_repository.clone(),
    ));
    let theme_service = Arc::new(ThemeService::new(repositories.theme_repository.clone()));
    let script_service = Arc::new(
        ScriptService::new(
            repositories.script_repository.clone(),
            repositories.character_repository.clone(),
            repositories.preset_repository.clone(),
        )
        .with_host_scope_coordinator(host_scope_coordinator.clone()),
    );
    let preset_service = Arc::new(
        PresetService::new(repositories.preset_repository.clone())
            .with_script_service(script_service.clone()),
    );
    let quick_reply_service = Arc::new(QuickReplyService::new(
        repositories.quick_reply_repository.clone(),
    ));
    let skill_service = Arc::new(SkillService::with_external_import_downloader(
        repositories.skill_repository.clone(),
        external_import_downloader,
    ));
    let sprite_service = Arc::new(SpriteService::new(repositories.sprite_repository.clone()));
    let llm_connection_service = Arc::new(LlmConnectionService::new(
        repositories.llm_connection_repository.clone(),
        repositories.settings_repository.clone(),
    ));
    let user_endpoint_access_service = Arc::new(
        UserEndpointAccessService::initialize(
            repositories.user_endpoint_grant_repository.clone(),
            request_proxy_runtime.clone(),
        )
        .await,
    );
    let import_source_access_service = Arc::new(
        ImportSourceAccessService::initialize(repositories.import_source_grant_repository.clone())
            .await,
    );
    let mcp_gateway = Arc::new(RmcpMcpGateway::new(http_client_pool));
    let mcp_service = Arc::new(McpService::new(
        repositories.mcp_server_repository.clone(),
        mcp_gateway,
        tauritavern_settings.allow_keys_exposure,
    ));
    let generation_runtime = Arc::new(GenerationRuntime::new(
        environment.generation_background_runtime.clone(),
        tauritavern_settings.generation_notifications_enabled,
    ));
    let chat_completion_service = Arc::new(ChatCompletionService::new(
        repositories.chat_completion_repository.clone(),
        Arc::new(ProviderWirePayloadBuilder),
        repositories.secret_repository.clone(),
        repositories.settings_repository.clone(),
        repositories.prompt_cache_repository.clone(),
        generation_runtime.clone(),
        ios_policy.clone(),
    ));
    let provider_metadata_service = Arc::new(ProviderMetadataService::new(
        repositories.provider_metadata_repository.clone(),
        repositories.secret_repository.clone(),
        ios_policy.clone(),
    ));
    let searxng_search_service = Arc::new(SearxngSearchService::new(
        repositories.searxng_search_repository.clone(),
    ));
    let cors_proxy_service = Arc::new(CorsProxyService::new(
        repositories.cors_proxy_repository.clone(),
    ));
    let embedding_service = Arc::new(EmbeddingService::new(
        repositories.remote_embedding_repository.clone(),
        repositories.local_embedding_repository.clone(),
        repositories.secret_repository.clone(),
        ios_policy.clone(),
    ));
    let vector_service = Arc::new(VectorService::new(
        repositories.vector_repository.clone(),
        embedding_service.clone(),
    ));
    let tokenization_service = Arc::new(TokenizationService::new(
        repositories.tokenizer_repository.clone(),
    ));
    struct SqlitePrimaryStorageMaintenance {
        library: Arc<SqliteLibrary>,
    }
    #[async_trait::async_trait]
    impl PrimaryStorageMaintenance for SqlitePrimaryStorageMaintenance {
        async fn prepare_maintenance(
            &self,
            close_connections: bool,
            non_blocking: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            if non_blocking {
                self.library
                    .try_prepare_maintenance_async(close_connections, true)
                    .await
            } else {
                self.library
                    .prepare_maintenance_async(close_connections, true)
                    .await
            }
        }

        async fn prepare_sync_maintenance(
            &self,
            _receiving: bool,
        ) -> Result<tokio::sync::OwnedRwLockWriteGuard<()>, DomainError> {
            // Selective Sync reads/mutates SQLite via `SqliteSyncProjection` and never
            // reads or replaces `library.db` on disk, so closing connections and running
            // an upfront WAL truncate is unnecessary overhead.
            self.library.try_acquire_maintenance_lock()
        }
    }
    let storage_maintenance = Arc::new(
        StorageMaintenanceCoordinator::with_primary_storage(Arc::new(
            SqlitePrimaryStorageMaintenance {
                library: Arc::clone(&repositories.sqlite_library),
            },
        ))
        .with_maintenance_hook(repositories.vector_store.clone()),
    );
    let chat_state_service = Arc::new(ChatStateService::new(
        repositories.chat_state_repository.clone(),
        repositories.settings_repository.clone(),
    ));
    let world_info_engine_service = Arc::new(WorldInfoEngineService::new(
        repositories.world_info_repository.clone(),
        repositories.worldinfo_vector_repository.clone(),
        embedding_service,
        tokenization_service.clone(),
    ));
    let regex_service = Arc::new(RegexService::new(
        repositories.settings_repository.clone(),
        repositories.character_repository.clone(),
        repositories.preset_repository.clone(),
    ));
    let prompt_template_service = Arc::new(
        PromptTemplateService::new(
            Arc::new(QuickJsPromptTemplateEvaluator::new()),
            chat_state_service.clone(),
            repositories.world_info_repository.clone(),
            repositories.character_repository.clone(),
            repositories.chat_repository.clone(),
            repositories.group_chat_repository.clone(),
        )
        .with_context_repositories(
            repositories.preset_repository.clone(),
            repositories.settings_repository.clone(),
        )
        .with_host_scope_coordinator(host_scope_coordinator.clone()),
    );
    let context_compiler_service = Arc::new(ContextCompilerService::new(
        world_info_engine_service.clone(),
        chat_state_service.clone(),
        prompt_template_service.clone(),
        regex_service.clone(),
        repositories.character_repository.clone(),
        repositories.chat_repository.clone(),
        repositories.group_chat_repository.clone(),
        repositories.preset_repository.clone(),
        repositories.settings_repository.clone(),
        tokenization_service.clone(),
        llm_connection_service.clone(),
    ));
    let compiled_turn_coordinator = Arc::new(CompiledTurnCoordinator::new(
        context_compiler_service.clone(),
        chat_state_service.clone(),
        host_scope_coordinator.clone(),
    ));
    let agent_services = agent::build(
        &repositories,
        agent::AgentDependencies {
            tool_image_normalizer: Arc::new(tt_adapter_media::MediaToolImageNormalizer),
            skill_service: skill_service.clone(),
            chat_completion_service: chat_completion_service.clone(),
            llm_connection_service: llm_connection_service.clone(),
            context_compiler_service: context_compiler_service.clone(),
            world_info_engine_service: world_info_engine_service.clone(),
            chat_state_service: chat_state_service.clone(),
            prompt_template_service: prompt_template_service.clone(),
            mcp_service: mcp_service.clone(),
            tokenization_service: tokenization_service.clone(),
            workspace_shell: Arc::new(WorkspaceShellEngine),
            extension_tools: environment.agent_extension_tools.clone(),
        },
    );
    let translate_service = Arc::new(TranslateService::new(
        repositories.translate_repository.clone(),
        repositories.secret_repository.clone(),
    ));
    let tts_service = Arc::new(TtsService::new(
        repositories.tts_repository.clone(),
        repositories.secret_repository.clone(),
    ));
    let world_info_service = Arc::new(WorldInfoService::new(
        repositories.world_info_repository.clone(),
    ));
    let update_service = Arc::new(UpdateService::new(
        repositories.update_repository.clone(),
        crate::product::VERSION,
        crate::product::optional_build_value(crate::product::GIT_REVISION),
    ));

    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        repositories.chat_repository.clone(),
        repositories.group_chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(
        ChatCommitService::new(
            repositories.chat_commit_repository.clone(),
            chat_history_coordinator.clone(),
        )
        .with_host_scope_coordinator(host_scope_coordinator.clone()),
    );
    let tavern_helper_service = Arc::new(
        TavernHelperService::new(
            chat_state_service.clone(),
            world_info_engine_service.clone(),
            repositories.world_info_repository.clone(),
            repositories.chat_repository.clone(),
            repositories.group_chat_repository.clone(),
            chat_commit_service.clone(),
            repositories.character_repository.clone(),
            repositories.preset_repository.clone(),
            repositories.script_repository.clone(),
            repositories.settings_repository.clone(),
            regex_service,
            context_compiler_service.clone(),
            chat_completion_service.clone(),
            generation_runtime.clone(),
            llm_connection_service.clone(),
        )
        .with_host_scope_coordinator(host_scope_coordinator.clone())
        .with_compiled_turn_coordinator(compiled_turn_coordinator.clone()),
    );

    let group_service = Arc::new(GroupService::new(
        repositories.group_repository.clone(),
        agent_services.agent_workspace_lifecycle_service.clone(),
        chat_history_coordinator.clone(),
    ));
    let character_service = Arc::new(
        CharacterService::new(
            repositories.character_repository.clone(),
            repositories.chat_repository.clone(),
            repositories.world_info_repository.clone(),
            agent_services.agent_workspace_lifecycle_service.clone(),
            chat_history_coordinator.clone(),
        )
        .with_script_service(script_service.clone())
        .with_host_scope_coordinator(host_scope_coordinator.clone()),
    );
    let chat_service = Arc::new(ChatService::new(
        repositories.chat_repository.clone(),
        agent_services.agent_workspace_lifecycle_service.clone(),
        chat_history_coordinator.clone(),
    ));
    let group_chat_service = Arc::new(GroupChatService::new(
        repositories.group_chat_repository.clone(),
        agent_services.agent_workspace_lifecycle_service.clone(),
        chat_history_coordinator.clone(),
    ));
    let secret_service = Arc::new(SecretService::new(
        repositories.secret_repository.clone(),
        tauritavern_settings.allow_keys_exposure,
    ));
    let settings_service = Arc::new(SettingsService::new(
        repositories.avatar_repository.clone(),
        repositories.settings_repository.clone(),
        request_proxy_runtime,
        repositories.chat_backup_runtime.clone(),
        generation_runtime.clone(),
    ));
    let data_change_reconciler = Arc::new(adapters::ServiceCacheReconciler {
        sqlite_library: Arc::clone(&repositories.sqlite_library),
        character_service: character_service.clone(),
        settings_service: settings_service.clone(),
        mcp_service: mcp_service.clone(),
        chat_history_coordinator: chat_history_coordinator.clone(),
        sync_host_events: Some(environment.sync_host_events.clone()),
    });
    let data_archive_service = archive::build(
        environment,
        Arc::clone(&repositories.sqlite_library),
        data_change_reconciler.clone(),
        storage_maintenance.clone(),
    );
    let sync_services = sync::build(
        environment,
        data_directory,
        Arc::clone(&repositories.sqlite_library),
        data_change_reconciler,
        &ios_policy,
        local_mutation_gate,
        storage_maintenance.clone(),
    );

    Ok(AppServices {
        library: LibraryServices {
            character_service,
            chat_service,
            group_chat_service,
            chat_history_coordinator,
            chat_commit_service,
            settings_service,
            secret_service,
            skill_service,
            sprite_service,
            content_service,
            asset_service,
            extension_service,
            extension_store_service,
            avatar_service,
            group_service,
            background_service,
            image_metadata_service,
            theme_service,
            preset_service,
            quick_reply_service,
            world_info_service,
            script_service,
        },
        runtime: RuntimeServices {
            agent_profile_service: agent_services.agent_profile_service,
            agent_profile_diagnostic_service: agent_services.agent_profile_diagnostic_service,
            agent_run_history_service: agent_services.agent_run_history_service,
            agent_run_retention_automation_service: agent_services
                .agent_run_retention_automation_service,
            agent_runtime_service: agent_services.agent_runtime_service,
            agent_workspace_lifecycle_service: agent_services.agent_workspace_lifecycle_service,
            chat_state_service,
            context_compiler_service,
            prompt_template_service,
            host_scope_coordinator,
            compiled_turn_coordinator,
            tavern_helper_service,
            world_info_engine_service,
            generation_runtime,
            mcp_service,
            vector_service,
            tokenization_service,
        },
        providers: ProviderServices {
            chat_completion_service,
            llm_connection_service,
            provider_metadata_service,
            searxng_search_service,
            cors_proxy_service,
            translate_service,
            tts_service,
        },
        sync: SyncServices {
            lan_sync_service: sync_services.lan_sync_service,
            tt_sync_service: sync_services.tt_sync_service,
            sync_automation_service: sync_services.sync_automation_service,
            data_archive_service,
        },
        platform: PlatformServices {
            user_endpoint_access_service,
            import_source_access_service,
            storage_maintenance,
            update_service,
            sqlite_library: repositories.sqlite_library,
        },
    })
}
