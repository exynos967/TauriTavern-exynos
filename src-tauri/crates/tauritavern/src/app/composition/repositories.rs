use std::path::Path;
use std::sync::Arc;

use crate::app::startup_profile::initial_tauritavern_settings;
use crate::infrastructure::apis::github_update_repository::GitHubUpdateRepository;
use crate::infrastructure::assets::read_resource_document;
use crate::infrastructure::builtin_skills::materialize_builtin_skills;
use crate::infrastructure::logging::llm_api_logs::LoggingChatCompletionRepository;
use tt_adapter_extension::FileExtensionRepository;
use tt_adapter_llm_http::{
    HttpChatCompletionRepository, HttpProviderMetadataRepository, HttpVertexAiAccessTokenProvider,
};
use tt_adapter_media::{
    FileAvatarRepository, FileBackgroundRepository, FileImageMetadataRepository,
    MediaAvatarImageProcessor,
};
use tt_adapter_media_http::{
    HttpCorsProxyRepository, HttpEmbeddingRepository, HttpSearxngSearchRepository,
    HttpTranslateRepository, HttpTtsRepository,
};
use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_adapter_storage_core::{
    DataDirectory, FileAssetRepository, FileGrantRepository, SqliteChatRepository,
    SqliteExtensionStoreRepository, SqliteGroupRepository, SqliteLlmConnectionRepository,
    SqliteMcpServerRepository, SqlitePresetRepository, SqlitePromptCacheRepository,
    SqliteQuickReplyRepository, SqliteSecretRepository, SqliteSettingsRepository,
    SqliteThemeRepository,
};
use tt_adapter_storage_userdata::sqlite_migration::run_full_flat_migration_if_needed_with_progress;
use tt_adapter_storage_userdata::{
    FileContentRepository, FileSkillRepository, FileSpriteRepository, SqliteAgentProfileRepository,
    SqliteAgentRepository, SqliteCharacterRepository, SqliteWorldCompilerRepository,
    SqliteWorldInfoRepository,
};
use tt_adapter_tokenization::MiktikTokenizerRepository;
use tt_adapter_vector::{CandleLocalEmbeddingRepository, RedbVectorStore};
use tt_domain::errors::DomainError;
use tt_domain::models::settings::{ChatBackupSettings, TauriTavernSettings};
use tt_ports::repositories::agent_profile_repository::AgentProfileRepository;
use tt_ports::repositories::agent_run_repository::AgentRunRepository;
use tt_ports::repositories::agent_session_repository::AgentSessionRepository;
use tt_ports::repositories::agent_workspace_lifecycle_repository::AgentWorkspaceLifecycleRepository;
use tt_ports::repositories::asset_repository::AssetRepository;
use tt_ports::repositories::avatar_repository::AvatarRepository;
use tt_ports::repositories::background_repository::BackgroundRepository;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_commit_repository::ChatCommitRepository;
use tt_ports::repositories::chat_completion_repository::ChatCompletionRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::chat_state_repository::ChatStateRepository;
use tt_ports::repositories::content_repository::ContentRepository;
use tt_ports::repositories::cors_proxy_repository::CorsProxyRepository;
use tt_ports::repositories::extension_repository::ExtensionRepository;
use tt_ports::repositories::extension_store_repository::ExtensionStoreRepository;
use tt_ports::repositories::grant_repository::GrantRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::group_repository::GroupRepository;
use tt_ports::repositories::image_metadata_repository::ImageMetadataRepository;
use tt_ports::repositories::llm_connection_repository::LlmConnectionRepository;
use tt_ports::repositories::mcp_server_repository::McpServerRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::prompt_cache_repository::PromptCacheRepository;
use tt_ports::repositories::provider_metadata_repository::ProviderMetadataRepository;
use tt_ports::repositories::quick_reply_repository::QuickReplyRepository;
use tt_ports::repositories::searxng_search_repository::SearxngSearchRepository;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::skill_repository::SkillRepository;
use tt_ports::repositories::sprite_repository::SpriteRepository;
use tt_ports::repositories::theme_repository::ThemeRepository;
use tt_ports::repositories::tokenizer_repository::TokenizerRepository;
use tt_ports::repositories::translate_repository::TranslateRepository;
use tt_ports::repositories::tts_repository::TtsRepository;
use tt_ports::repositories::update_repository::UpdateRepository;
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingRepository, RemoteEmbeddingRepository, VectorRepository,
};
use tt_ports::repositories::workspace_repository::WorkspaceRepository;
use tt_ports::repositories::world_compiler_repository::WorldCompilerRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;
use tt_ports::settings::ChatBackupRuntime;

use super::HostEnvironment;

pub(in crate::app::composition) struct AppRepositories {
    pub(in crate::app::composition) sqlite_library: Arc<SqliteLibrary>,
    pub(in crate::app::composition) character_repository: Arc<dyn CharacterRepository>,
    pub(in crate::app::composition) chat_repository: Arc<dyn ChatRepository>,
    pub(in crate::app::composition) group_chat_repository: Arc<dyn GroupChatRepository>,
    pub(in crate::app::composition) chat_commit_repository: Arc<dyn ChatCommitRepository>,
    pub(in crate::app::composition) chat_backup_runtime: Arc<dyn ChatBackupRuntime>,
    pub(in crate::app::composition) settings_repository: Arc<dyn SettingsRepository>,
    pub(in crate::app::composition) prompt_cache_repository: Arc<dyn PromptCacheRepository>,
    pub(in crate::app::composition) secret_repository: Arc<dyn SecretRepository>,
    pub(in crate::app::composition) skill_repository: Arc<dyn SkillRepository>,
    pub(in crate::app::composition) sprite_repository: Arc<dyn SpriteRepository>,
    pub(in crate::app::composition) content_repository: Arc<dyn ContentRepository>,
    pub(in crate::app::composition) asset_repository: Arc<dyn AssetRepository>,
    pub(in crate::app::composition) extension_repository: Arc<dyn ExtensionRepository>,
    pub(in crate::app::composition) extension_store_repository: Arc<dyn ExtensionStoreRepository>,
    pub(in crate::app::composition) avatar_repository: Arc<dyn AvatarRepository>,
    pub(in crate::app::composition) group_repository: Arc<dyn GroupRepository>,
    pub(in crate::app::composition) background_repository: Arc<dyn BackgroundRepository>,
    pub(in crate::app::composition) image_metadata_repository: Arc<dyn ImageMetadataRepository>,
    pub(in crate::app::composition) theme_repository: Arc<dyn ThemeRepository>,
    pub(in crate::app::composition) preset_repository: Arc<dyn PresetRepository>,
    pub(in crate::app::composition) quick_reply_repository: Arc<dyn QuickReplyRepository>,
    pub(in crate::app::composition) agent_profile_repository: Arc<dyn AgentProfileRepository>,
    pub(in crate::app::composition) agent_run_repository: Arc<dyn AgentRunRepository>,
    pub(in crate::app::composition) agent_session_repository: Arc<dyn AgentSessionRepository>,
    pub(in crate::app::composition) agent_workspace_lifecycle_repository:
        Arc<dyn AgentWorkspaceLifecycleRepository>,
    pub(in crate::app::composition) chat_state_repository: Arc<dyn ChatStateRepository>,
    pub(in crate::app::composition) llm_connection_repository: Arc<dyn LlmConnectionRepository>,
    pub(in crate::app::composition) user_endpoint_grant_repository: Arc<dyn GrantRepository>,
    pub(in crate::app::composition) import_source_grant_repository: Arc<dyn GrantRepository>,
    pub(in crate::app::composition) mcp_server_repository: Arc<dyn McpServerRepository>,
    pub(in crate::app::composition) workspace_repository: Arc<dyn WorkspaceRepository>,
    pub(in crate::app::composition) chat_completion_repository: Arc<dyn ChatCompletionRepository>,
    pub(in crate::app::composition) provider_metadata_repository:
        Arc<dyn ProviderMetadataRepository>,
    pub(in crate::app::composition) searxng_search_repository: Arc<dyn SearxngSearchRepository>,
    pub(in crate::app::composition) cors_proxy_repository: Arc<dyn CorsProxyRepository>,
    pub(in crate::app::composition) tokenizer_repository: Arc<dyn TokenizerRepository>,
    pub(in crate::app::composition) translate_repository: Arc<dyn TranslateRepository>,
    pub(in crate::app::composition) tts_repository: Arc<dyn TtsRepository>,
    pub(in crate::app::composition) world_info_repository: Arc<dyn WorldInfoRepository>,
    pub(in crate::app::composition) world_compiler_repository: Arc<dyn WorldCompilerRepository>,
    pub(in crate::app::composition) update_repository: Arc<dyn UpdateRepository>,
    pub(in crate::app::composition) vector_store: Arc<RedbVectorStore>,
    pub(in crate::app::composition) vector_repository: Arc<dyn VectorRepository>,
    pub(in crate::app::composition) worldinfo_vector_repository: Arc<dyn VectorRepository>,
    pub(in crate::app::composition) remote_embedding_repository: Arc<dyn RemoteEmbeddingRepository>,
    pub(in crate::app::composition) local_embedding_repository: Arc<dyn LocalEmbeddingRepository>,
}

#[cfg(test)]
pub(in crate::app::composition) async fn open_and_migrate_sqlite_library(
    data_directory: &DataDirectory,
) -> Result<Arc<SqliteLibrary>, DomainError> {
    open_and_migrate_sqlite_library_with_progress(data_directory, Arc::new(|_| {}), None).await
}

/// Opens the primary SQLite WAL library and, on first upgrade from a legacy flat
/// directory, creates a full backup first, stages legacy Persona conversion, runs
/// the verified single-transaction flat→SQLite migration, publishes staged avatars
/// with rollback protection, and strictly removes only verified migrated shadow files.
pub(in crate::app::composition) async fn open_and_migrate_sqlite_library_with_progress(
    data_directory: &DataDirectory,
    on_stage: Arc<dyn Fn(&str) + Send + Sync>,
    existing_library: Option<Arc<SqliteLibrary>>,
) -> Result<Arc<SqliteLibrary>, DomainError> {
    let data_root = data_directory.root().to_path_buf();

    tokio::task::spawn_blocking(move || -> Result<Arc<SqliteLibrary>, DomainError> {
        let report_stage = |stage: &str| on_stage(stage);
        let library = match existing_library {
            Some(library) => library,
            None => SqliteLibrary::open_with_progress(&data_root, &report_stage)?,
        };
        if let Some(report) = run_full_flat_migration_if_needed_with_progress(
            &library,
            tt_adapter_media::persona_cards::migrate_personas,
            &report_stage,
        )? {
            if !report.retained_legacy_cleanup_paths.is_empty() {
                tracing::warn!(
                    count = report.retained_legacy_cleanup_paths.len(),
                    paths = ?report.retained_legacy_cleanup_paths,
                    "Startup migration retained pre-fingerprint legacy flat file(s) on disk; inspect and remove manually once verified"
                );
            }
            tracing::info!(
                chats = report.core.counts.character_chats + report.core.counts.group_chats,
                messages = report.core.counts.chat_messages,
                worlds = report.userdata.world_infos,
                characters = report.userdata.characters,
                backup_dir = report.backup_dir.as_deref().unwrap_or(""),
                "Completed lossless flat-to-SQLite primary storage migration"
            );
        }
        Ok(library)
    })
    .await
    .map_err(|error| DomainError::InternalError(format!("SQLite startup task failed: {error}")))?
}

pub(in crate::app::composition) fn settings_repository(
    sqlite_library: Arc<SqliteLibrary>,
    environment: &HostEnvironment,
    data_directory: &DataDirectory,
    _initial_loaded_settings: Option<&TauriTavernSettings>,
) -> Arc<SqliteSettingsRepository> {
    let bundled_resources = environment.bundled_resources.clone();
    let repository = SqliteSettingsRepository::with_default_loader(
        sqlite_library,
        data_directory.default_user().to_path_buf(),
        Arc::new(move || {
            read_resource_document(bundled_resources.as_ref(), "default/content/settings.json")
        }),
        initial_tauritavern_settings(),
        environment.page_generation.clone(),
        crate::platform::ipc::COMMIT_FRAME_BYTES,
    );
    Arc::new(repository)
}

/// Brings SQLite settings sections to the current materialized form before reading.
pub(in crate::app::composition) async fn prepare_user_data(
    settings_repository: &SqliteSettingsRepository,
) -> Result<(), DomainError> {
    settings_repository.cleanup_orphaned_commit_staging().await;
    let _ = settings_repository.load_shared_user_settings().await?;
    Ok(())
}

pub(in crate::app::composition) fn avatar_repository(
    data_directory: &DataDirectory,
) -> Arc<FileAvatarRepository> {
    Arc::new(FileAvatarRepository::new(
        data_directory.default_user().join("User Avatars"),
    ))
}

pub(in crate::app::composition) async fn extension_repository(
    environment: &HostEnvironment,
    data_directory: &DataDirectory,
) -> Arc<FileExtensionRepository> {
    let repository = Arc::new(FileExtensionRepository::new(
        data_directory.default_user().join("extensions"),
        data_directory.global_extensions().to_path_buf(),
        data_directory.extension_sources().to_path_buf(),
        environment.http_client_pool.clone(),
    ));
    repository.cleanup_orphaned_staging().await;
    repository
}

pub(super) async fn build(
    environment: &HostEnvironment,
    app_root: &Path,
    data_directory: &DataDirectory,
    tauritavern_settings: &TauriTavernSettings,
    existing_library: Option<Arc<SqliteLibrary>>,
) -> Result<AppRepositories, DomainError> {
    let chat_backup_settings: ChatBackupSettings = tauritavern_settings.chat_backups;
    let http_client_pool = environment.http_client_pool.clone();
    let page_generation = environment.page_generation.clone();
    let data_root = data_directory.root().to_path_buf();
    let default_user_dir = data_directory.default_user().to_path_buf();

    let sqlite_library = open_and_migrate_sqlite_library_with_progress(
        data_directory,
        environment.startup_status.clone(),
        existing_library,
    )
    .await?;

    let sqlite_chat_repository = Arc::new(SqliteChatRepository::new(
        Arc::clone(&sqlite_library),
        chat_backup_settings,
        page_generation.clone(),
        crate::platform::ipc::COMMIT_FRAME_BYTES,
    ));
    sqlite_chat_repository
        .cleanup_orphaned_chat_commit_staging()
        .await;
    let sqlite_character_repository = Arc::new(SqliteCharacterRepository::new(
        Arc::clone(&sqlite_library),
        data_directory.characters().to_path_buf(),
        default_user_dir.join("user").join("images"),
        data_directory.default_avatar().to_path_buf(),
        Arc::new(MediaAvatarImageProcessor),
    ));
    let migrated_characters = sqlite_character_repository
        .migrate_legacy_disk_characters()
        .await?;
    if migrated_characters > 0 {
        tracing::info!(
            migrated_characters,
            "Migrated legacy disk character PNG metadata into SQLite v9 sole truth"
        );
    }
    let character_repository: Arc<dyn CharacterRepository> = sqlite_character_repository;
    let chat_repository: Arc<dyn ChatRepository> = sqlite_chat_repository.clone();
    let chat_commit_repository: Arc<dyn ChatCommitRepository> = sqlite_chat_repository.clone();
    let chat_backup_runtime: Arc<dyn ChatBackupRuntime> = sqlite_chat_repository.clone();
    let group_chat_repository: Arc<dyn GroupChatRepository> = sqlite_chat_repository;

    let avatar_repository: Arc<dyn AvatarRepository> = avatar_repository(data_directory);

    let settings_repository = settings_repository(
        Arc::clone(&sqlite_library),
        environment,
        data_directory,
        Some(tauritavern_settings),
    );
    prepare_user_data(&settings_repository).await?;

    let prompt_cache_repository: Arc<dyn PromptCacheRepository> = Arc::new(
        SqlitePromptCacheRepository::new(Arc::clone(&sqlite_library)),
    );

    let secret_repository: Arc<dyn SecretRepository> =
        Arc::new(SqliteSecretRepository::new(Arc::clone(&sqlite_library)));
    let skill_repository: Arc<dyn SkillRepository> = Arc::new(FileSkillRepository::new(
        data_root.join("_tauritavern").join("skills"),
        materialize_builtin_skills(environment.bundled_resources.as_ref(), &data_root).await?,
    ));
    let sprite_repository: Arc<dyn SpriteRepository> = Arc::new(FileSpriteRepository::new(
        data_directory.characters().to_path_buf(),
    ));

    let content_repository: Arc<dyn ContentRepository> = Arc::new(
        FileContentRepository::new(
            environment.bundled_resources.clone(),
            data_root.clone(),
            default_user_dir.clone(),
        )
        .with_sqlite_presets(Arc::clone(&sqlite_library)),
    );

    let asset_repository: Arc<dyn AssetRepository> = Arc::new(FileAssetRepository::new(
        default_user_dir.clone(),
        default_user_dir.join("assets"),
        default_user_dir.join("characters"),
    ));

    let extension_repository: Arc<dyn ExtensionRepository> =
        extension_repository(environment, data_directory).await;

    let extension_store_repository = Arc::new(SqliteExtensionStoreRepository::new(
        Arc::clone(&sqlite_library),
        data_root.join("_tauritavern").join("extension-store"),
        data_root
            .join("_tauritavern")
            .join(".staging")
            .join("extension-store"),
        page_generation.clone(),
        crate::platform::ipc::COMMIT_FRAME_BYTES,
    ));
    extension_store_repository
        .cleanup_orphaned_commit_staging()
        .await;

    let group_repository: Arc<dyn GroupRepository> =
        Arc::new(SqliteGroupRepository::new(Arc::clone(&sqlite_library)));

    let background_repository: Arc<dyn BackgroundRepository> = Arc::new(
        FileBackgroundRepository::new(data_directory.default_user().join("backgrounds")),
    );
    let image_metadata_repository: Arc<dyn ImageMetadataRepository> =
        Arc::new(FileImageMetadataRepository::new(
            default_user_dir.clone(),
            data_directory.default_user().join("backgrounds"),
        ));

    let theme_repository: Arc<dyn ThemeRepository> =
        Arc::new(SqliteThemeRepository::new(Arc::clone(&sqlite_library)));

    let default_preset_resources = environment.bundled_resources.clone();
    let sqlite_preset_repository = Arc::new(SqlitePresetRepository::with_defaults(
        Arc::clone(&sqlite_library),
        content_repository.clone(),
        Arc::new(move |rel_path: &str| {
            read_resource_document(default_preset_resources.as_ref(), rel_path)
        }),
    ));
    let migrated_presets = sqlite_preset_repository
        .migrate_legacy_preset_files(&default_user_dir)
        .await?;
    if migrated_presets > 0 {
        tracing::info!(
            migrated_presets,
            "Migrated legacy flat preset files into SQLite v8 presets table"
        );
    }
    let migrated_moving_ui = settings_repository.migrate_legacy_moving_ui_files().await?;
    if migrated_moving_ui > 0 {
        tracing::info!(
            migrated_moving_ui,
            "Migrated legacy flat movingUI preset files into SQLite v9 moving_ui_presets table"
        );
    }
    let preset_repository: Arc<dyn PresetRepository> = sqlite_preset_repository;
    let quick_reply_repository: Arc<dyn QuickReplyRepository> =
        Arc::new(SqliteQuickReplyRepository::new(Arc::clone(&sqlite_library)));

    let agent_profile_repository: Arc<dyn AgentProfileRepository> = Arc::new(
        SqliteAgentProfileRepository::new(Arc::clone(&sqlite_library)),
    );

    let llm_connection_repository: Arc<dyn LlmConnectionRepository> = Arc::new(
        SqliteLlmConnectionRepository::new(Arc::clone(&sqlite_library)),
    );
    let user_endpoint_grant_repository: Arc<dyn GrantRepository> = Arc::new(
        FileGrantRepository::new(app_root.join("security").join("user-endpoint-grants.json")),
    );
    let import_source_grant_repository: Arc<dyn GrantRepository> = Arc::new(
        FileGrantRepository::new(app_root.join("security").join("import-source-grants.json")),
    );
    let mcp_server_repository: Arc<dyn McpServerRepository> =
        Arc::new(SqliteMcpServerRepository::new(Arc::clone(&sqlite_library)));

    let agent_workspaces = data_directory.agent_workspaces().to_path_buf();
    let strip_workspaces = agent_workspaces.clone();
    let strip_library = Arc::clone(&sqlite_library);
    if let Err(error) = tokio::task::spawn_blocking(move || {
        if let Err(error) = SqliteAgentRepository::migrate_prompt_snapshots(&strip_workspaces) {
            tracing::warn!(%error, "Agent disk prompt snapshots were not migrated");
        }
        if let Err(error) = SqliteAgentRepository::strip_sqlite_run_prompt_snapshots(&strip_library)
        {
            tracing::warn!(%error, "SQLite agent_runs prompt snapshots were not migrated");
        }
    })
    .await
    {
        tracing::warn!(%error, "Agent prompt snapshot migration task failed");
    }

    let sqlite_agent_repository = Arc::new(SqliteAgentRepository::new(
        Arc::clone(&sqlite_library),
        agent_workspaces,
    ));
    let agent_run_repository: Arc<dyn AgentRunRepository> = sqlite_agent_repository.clone();
    let agent_session_repository: Arc<dyn AgentSessionRepository> = sqlite_agent_repository.clone();
    let workspace_repository: Arc<dyn WorkspaceRepository> = sqlite_agent_repository.clone();
    let chat_state_repository: Arc<dyn ChatStateRepository> = sqlite_agent_repository.clone();
    let agent_workspace_lifecycle_repository: Arc<dyn AgentWorkspaceLifecycleRepository> =
        sqlite_agent_repository;

    let chat_completion_repository: Arc<dyn ChatCompletionRepository> =
        Arc::new(LoggingChatCompletionRepository::new(
            Arc::new(HttpChatCompletionRepository::new(http_client_pool.clone())),
            environment.llm_api_log_store.clone(),
        ));
    let provider_metadata_repository: Arc<dyn ProviderMetadataRepository> = Arc::new(
        HttpProviderMetadataRepository::new(http_client_pool.clone()),
    );
    let searxng_search_repository: Arc<dyn SearxngSearchRepository> =
        Arc::new(HttpSearxngSearchRepository::new(http_client_pool.clone()));
    let cors_proxy_repository: Arc<dyn CorsProxyRepository> =
        Arc::new(HttpCorsProxyRepository::new(http_client_pool.clone()));

    let tokenizer_cache_dir = data_root.join("_cache").join("tokenizers");
    let tokenizer_repository: Arc<dyn TokenizerRepository> = Arc::new(
        MiktikTokenizerRepository::new(tokenizer_cache_dir, http_client_pool.clone()),
    );

    let translate_repository: Arc<dyn TranslateRepository> =
        Arc::new(HttpTranslateRepository::new(http_client_pool.clone()));
    let tts_repository: Arc<dyn TtsRepository> =
        Arc::new(HttpTtsRepository::new(http_client_pool.clone()));

    let world_info_repository = Arc::new(SqliteWorldInfoRepository::new(
        Arc::clone(&sqlite_library),
        page_generation,
        crate::platform::ipc::COMMIT_FRAME_BYTES,
    ));
    world_info_repository
        .cleanup_orphaned_commit_staging()
        .await;
    let world_compiler_repository: Arc<dyn WorldCompilerRepository> = Arc::new(
        SqliteWorldCompilerRepository::new(Arc::clone(&sqlite_library)),
    );

    let update_repository: Arc<dyn UpdateRepository> =
        Arc::new(GitHubUpdateRepository::new(http_client_pool.clone()));

    let vector_root = default_user_dir.join("vectors");
    #[cfg(desktop)]
    const REDB_CACHE_BYTES: usize = 32 * 1024 * 1024;
    #[cfg(mobile)]
    const REDB_CACHE_BYTES: usize = 16 * 1024 * 1024;
    let vector_store = Arc::new(RedbVectorStore::with_cache_size(
        vector_root.join("vectors-v2.redb"),
        REDB_CACHE_BYTES,
    ));
    for (legacy_file, namespace) in [
        ("tauritavern-v1.redb", "st_vectors"),
        ("worldinfo-v1.redb", "worldinfo"),
    ] {
        let legacy_path = vector_root.join(legacy_file);
        match vector_store
            .migrate_legacy_redb_file(&legacy_path, namespace)
            .await
        {
            Ok(0) => {}
            Ok(migrated) => tracing::info!(
                legacy_file,
                namespace,
                migrated,
                "Migrated legacy redb vectors into unified vectors-v2.redb"
            ),
            Err(error) => tracing::warn!(
                legacy_file,
                namespace,
                "Failed to migrate legacy redb vectors: {error}"
            ),
        }
    }
    let vector_repository: Arc<dyn VectorRepository> =
        Arc::new(vector_store.namespaced("st_vectors"));
    let worldinfo_vector_repository: Arc<dyn VectorRepository> =
        Arc::new(vector_store.namespaced("worldinfo"));
    let remote_embedding_repository: Arc<dyn RemoteEmbeddingRepository> = Arc::new(
        HttpEmbeddingRepository::new(http_client_pool.clone()).with_vertex_ai_token_provider(
            Arc::new(HttpVertexAiAccessTokenProvider::new(
                http_client_pool.clone(),
            )),
        ),
    );
    #[cfg(desktop)]
    const LOCAL_EMBEDDING_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(300);
    #[cfg(mobile)]
    const LOCAL_EMBEDDING_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
    let local_embedding_repository: Arc<dyn LocalEmbeddingRepository> =
        Arc::new(CandleLocalEmbeddingRepository::with_idle_unload(
            data_root.join("_cache").join("embedding-models"),
            http_client_pool,
            environment.local_model_download_events.clone(),
            LOCAL_EMBEDDING_IDLE_TTL,
        ));

    Ok(AppRepositories {
        sqlite_library,
        character_repository,
        chat_repository,
        group_chat_repository,
        chat_commit_repository,
        chat_backup_runtime,
        settings_repository,
        prompt_cache_repository,
        secret_repository,
        skill_repository,
        sprite_repository,
        content_repository,
        asset_repository,
        extension_repository,
        extension_store_repository,
        avatar_repository,
        group_repository,
        background_repository,
        image_metadata_repository,
        theme_repository,
        preset_repository,
        quick_reply_repository,
        agent_profile_repository,
        agent_run_repository,
        agent_session_repository,
        agent_workspace_lifecycle_repository,
        chat_state_repository,
        llm_connection_repository,
        user_endpoint_grant_repository,
        import_source_grant_repository,
        mcp_server_repository,
        workspace_repository,
        chat_completion_repository,
        provider_metadata_repository,
        searxng_search_repository,
        cors_proxy_repository,
        tokenizer_repository,
        translate_repository,
        tts_repository,
        world_info_repository,
        world_compiler_repository,
        update_repository,
        vector_store,
        vector_repository,
        worldinfo_vector_repository,
        remote_embedding_repository,
        local_embedding_repository,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tt_adapter_storage_core::sqlite::map_sqlite_error;
    use tt_adapter_storage_core::sqlite::migration::{
        META_FLAT_MIGRATION_PENDING_CLEANUP, META_FLAT_MIGRATION_STATE,
        MIGRATION_STATE_CLEANUP_PENDING, MIGRATION_STATE_COMPLETED, is_flat_migration_completed,
    };

    fn minimal_1x1_png() -> Vec<u8> {
        let mut png_bytes = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
        image::ImageEncoder::write_image(
            encoder,
            &[12u8, 34, 56, 255],
            1,
            1,
            image::ExtendedColorType::Rgba8,
        )
        .expect("encode 1x1 png");
        png_bytes
    }

    #[tokio::test]
    async fn startup_migration_preserves_persona_and_settings_on_bad_world_info_and_recovers_on_retry()
     {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = DataDirectory::new(temp.path().to_path_buf());
        let user_root = data_dir.default_user();
        fs::create_dir_all(user_root.join("User Avatars")).unwrap();
        fs::create_dir_all(user_root.join("worlds")).unwrap();
        fs::create_dir_all(user_root.join("chats/Alice")).unwrap();

        let original_avatar = minimal_1x1_png();
        let avatar_path = user_root.join("User Avatars/me.png");
        fs::write(&avatar_path, &original_avatar).unwrap();

        let original_settings = serde_json::json!({
            "username": "Captain",
            "power_user": {
                "personas": { "me.png": "Captain" },
                "persona_descriptions": { "me.png": { "description": "Starfleet" } }
            }
        })
        .to_string();
        let settings_path = user_root.join("settings.json");
        fs::write(&settings_path, &original_settings).unwrap();

        let chat_path = user_root.join("chats/Alice/c1.jsonl");
        fs::write(
            &chat_path,
            "{\"chat_metadata\":{\"integrity\":\"integ-1\"}}\n{\"name\":\"Alice\",\"mes\":\"Hi\"}\n",
        )
        .unwrap();

        // Corrupt world info (missing required `entries`) must fail the transaction.
        let world_path = user_root.join("worlds/Broken.json");
        fs::write(&world_path, r#"{"name":"Broken"}"#).unwrap();

        // Unrelated non-migrated file must never be deleted by targeted cleanup.
        let untouched_path = user_root.join("worlds/Unrelated.TXT");
        fs::write(&untouched_path, b"keep-me-exact").unwrap();

        // 1. First real startup attempt must fail fast and preserve original bytes.
        let err = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect_err("bad world info must fail startup migration");
        assert!(matches!(err, DomainError::InvalidData(_)));

        assert_eq!(
            fs::read(&avatar_path).unwrap(),
            original_avatar,
            "live User Avatars/me.png must remain byte-for-byte unchanged on rollback"
        );
        assert_eq!(
            fs::read_to_string(&settings_path).unwrap(),
            original_settings,
            "live settings.json must remain byte-for-byte unchanged on rollback"
        );

        // Verify the automatic pre-migration backup captured the original User Avatars and settings.
        let backups: Vec<_> = fs::read_dir(data_dir.root().join("_tauritavern"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("legacy-flat-backup-")
            })
            .collect();
        assert_eq!(backups.len(), 1, "expected one pre-migration backup");
        let backup_root = backups[0].path();
        assert_eq!(
            fs::read(backup_root.join("default-user/User Avatars/me.png")).unwrap(),
            original_avatar
        );
        assert_eq!(
            fs::read_to_string(backup_root.join("default-user/settings.json")).unwrap(),
            original_settings
        );

        // 2. Fix the broken world info and retry real startup entry.
        fs::write(
            &world_path,
            r#"{"name":"Fixed","entries":{"0":{"uid":0,"comment":"OK","key":["ok"],"content":"valid"}}}"#,
        )
        .unwrap();

        let library = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect("retry startup migration after fixing bad world info");
        assert!(is_flat_migration_completed(&library).unwrap());

        // Persona was embedded into User Avatars/me.png and stripped from SQLite settings.
        let personas = tt_adapter_media::persona_cards::read_personas(user_root).unwrap();
        assert_eq!(
            personas.get("me.png").and_then(|p| p.name.as_deref()),
            Some("Captain")
        );
        let core_settings: String = library
            .with_read(|conn| {
                conn.query_row(
                    "SELECT raw_json FROM settings_sections WHERE section = 'core'",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("read core settings", e))
            })
            .unwrap();
        assert!(!core_settings.contains("\"personas\""));

        // Migrated files were cleaned up strictly; unrelated file stayed byte-for-byte intact.
        assert!(!settings_path.exists());
        assert!(!chat_path.exists());
        assert!(!world_path.exists());
        assert_eq!(fs::read(&untouched_path).unwrap(), b"keep-me-exact");
    }

    #[tokio::test]
    async fn startup_migration_fails_fast_on_unreadable_or_invalid_structured_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = DataDirectory::new(temp.path().to_path_buf());
        let user_root = data_dir.default_user();
        fs::create_dir_all(user_root).unwrap();

        // Replace structured directory `chats` with a regular file so directory enumeration fails.
        let chats_path = user_root.join("chats");
        fs::write(&chats_path, b"not-a-directory").unwrap();

        let err = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect_err("non-directory structured path must fail fast instead of looking empty");
        assert!(matches!(err, DomainError::InvalidData(_)));

        let reopened = SqliteLibrary::open(data_dir.root()).unwrap();
        assert!(!is_flat_migration_completed(&reopened).unwrap());
        drop(reopened);

        // Fix into a valid directory with a chat and retry cleanly.
        fs::remove_file(&chats_path).unwrap();
        fs::create_dir_all(chats_path.join("Alice")).unwrap();
        fs::write(
            chats_path.join("Alice/c1.jsonl"),
            "{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"ok\"}\n",
        )
        .unwrap();

        let library = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect("retry after fixing structured directory");
        assert!(is_flat_migration_completed(&library).unwrap());
        assert!(!chats_path.join("Alice/c1.jsonl").exists());
    }

    #[tokio::test]
    async fn startup_migration_resumes_interrupted_cleanup_strictly_without_losing_data() {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_dir = DataDirectory::new(temp.path().to_path_buf());
        let user_root = data_dir.default_user();
        fs::create_dir_all(user_root.join("worlds")).unwrap();
        fs::create_dir_all(user_root.join("chats/Alice")).unwrap();

        let lore_path = user_root.join("worlds/Lore.json");
        fs::write(
            &lore_path,
            r#"{"entries":{"0":{"uid":0,"comment":"C","key":["k"],"content":"v"}}}"#,
        )
        .unwrap();
        let chat_path = user_root.join("chats/Alice/c1.jsonl");
        fs::write(
            &chat_path,
            "{\"chat_metadata\":{\"integrity\":\"id-1\"}}\n{\"name\":\"Alice\",\"mes\":\"kept\"}\n",
        )
        .unwrap();

        // Block deletion of `worlds/Lore.json` deterministically during cleanup while still
        // allowing backup and SQLite migration reads (`FILE_SHARE_READ = 1`, no `FILE_SHARE_DELETE`).
        #[cfg(windows)]
        let blocker = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&lore_path)
                .expect("block deletion of Lore.json on Windows")
        };
        #[cfg(not(windows))]
        let _blocker_dir = {
            use std::os::unix::fs::PermissionsExt;
            let worlds_dir = user_root.join("worlds");
            fs::set_permissions(&worlds_dir, fs::Permissions::from_mode(0o555)).unwrap();
            worlds_dir
        };

        // First run fails during cleanup, leaves state at `cleanup_pending`, and retains DB data.
        let err = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect_err("blocked file cleanup must fail fast");
        assert!(matches!(err, DomainError::InternalError(_)));
        assert!(lore_path.is_file());

        let mid = SqliteLibrary::open(data_dir.root()).unwrap();
        assert_eq!(
            mid.get_meta(META_FLAT_MIGRATION_STATE).unwrap().as_deref(),
            Some(MIGRATION_STATE_CLEANUP_PENDING)
        );
        assert!(
            mid.get_meta(META_FLAT_MIGRATION_PENDING_CLEANUP)
                .unwrap()
                .is_some()
        );
        drop(mid);

        // Release blocker and retry real startup entry.
        #[cfg(windows)]
        drop(blocker);
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&_blocker_dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let library = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect("retry startup resumes cleanup and completes");
        assert_eq!(
            library
                .get_meta(META_FLAT_MIGRATION_STATE)
                .unwrap()
                .as_deref(),
            Some(MIGRATION_STATE_COMPLETED)
        );
        assert!(
            library
                .get_meta(META_FLAT_MIGRATION_PENDING_CLEANUP)
                .unwrap()
                .is_none()
        );
        assert!(!lore_path.exists());
        assert!(!chat_path.exists());

        let (chat_count, world_count): (i64, i64) = library
            .with_read(|conn| {
                let c = conn
                    .query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count chats", e))?;
                let w = conn
                    .query_row("SELECT COUNT(*) FROM world_books", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count worlds", e))?;
                Ok((c, w))
            })
            .unwrap();
        assert_eq!((chat_count, world_count), (1, 1));
    }

    #[tokio::test]
    async fn startup_profile_then_migration_succeeds_for_legacy_flat_root_without_native_settings()
    {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = DataDirectory::new(temp.path().to_path_buf());
        let user_dir = data_dir.default_user();
        let worlds_dir = user_dir.join("worlds");
        let chats_dir = user_dir.join("chats").join("Alice");
        fs::create_dir_all(&worlds_dir).unwrap();
        fs::create_dir_all(&chats_dir).unwrap();

        // Legacy SillyTavern layout: settings.json + chat + worldbook, NO tauritavern-settings.json.
        fs::write(user_dir.join("settings.json"), r#"{"theme":"legacy"}"#).unwrap();
        fs::write(
            chats_dir.join("first.jsonl"),
            "{\"user_name\":\"User\",\"character_name\":\"Alice\"}\n{\"name\":\"Alice\",\"is_user\":false,\"mes\":\"Hello\"}\n",
        )
        .unwrap();
        fs::write(worlds_dir.join("Broken.json"), "{invalid json").unwrap();

        // 1. Real startup step 1: StartupProfile::load must NOT pre-seed library.db before migration.
        let _profile =
            crate::app::StartupProfile::load(data_dir.root()).expect("load startup profile");
        assert!(
            !data_dir.root().join("_tauritavern/library.db").exists(),
            "StartupProfile::load must not create library.db while legacy flat data awaits migration"
        );

        // 2. Migration fails fast on bad worldbook and rolls back library.db.
        let err = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect_err("bad worldbook must fail migration");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // 3. Retry full startup (StartupProfile::load again with empty rolled-back library.db present)
        // after fixing the corrupt worldbook must still not pre-seed native_settings and must succeed.
        fs::write(worlds_dir.join("Broken.json"), r#"{"entries":{}}"#).unwrap();
        let _profile2 =
            crate::app::StartupProfile::load(data_dir.root()).expect("reload startup profile");
        let library = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect("retry startup migration succeeds");

        let (chat_count, world_count, native_count): (i64, i64, i64) = library
            .with_read(|conn| {
                let c = conn
                    .query_row("SELECT COUNT(*) FROM chats", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count chats", e))?;
                let w = conn
                    .query_row("SELECT COUNT(*) FROM world_books", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count worlds", e))?;
                let n = conn
                    .query_row("SELECT COUNT(*) FROM native_settings", [], |r| r.get(0))
                    .map_err(|e| map_sqlite_error("count native_settings", e))?;
                Ok((c, w, n))
            })
            .unwrap();
        assert_eq!((chat_count, world_count, native_count), (1, 1, 0));
    }

    #[tokio::test]
    async fn startup_migration_retains_modified_file_on_cleanup_retry_and_reports_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = DataDirectory::new(temp.path().to_path_buf());
        let user_dir = data_dir.default_user();
        let worlds_dir = user_dir.join("worlds");
        let chats_dir = user_dir.join("chats").join("Alice");
        fs::create_dir_all(&worlds_dir).unwrap();
        fs::create_dir_all(&chats_dir).unwrap();

        let lore_path = worlds_dir.join("Lore.json");
        let chat_path = chats_dir.join("c1.jsonl");
        fs::write(
            &lore_path,
            r#"{"entries":{"0":{"uid":0,"comment":"orig"}}}"#,
        )
        .unwrap();
        fs::write(
            &chat_path,
            "{\"chat_metadata\":{\"integrity\":\"i1\"}}\n{\"name\":\"Alice\",\"mes\":\"hello\"}\n",
        )
        .unwrap();

        // Interrupt cleanup on `Lore.json` so state stops at `cleanup_pending`.
        #[cfg(windows)]
        let blocker = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ only, blocks deletion
                .open(&lore_path)
                .unwrap()
        };
        #[cfg(not(windows))]
        let _blocker_dir = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&worlds_dir, fs::Permissions::from_mode(0o555)).unwrap();
            worlds_dir.clone()
        };

        let first_err = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect_err("locked Lore.json must interrupt cleanup at cleanup_pending");
        assert!(matches!(first_err, DomainError::InternalError(_)));

        // Release blocker and simulate external replacement of `Lore.json` with NEW content.
        #[cfg(windows)]
        drop(blocker);
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&_blocker_dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let replacement_content = r#"{"entries":{"99":{"uid":99,"comment":"brand-new-edit"}}}"#;
        fs::write(&lore_path, replacement_content).unwrap();

        // Retry real startup: MUST refuse to delete modified `Lore.json`, preserve new bytes,
        // report conflict error, and keep state at `cleanup_pending`.
        let conflict_err = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect_err("modified migrated file must report conflict instead of deleting");
        assert!(matches!(conflict_err, DomainError::InvalidData(_)));
        assert!(
            conflict_err.to_string().contains("Lore.json"),
            "conflict error must name the retained file: {conflict_err}"
        );
        assert_eq!(fs::read_to_string(&lore_path).unwrap(), replacement_content);
        assert!(
            !chat_path.exists(),
            "unmodified chat file should still clean up"
        );

        let mid = SqliteLibrary::open(data_dir.root()).unwrap();
        assert_eq!(
            mid.get_meta(META_FLAT_MIGRATION_STATE).unwrap().as_deref(),
            Some(MIGRATION_STATE_CLEANUP_PENDING)
        );
        drop(mid);

        // Once operator removes the conflicting flat file, restart completes cleanly.
        fs::remove_file(&lore_path).unwrap();
        let completed = open_and_migrate_sqlite_library(&data_dir)
            .await
            .expect("restart completes cleanly after conflict resolved");
        assert_eq!(
            completed
                .get_meta(META_FLAT_MIGRATION_STATE)
                .unwrap()
                .as_deref(),
            Some(MIGRATION_STATE_COMPLETED)
        );
    }
}
