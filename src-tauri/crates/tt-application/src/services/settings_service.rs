use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::{Persona, Personas, insert_personas, take_personas};
use tt_ports::repositories::avatar_repository::AvatarRepository;

use crate::dto::settings_dto::{
    CommitSettingsSectionsRequestDto, CommitSettingsSectionsResultDto, SettingsJsonDto,
    SettingsSnapshotDto, SillyTavernSettingsResponseDto, TauriTavernSettingsDto,
    UpdateAgentSettingsDto, UpdateAppUpdateSettingsDto, UpdateChatBackupSettingsDto,
    UpdateTauriTavernSettingsDto, UpdateWorldCompilerSettingsDto, UserSettingsRevisionDto,
    UserSettingsSaveResultDto,
};
use crate::errors::ApplicationError;
use crate::services::context_compiler_service::{
    WorldInfoCompilerMode, load_world_info_settings_from_doc,
};
use crate::services::generation_runtime::GenerationRuntime;
use tt_contracts::byte_commit::CommitBegin;
use tt_domain::models::settings::{
    AgentRunRetentionSettings, AgentSettings, AppUpdateSettings, ChatBackupSettings,
    DevLoggingSettings, MAX_WORLD_COMPILER_AGENT_MAX_STEPS, MAX_WORLD_COMPILER_AGENT_TIMEOUT_MS,
    MAX_WORLD_COMPILER_VECTOR_MIN_SCORE, MAX_WORLD_COMPILER_VECTOR_TOP_K,
    MIN_WORLD_COMPILER_AGENT_MAX_STEPS, MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS,
    MIN_WORLD_COMPILER_AGENT_TIMEOUT_MS, MIN_WORLD_COMPILER_VECTOR_MIN_SCORE,
    MIN_WORLD_COMPILER_VECTOR_TOP_K, RequestProxySettings, WorldCompilerSettings,
};
use tt_ports::repositories::settings_repository::{
    SettingsAggregateSignature, SettingsRepository, StoredUserSettings,
};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;
pub use tt_ports::settings::{ChatBackupRuntime, ChatBackupStorageStats, HttpClientPoolRuntime};

const DEFAULT_SETTINGS_AGGREGATE_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct SettingsAggregateCacheEntry {
    signature: SettingsAggregateSignature,
    response: SettingsJsonDto,
    expires_at: Instant,
}

#[derive(Default)]
struct SettingsAggregateCacheState {
    entry: Option<SettingsAggregateCacheEntry>,
    generation: u64,
    expiry_task: Option<AbortHandle>,
}

impl SettingsAggregateCacheState {
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entry = None;
        if let Some(handle) = self.expiry_task.take() {
            handle.abort();
        }
    }
}

impl Drop for SettingsAggregateCacheState {
    fn drop(&mut self) {
        if let Some(handle) = self.expiry_task.take() {
            handle.abort();
        }
    }
}

pub struct SettingsService {
    avatars: Arc<dyn AvatarRepository>,
    settings_repository: Arc<dyn SettingsRepository>,
    request_proxy_runtime: Arc<dyn HttpClientPoolRuntime>,
    chat_backup_runtime: Arc<dyn ChatBackupRuntime>,
    generation_runtime: Arc<GenerationRuntime>,
    sillytavern_settings_cache: Arc<Mutex<SettingsAggregateCacheState>>,
    sillytavern_settings_cache_ttl: Duration,
    user_settings_save_lock: Mutex<()>,
    /// Held from load to save, so one write cannot restore a field another write just changed.
    tauritavern_settings_write_lock: Mutex<()>,
}

impl SettingsService {
    pub fn new(
        avatars: Arc<dyn AvatarRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
        request_proxy_runtime: Arc<dyn HttpClientPoolRuntime>,
        chat_backup_runtime: Arc<dyn ChatBackupRuntime>,
        generation_runtime: Arc<GenerationRuntime>,
    ) -> Self {
        Self::with_settings_cache_ttl(
            avatars,
            settings_repository,
            request_proxy_runtime,
            chat_backup_runtime,
            generation_runtime,
            DEFAULT_SETTINGS_AGGREGATE_CACHE_TTL,
        )
    }

    fn with_settings_cache_ttl(
        avatars: Arc<dyn AvatarRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
        request_proxy_runtime: Arc<dyn HttpClientPoolRuntime>,
        chat_backup_runtime: Arc<dyn ChatBackupRuntime>,
        generation_runtime: Arc<GenerationRuntime>,
        sillytavern_settings_cache_ttl: Duration,
    ) -> Self {
        Self {
            avatars,
            settings_repository,
            request_proxy_runtime,
            chat_backup_runtime,
            generation_runtime,
            sillytavern_settings_cache: Arc::new(
                Mutex::new(SettingsAggregateCacheState::default()),
            ),
            sillytavern_settings_cache_ttl,
            user_settings_save_lock: Mutex::new(()),
            tauritavern_settings_write_lock: Mutex::new(()),
        }
    }

    async fn clear_sillytavern_settings_cache(&self) {
        self.sillytavern_settings_cache.lock().await.clear();
    }

    pub async fn reload(&self) -> Result<(), tt_domain::errors::DomainError> {
        let _guard = self.user_settings_save_lock.lock().await;
        self.clear_sillytavern_settings_cache().await;
        self.settings_repository.load_shared_user_settings().await?;
        let settings = self.settings_repository.load_tauritavern_settings().await?;
        self.generation_runtime
            .set_notifications_enabled(settings.generation_notifications_enabled);
        self.chat_backup_runtime
            .set_chat_backup_settings(settings.chat_backups)
            .await?;
        self.schedule_chat_backup_reconciliation();
        Ok(())
    }

    pub fn schedule_chat_backup_reconciliation(&self) {
        const RETRY_DELAY: Duration = Duration::from_secs(1);

        let runtime = Arc::clone(&self.chat_backup_runtime);
        tokio::spawn(async move {
            if let Err(first_error) = runtime.reconcile_chat_backups().await {
                tracing::warn!(
                    "Chat backup maintenance failed; retrying once: {}",
                    first_error
                );
                tokio::time::sleep(RETRY_DELAY).await;
                if let Err(error) = runtime.reconcile_chat_backups().await {
                    tracing::error!(
                        target: tt_contracts::observability::USER_VISIBLE_ERROR,
                        "Chat backup maintenance failed: {}",
                        error
                    );
                }
            }
        });
    }

    async fn resolve_legacy_world_compiler_mode(
        &self,
        world_compiler: &WorldCompilerSettings,
    ) -> Option<&'static str> {
        if world_compiler
            .mode
            .as_deref()
            .map(str::trim)
            .is_some_and(|mode| !mode.is_empty())
        {
            return None;
        }

        self.settings_repository
            .load_shared_user_settings()
            .await
            .ok()
            .and_then(|stored| load_world_info_settings_from_doc(&stored.settings).compiler_mode)
            .map(|mode| match mode {
                WorldInfoCompilerMode::Legacy => "legacy",
                WorldInfoCompilerMode::CompilerLocal => "compiler_local",
                WorldInfoCompilerMode::CompilerLlm => "compiler_llm",
            })
    }

    pub fn settings_repository(&self) -> &Arc<dyn SettingsRepository> {
        &self.settings_repository
    }

    pub async fn load_effective_world_compiler_settings(
        &self,
    ) -> Result<WorldCompilerSettings, ApplicationError> {
        let mut settings = self.settings_repository.load_tauritavern_settings().await?;
        if settings
            .world_compiler
            .mode
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
            && let Some(legacy_mode) = self
                .resolve_legacy_world_compiler_mode(&settings.world_compiler)
                .await
        {
            settings.world_compiler.mode = Some(legacy_mode.to_string());
        }
        Ok(settings.world_compiler)
    }

    pub async fn get_tauritavern_settings(
        &self,
    ) -> Result<TauriTavernSettingsDto, ApplicationError> {
        tracing::debug!("Getting TauriTavern settings");

        let settings = self.settings_repository.load_tauritavern_settings().await?;
        let legacy_world_compiler_mode = self
            .resolve_legacy_world_compiler_mode(&settings.world_compiler)
            .await;

        Ok(
            TauriTavernSettingsDto::from_settings_with_legacy_world_compiler_mode(
                settings,
                legacy_world_compiler_mode,
            ),
        )
    }

    pub async fn get_chat_backup_storage_stats(
        &self,
    ) -> Result<Option<ChatBackupStorageStats>, ApplicationError> {
        match self
            .chat_backup_runtime
            .get_chat_backup_storage_stats()
            .await
        {
            Ok(stats) => Ok(stats),
            Err(error) => {
                tracing::warn!("Chat backup storage stats are unavailable: {error}");
                Ok(None)
            }
        }
    }

    pub async fn update_tauritavern_settings(
        &self,
        dto: UpdateTauriTavernSettingsDto,
    ) -> Result<TauriTavernSettingsDto, ApplicationError> {
        tracing::debug!("Updating TauriTavern settings");

        let write_guard = self.tauritavern_settings_write_lock.lock().await;
        let mut settings = self.settings_repository.load_tauritavern_settings().await?;

        if let Some(updates) = dto.updates {
            Self::apply_update_settings_update(&mut settings.updates, updates);
        }

        if let Some(perf_profile) = dto.perf_profile {
            settings.perf_profile = perf_profile;
        }

        if let Some(cold_swipes_enabled) = dto.cold_swipes_enabled {
            settings.cold_swipes_enabled = cold_swipes_enabled;
        }

        if let Some(chat_virtualization_enabled) = dto.chat_virtualization_enabled {
            settings.chat_virtualization_enabled = chat_virtualization_enabled;
        }

        if let Some(codemirror_editor_enabled) = dto.codemirror_editor_enabled {
            settings.codemirror_editor_enabled = codemirror_editor_enabled;
        }

        let previous_chat_backups = settings.chat_backups;
        if let Some(chat_backups) = dto.chat_backups {
            Self::apply_chat_backup_settings_update(&mut settings.chat_backups, chat_backups)?;
        }
        let chat_backups_changed = settings.chat_backups != previous_chat_backups;
        let chat_backup_reconciliation_required = settings.chat_backups.zstd_compression_enabled
            != previous_chat_backups.zstd_compression_enabled
            || settings.chat_backups.max_files_per_prefix
                != previous_chat_backups.max_files_per_prefix
            || settings.chat_backups.max_total_files != previous_chat_backups.max_total_files
            || settings.chat_backups.max_total_bytes != previous_chat_backups.max_total_bytes;

        if let Some(close_to_tray_on_close) = dto.close_to_tray_on_close {
            settings.close_to_tray_on_close = close_to_tray_on_close;
        }

        if let Some(generation_notifications_enabled) = dto.generation_notifications_enabled {
            settings.generation_notifications_enabled = generation_notifications_enabled;
        }

        if let Some(avatar_persona_original_images_enabled) =
            dto.avatar_persona_original_images_enabled
        {
            settings.avatar_persona_original_images_enabled =
                avatar_persona_original_images_enabled;
        }

        if let Some(dev) = dto.dev {
            if let Some(frontend_console_capture) = dev.frontend_console_capture {
                settings.dev.frontend_console_capture = frontend_console_capture;
            }

            if let Some(llm_api_keep) = dev.llm_api_keep {
                if !DevLoggingSettings::is_valid_llm_api_keep(llm_api_keep) {
                    return Err(ApplicationError::ValidationError(
                        "LLM API keep must be a positive number".to_string(),
                    ));
                }
                settings.dev.llm_api_keep = llm_api_keep;
            }
        }

        if let Some(dynamic_theme) = dto.dynamic_theme {
            if let Some(enabled) = dynamic_theme.enabled {
                settings.dynamic_theme.enabled = enabled;
            }

            if let Some(day_theme) = dynamic_theme.day_theme {
                settings.dynamic_theme.day_theme = day_theme;
            }

            if let Some(night_theme) = dynamic_theme.night_theme {
                settings.dynamic_theme.night_theme = night_theme;
            }

            if let Some(wallpaper_enabled) = dynamic_theme.wallpaper_enabled {
                settings.dynamic_theme.wallpaper_enabled = wallpaper_enabled;
            }

            if let Some(day_wallpaper) = dynamic_theme.day_wallpaper {
                settings.dynamic_theme.day_wallpaper = day_wallpaper;
            }

            if let Some(night_wallpaper) = dynamic_theme.night_wallpaper {
                settings.dynamic_theme.night_wallpaper = night_wallpaper;
            }

            if settings.dynamic_theme.enabled {
                if settings.dynamic_theme.day_theme.trim().is_empty() {
                    return Err(ApplicationError::ValidationError(
                        "Dynamic theme day theme is required".to_string(),
                    ));
                }

                if settings.dynamic_theme.night_theme.trim().is_empty() {
                    return Err(ApplicationError::ValidationError(
                        "Dynamic theme night theme is required".to_string(),
                    ));
                }
            }

            if settings.dynamic_theme.wallpaper_enabled {
                if settings.dynamic_theme.day_wallpaper.trim().is_empty() {
                    return Err(ApplicationError::ValidationError(
                        "Dynamic wallpaper day wallpaper is required".to_string(),
                    ));
                }

                if settings.dynamic_theme.night_wallpaper.trim().is_empty() {
                    return Err(ApplicationError::ValidationError(
                        "Dynamic wallpaper night wallpaper is required".to_string(),
                    ));
                }
            }
        }

        if let Some(models) = dto.models
            && let Some(claude) = models.claude
            && let Some(prompt_cache_ttl) = claude.prompt_cache_ttl
        {
            settings.models.claude.prompt_cache_ttl = prompt_cache_ttl;
        }

        if let Some(agent) = dto.agent {
            Self::apply_agent_settings_update(&mut settings.agent, agent)?;
        }

        if let Some(world_compiler) = dto.world_compiler {
            Self::apply_world_compiler_settings_update(
                &mut settings.world_compiler,
                world_compiler,
            )?;
        }

        self.settings_repository
            .save_tauritavern_settings(&settings)
            .await?;
        self.generation_runtime
            .set_notifications_enabled(settings.generation_notifications_enabled);
        drop(write_guard);

        if chat_backups_changed {
            self.chat_backup_runtime
                .apply_chat_backup_settings(settings.chat_backups)
                .await?;
            if chat_backup_reconciliation_required {
                self.schedule_chat_backup_reconciliation();
            }
        }

        let legacy_world_compiler_mode = self
            .resolve_legacy_world_compiler_mode(&settings.world_compiler)
            .await;

        Ok(
            TauriTavernSettingsDto::from_settings_with_legacy_world_compiler_mode(
                settings,
                legacy_world_compiler_mode,
            ),
        )
    }

    pub async fn set_request_proxy(
        &self,
        proxy: RequestProxySettings,
    ) -> Result<(), ApplicationError> {
        self.request_proxy_runtime
            .validate_request_proxy_settings(&proxy)?;

        let _write = self.tauritavern_settings_write_lock.lock().await;
        let mut settings = self.settings_repository.load_tauritavern_settings().await?;
        settings.request_proxy = proxy;
        self.settings_repository
            .save_tauritavern_settings(&settings)
            .await?;
        self.request_proxy_runtime
            .apply_request_proxy_settings(&settings.request_proxy)?;
        Ok(())
    }

    /// Takes effect at the next launch, when the services that apply it are built.
    pub async fn set_keys_exposure(&self, allowed: bool) -> Result<(), ApplicationError> {
        let _write = self.tauritavern_settings_write_lock.lock().await;
        let mut settings = self.settings_repository.load_tauritavern_settings().await?;
        settings.allow_keys_exposure = allowed;
        self.settings_repository
            .save_tauritavern_settings(&settings)
            .await?;
        Ok(())
    }

    fn apply_update_settings_update(
        settings: &mut AppUpdateSettings,
        dto: UpdateAppUpdateSettingsDto,
    ) {
        if let Some(channel) = dto.channel {
            settings.channel = Some(channel);
        }
        if let Some(popup_enabled) = dto.popup_enabled {
            settings.popup_enabled = popup_enabled;
        }
        if let Some(token) = dto.dismissed_release_token {
            settings.startup_popup.dismissed_release_token = Some(token);
        }
    }

    fn apply_agent_settings_update(
        settings: &mut AgentSettings,
        dto: UpdateAgentSettingsDto,
    ) -> Result<(), ApplicationError> {
        if let Some(retention) = dto.retention {
            let mut next = settings.retention.clone();

            if let Some(auto_prune_enabled) = retention.auto_prune_enabled {
                next.auto_prune_enabled = auto_prune_enabled;
            }

            if let Some(keep_recent_terminal_runs) = retention.keep_recent_terminal_runs {
                next.keep_recent_terminal_runs = keep_recent_terminal_runs;
            }

            if let Some(keep_full_recent_runs) = retention.keep_full_recent_runs {
                next.keep_full_recent_runs = keep_full_recent_runs;
            }

            validate_agent_retention_settings(&next)?;
            settings.retention = next;
        }

        Ok(())
    }

    fn apply_world_compiler_settings_update(
        settings: &mut WorldCompilerSettings,
        dto: UpdateWorldCompilerSettingsDto,
    ) -> Result<(), ApplicationError> {
        let mut next = settings.clone();

        if let Some(mode) = dto.mode {
            let trimmed = mode.trim();
            if trimmed.is_empty() {
                next.mode = None;
            } else if let Some(normalized) = WorldCompilerSettings::normalize_mode(trimmed) {
                next.mode = Some(normalized.to_string());
            } else {
                return Err(ApplicationError::ValidationError(format!(
                    "world_compiler.mode_invalid: unsupported mode '{trimmed}' (expected legacy, compiler_local, or compiler_llm)"
                )));
            }
        }

        if let Some(auto_vector_index_enabled) = dto.auto_vector_index_enabled {
            next.auto_vector_index_enabled = auto_vector_index_enabled;
        }

        if let Some(source) = dto.embedding_source {
            next.embedding_source = source;
        }
        if let Some(local_embedding_model) = dto.local_embedding_model {
            let trimmed = local_embedding_model.trim();
            let model = LocalEmbeddingModel::from_id(trimmed).ok_or_else(|| {
                let supported = LocalEmbeddingModel::SUPPORTED
                    .map(LocalEmbeddingModel::id)
                    .join(", ");
                ApplicationError::ValidationError(format!(
                    "world_compiler.local_embedding_model_invalid: unsupported local embedding model '{trimmed}' (supported: {supported})"
                ))
            })?;
            next.local_embedding_model = model.id().to_string();
        }

        if let Some(adaptive_retrieval_agent_enabled) = dto.adaptive_retrieval_agent_enabled {
            next.adaptive_retrieval_agent_enabled = adaptive_retrieval_agent_enabled;
        }

        if let Some(offline_llm_compile_enabled) = dto.offline_llm_compile_enabled {
            next.offline_llm_compile_enabled = offline_llm_compile_enabled;
        }

        if let Some(agent_max_steps) = dto.agent_max_steps {
            if !WorldCompilerSettings::is_valid_agent_max_steps(agent_max_steps) {
                return Err(ApplicationError::ValidationError(format!(
                    "world_compiler.agent_max_steps_invalid: agent_max_steps must be between {MIN_WORLD_COMPILER_AGENT_MAX_STEPS} and {MAX_WORLD_COMPILER_AGENT_MAX_STEPS}"
                )));
            }
            next.agent_max_steps = agent_max_steps;
        }

        if let Some(agent_max_total_tokens) = dto.agent_max_total_tokens {
            if !WorldCompilerSettings::is_valid_agent_max_total_tokens(agent_max_total_tokens) {
                return Err(ApplicationError::ValidationError(format!(
                    "world_compiler.agent_max_total_tokens_invalid: agent_max_total_tokens must be at least {MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS}"
                )));
            }
            next.agent_max_total_tokens = agent_max_total_tokens;
        }

        if let Some(agent_timeout_ms) = dto.agent_timeout_ms {
            if !WorldCompilerSettings::is_valid_agent_timeout_ms(agent_timeout_ms) {
                return Err(ApplicationError::ValidationError(format!(
                    "world_compiler.agent_timeout_ms_invalid: agent_timeout_ms must be between {MIN_WORLD_COMPILER_AGENT_TIMEOUT_MS} and {MAX_WORLD_COMPILER_AGENT_TIMEOUT_MS}"
                )));
            }
            next.agent_timeout_ms = agent_timeout_ms;
        }

        if let Some(vector_top_k) = dto.vector_top_k {
            if !WorldCompilerSettings::is_valid_vector_top_k(vector_top_k) {
                return Err(ApplicationError::ValidationError(format!(
                    "world_compiler.vector_top_k_invalid: vector_top_k must be between {MIN_WORLD_COMPILER_VECTOR_TOP_K} and {MAX_WORLD_COMPILER_VECTOR_TOP_K}"
                )));
            }
            next.vector_top_k = vector_top_k;
        }

        if let Some(vector_min_score) = dto.vector_min_score {
            if !WorldCompilerSettings::is_valid_vector_min_score(vector_min_score) {
                return Err(ApplicationError::ValidationError(format!(
                    "world_compiler.vector_min_score_invalid: vector_min_score must be a finite number between {MIN_WORLD_COMPILER_VECTOR_MIN_SCORE:.2} and {MAX_WORLD_COMPILER_VECTOR_MIN_SCORE:.2}"
                )));
            }
            next.vector_min_score = vector_min_score;
        }

        if let Some(mut api) = dto.api {
            next.api = if api.base_url.trim().is_empty() {
                None
            } else {
                api.normalize()?;
                if api.secret_id.is_empty() {
                    api.secret_id = next
                        .api
                        .as_ref()
                        .filter(|prior| prior.base_url == api.base_url)
                        .map(|prior| prior.secret_id.clone())
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| {
                            ApplicationError::ValidationError(
                                "World compiler API key required for this endpoint".into(),
                            )
                        })?;
                }
                Some(api)
            };
        }

        if let Some(agent_model_override) = dto.agent_model_override {
            next.agent_model_override =
                WorldCompilerSettings::normalize_optional_model_override(&agent_model_override);
        }

        *settings = next;
        Ok(())
    }

    fn apply_chat_backup_settings_update(
        settings: &mut ChatBackupSettings,
        dto: UpdateChatBackupSettingsDto,
    ) -> Result<(), ApplicationError> {
        let mut next = *settings;
        if let Some(automatic_enabled) = dto.automatic_enabled {
            next.automatic_enabled = automatic_enabled;
        }
        if let Some(zstd_compression_enabled) = dto.zstd_compression_enabled {
            next.zstd_compression_enabled = zstd_compression_enabled;
        }
        if let Some(max_files_per_prefix) = dto.max_files_per_prefix {
            next.max_files_per_prefix = max_files_per_prefix;
        }
        if let Some(max_total_files) = dto.max_total_files {
            next.max_total_files = max_total_files;
        }
        if let Some(max_total_bytes) = dto.max_total_bytes {
            next.max_total_bytes = max_total_bytes;
        }
        next.validate()
            .map_err(|error| ApplicationError::ValidationError(error.message()))?;
        *settings = next;
        Ok(())
    }

    pub async fn begin_commit(
        &self,
        expected: Option<UserSettingsRevisionDto>,
    ) -> Result<CommitBegin, ApplicationError> {
        Ok(self
            .settings_repository
            .begin_commit(expected.map(UserSettingsRevisionDto::into_domain))
            .await?)
    }

    pub async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, ApplicationError> {
        Ok(self
            .settings_repository
            .append_commit(session_id, offset, bytes)
            .await?)
    }

    pub async fn finish_commit(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<UserSettingsSaveResultDto, ApplicationError> {
        let _guard = self.user_settings_save_lock.lock().await;
        self.clear_sillytavern_settings_cache().await;
        let result = self
            .settings_repository
            .finish_commit(session_id, expected_size)
            .await?;
        let persona_errors = self.save_personas(&result.personas).await;
        Ok(UserSettingsSaveResultDto {
            result: if persona_errors.is_empty() {
                "ok"
            } else {
                "partial"
            }
            .into(),
            tauritavern_settings_revision: UserSettingsRevisionDto::from_parts(
                result.revision,
                result.section_hashes,
            ),
            persona_errors,
        })
    }

    pub async fn abort_commit(&self, session_id: &str) -> Result<(), ApplicationError> {
        Ok(self.settings_repository.abort_commit(session_id).await?)
    }

    pub async fn commit_sections(
        &self,
        request: CommitSettingsSectionsRequestDto,
    ) -> Result<CommitSettingsSectionsResultDto, ApplicationError> {
        let mut section_docs = BTreeMap::new();
        for (name, value) in request.sections {
            if !value.is_object() {
                return Err(ApplicationError::ValidationError(format!(
                    "Settings section '{name}' must be a JSON object"
                )));
            }
            let has_expected_hash = request
                .expected_section_hashes
                .get(&name)
                .is_some_and(|hash| !hash.trim().is_empty());
            if !has_expected_hash {
                return Err(ApplicationError::ValidationError(format!(
                    "Missing or empty expectedSectionHashes entry for settings section '{name}'"
                )));
            }
            let doc = JsonDocument::from_serialize(&value).map_err(|error| {
                ApplicationError::ValidationError(format!(
                    "Invalid settings section '{name}': {error}"
                ))
            })?;
            section_docs.insert(name, doc);
        }
        let explicit_personas = parse_persona_updates(request.persona_updates)?;

        let _guard = self.user_settings_save_lock.lock().await;
        self.clear_sillytavern_settings_cache().await;
        let result = self
            .settings_repository
            .commit_sections(section_docs, request.expected_section_hashes)
            .await?;

        let mut personas = result.personas;
        personas.extend(explicit_personas);
        let persona_errors = self.save_personas(&personas).await;
        Ok(CommitSettingsSectionsResultDto {
            result: if persona_errors.is_empty() {
                "ok"
            } else {
                "partial"
            }
            .into(),
            tauritavern_settings_revision: UserSettingsRevisionDto::from_parts(
                result.revision,
                result.section_hashes,
            ),
            persona_errors,
        })
    }

    async fn save_personas(&self, personas: &Personas) -> BTreeMap<String, String> {
        let mut errors = BTreeMap::new();
        for (id, persona) in personas {
            if let Err(error) = self.avatars.save_persona(id, persona).await {
                errors.insert(id.clone(), error.to_string());
            }
        }
        if !personas.is_empty() {
            self.clear_sillytavern_settings_cache().await;
        }
        errors
    }

    pub async fn get_sillytavern_settings(&self) -> Result<SettingsJsonDto, ApplicationError> {
        tracing::info!("Getting SillyTavern settings");

        let signature = self
            .settings_repository
            .get_sillytavern_settings_signature()
            .await?;
        let start_generation = {
            let mut state = self.sillytavern_settings_cache.lock().await;
            if let Some(entry) = state.entry.as_ref() {
                if Instant::now() >= entry.expires_at {
                    state.clear();
                } else if entry.signature == signature {
                    tracing::debug!("Using cached SillyTavern settings aggregate");
                    return Ok(entry.response.clone());
                }
            }
            state.generation
        };

        let response = self.build_sillytavern_settings_response().await?;
        let bytes = tokio::task::spawn_blocking(move || serde_json::to_vec(&response))
            .await
            .map_err(|error| ApplicationError::InternalError(error.to_string()))?
            .map_err(|error| {
                ApplicationError::InternalError(format!(
                    "Failed to encode settings response: {error}"
                ))
            })?;
        let response = SettingsJsonDto {
            bytes: bytes.into(),
        };
        if !self.sillytavern_settings_cache_ttl.is_zero() {
            let mut state = self.sillytavern_settings_cache.lock().await;
            if state.generation == start_generation {
                state.clear();
                let generation = state.generation;
                let expires_at = Instant::now() + self.sillytavern_settings_cache_ttl;
                state.entry = Some(SettingsAggregateCacheEntry {
                    signature,
                    response: response.clone(),
                    expires_at,
                });
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let cache_weak = Arc::downgrade(&self.sillytavern_settings_cache);
                    let abort_handle = handle
                        .spawn(async move {
                            tokio::time::sleep_until(expires_at).await;
                            if let Some(cache) = cache_weak.upgrade() {
                                let mut guard = cache.lock().await;
                                if guard.generation == generation {
                                    guard.entry = None;
                                    guard.expiry_task = None;
                                }
                            }
                        })
                        .abort_handle();
                    state.expiry_task = Some(abort_handle);
                }
            }
        }

        Ok(response)
    }

    pub async fn get_world_names(&self) -> Result<Vec<String>, ApplicationError> {
        Ok(self.settings_repository.get_world_names().await?)
    }

    async fn build_sillytavern_settings_response(
        &self,
    ) -> Result<SillyTavernSettingsResponseDto, ApplicationError> {
        let settings_json = async {
            let StoredUserSettings {
                mut settings,
                revision,
                section_hashes,
            } = self.settings_repository.load_user_settings().await?;
            insert_personas(&mut settings, &self.avatars.get_personas().await?)?;

            Ok::<_, ApplicationError>((
                settings.to_string(),
                UserSettingsRevisionDto::from_parts(revision, section_hashes),
            ))
        };

        let presets_snapshot = async {
            Ok::<_, ApplicationError>(self.settings_repository.get_presets_snapshot().await?)
        };

        let other_collections = async {
            let (themes, moving_ui_presets, quick_reply_presets) = tokio::try_join!(
                self.settings_repository.get_themes(),
                self.settings_repository.get_moving_ui_presets(),
                self.settings_repository.get_quick_reply_presets(),
            )?;

            Ok::<_, ApplicationError>((themes, moving_ui_presets, quick_reply_presets))
        };

        let (
            (settings_json, tauritavern_settings_revision),
            presets_snapshot,
            (themes, moving_ui_presets, quick_reply_presets),
            world_names,
        ) = tokio::try_join!(
            settings_json,
            presets_snapshot,
            other_collections,
            self.get_world_names(),
        )?;

        let response = SillyTavernSettingsResponseDto {
            settings: settings_json,
            tauritavern_settings_revision,
            world_names,
            openai_settings: presets_snapshot.openai_settings,
            openai_setting_names: presets_snapshot.openai_setting_names,
            themes,
            moving_ui_presets,
            quick_reply_presets,
            reasoning: presets_snapshot.reasoning_presets,
            preset_revisions: presets_snapshot.preset_revisions,
            enable_extensions: true,
            enable_extensions_auto_update: true,
            enable_accounts: false,
        };

        Ok(response)
    }

    pub async fn create_snapshot(&self) -> Result<(), ApplicationError> {
        tracing::info!("Creating settings snapshot");
        snapshot_user_settings(self.settings_repository.as_ref(), self.avatars.as_ref()).await?;
        Ok(())
    }

    pub async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshotDto>, ApplicationError> {
        tracing::info!("Getting settings snapshots");

        Ok(self.settings_repository.get_snapshots().await?)
    }

    /// The snapshot's settings as indented JSON text.
    pub async fn load_snapshot(&self, name: &str) -> Result<Vec<u8>, ApplicationError> {
        tracing::info!("Loading settings snapshot: {}", name);

        let settings = self.settings_repository.load_snapshot(name).await?;

        Ok(settings.to_pretty_vec())
    }

    pub async fn restore_snapshot(&self, name: &str) -> Result<(), ApplicationError> {
        tracing::info!("Restoring settings snapshot: {}", name);

        let _guard = self.user_settings_save_lock.lock().await;
        let settings = self.settings_repository.load_snapshot(name).await?;
        let personas = self
            .settings_repository
            .save_user_settings(settings)
            .await?;
        self.avatars.import_personas(&personas).await?;
        self.clear_sillytavern_settings_cache().await;

        Ok(())
    }
}

/// Snapshots hold the Persona registry, as SillyTavern's settings file does.
pub(crate) async fn snapshot_user_settings(
    settings_repository: &dyn SettingsRepository,
    avatars: &dyn AvatarRepository,
) -> Result<String, ApplicationError> {
    let mut settings = settings_repository.load_user_settings().await?.settings;
    insert_personas(&mut settings, &avatars.get_personas().await?)?;
    Ok(settings_repository.create_snapshot(settings).await?)
}

fn parse_persona_updates(value: Option<serde_json::Value>) -> Result<Personas, ApplicationError> {
    let Some(value) = value else {
        return Ok(Personas::new());
    };
    if value.is_null() {
        return Ok(Personas::new());
    }
    let Some(map) = value.as_object() else {
        return Err(ApplicationError::ValidationError(
            "personaUpdates must be a JSON object".to_string(),
        ));
    };
    if map.is_empty() {
        return Ok(Personas::new());
    }

    let is_st_projection = map
        .keys()
        .all(|key| key == "personas" || key == "persona_descriptions")
        && map.get("personas").is_none_or(|v| {
            v.as_object()
                .is_some_and(|inner| inner.values().all(serde_json::Value::is_string))
        })
        && map
            .get("persona_descriptions")
            .is_none_or(serde_json::Value::is_object);
    if is_st_projection {
        let mut wrapper = JsonDocument::from_serialize(&serde_json::json!({
            "power_user": value
        }))
        .map_err(|error| {
            ApplicationError::ValidationError(format!("Invalid personaUpdates: {error}"))
        })?;
        return Ok(take_personas(&mut wrapper)?.unwrap_or_default());
    }

    let mut personas = Personas::new();
    for (id, entry) in map {
        if !entry.is_object() {
            return Err(ApplicationError::ValidationError(format!(
                "Invalid persona update for '{id}': expected JSON object"
            )));
        }
        let persona: Persona = serde_json::from_value(entry.clone()).map_err(|error| {
            ApplicationError::ValidationError(format!("Invalid persona update for '{id}': {error}"))
        })?;
        personas.insert(id.clone(), persona);
    }
    Ok(personas)
}

fn validate_agent_retention_settings(
    settings: &AgentRunRetentionSettings,
) -> Result<(), ApplicationError> {
    settings
        .validate()
        .map_err(|error| ApplicationError::ValidationError(error.message()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::settings_dto::UpdateAgentRunRetentionSettingsDto;
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Mutex;
    use tt_domain::errors::DomainError;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::settings::{SettingsSnapshot, TauriTavernSettings};

    #[test]
    fn agent_retention_update_applies_partial_settings() {
        let mut settings = AgentSettings::default();

        SettingsService::apply_agent_settings_update(
            &mut settings,
            UpdateAgentSettingsDto {
                retention: Some(UpdateAgentRunRetentionSettingsDto {
                    auto_prune_enabled: None,
                    keep_recent_terminal_runs: Some(50),
                    keep_full_recent_runs: Some(10),
                }),
            },
        )
        .expect("apply agent settings");

        assert_eq!(settings.retention.keep_recent_terminal_runs, 50);
        assert_eq!(settings.retention.keep_full_recent_runs, 10);
        assert!(!settings.retention.auto_prune_enabled);
    }

    #[test]
    fn agent_retention_update_rejects_full_retention_outside_history_window() {
        let mut settings = AgentSettings::default();

        let error = SettingsService::apply_agent_settings_update(
            &mut settings,
            UpdateAgentSettingsDto {
                retention: Some(UpdateAgentRunRetentionSettingsDto {
                    auto_prune_enabled: None,
                    keep_recent_terminal_runs: Some(10),
                    keep_full_recent_runs: Some(11),
                }),
            },
        )
        .expect_err("reject invalid retention");

        assert!(matches!(
            error,
            ApplicationError::ValidationError(message)
                if message.contains("agent.retention_keep_full_recent_runs_invalid")
        ));
    }

    #[test]
    fn chat_backup_update_applies_partial_settings_and_validates_sentinels() {
        let mut settings = ChatBackupSettings::default();
        SettingsService::apply_chat_backup_settings_update(
            &mut settings,
            UpdateChatBackupSettingsDto {
                automatic_enabled: Some(false),
                zstd_compression_enabled: Some(false),
                max_files_per_prefix: Some(-1),
                max_total_files: Some(0),
                max_total_bytes: None,
            },
        )
        .expect("apply chat backup settings");

        assert!(!settings.automatic_enabled);
        assert!(!settings.zstd_compression_enabled);
        assert_eq!(settings.max_files_per_prefix, -1);
        assert_eq!(settings.max_total_files, 0);

        let error = SettingsService::apply_chat_backup_settings_update(
            &mut settings,
            UpdateChatBackupSettingsDto {
                automatic_enabled: None,
                zstd_compression_enabled: None,
                max_files_per_prefix: None,
                max_total_files: None,
                max_total_bytes: Some(-2),
            },
        )
        .expect_err("reject invalid sentinel");
        assert!(matches!(error, ApplicationError::ValidationError(_)));
    }

    #[tokio::test]
    async fn tauritavern_settings_update_and_reload_apply_runtime_policies() {
        let repository = Arc::new(TestSettingsRepository::default());
        let backup_runtime = Arc::new(TestChatBackupRuntime::default());
        let generation_runtime = Arc::new(GenerationRuntime::new(None, true));
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repository.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            backup_runtime.clone(),
            generation_runtime.clone(),
        );

        let updated = service
            .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                updates: None,
                perf_profile: None,
                chat_virtualization_enabled: None,
                cold_swipes_enabled: None,
                codemirror_editor_enabled: None,
                chat_backups: Some(UpdateChatBackupSettingsDto {
                    automatic_enabled: Some(false),
                    zstd_compression_enabled: Some(true),
                    max_files_per_prefix: Some(7),
                    max_total_files: Some(-1),
                    max_total_bytes: Some(0),
                }),
                close_to_tray_on_close: None,
                generation_notifications_enabled: Some(false),
                avatar_persona_original_images_enabled: None,
                dev: None,
                dynamic_theme: None,
                models: None,
                agent: None,
                world_compiler: None,
            })
            .await
            .expect("update chat backup policy");

        assert!(!updated.chat_backups.automatic_enabled);
        assert!(updated.chat_backups.zstd_compression_enabled);
        assert_eq!(updated.chat_backups.max_files_per_prefix, 7);
        assert_eq!(updated.chat_backups.max_total_files, -1);
        assert_eq!(updated.chat_backups.max_total_bytes, 0);
        assert!(!updated.generation_notifications_enabled);
        assert!(!generation_runtime.notifications_enabled());
        assert_eq!(
            backup_runtime.applied.lock().unwrap().as_slice(),
            &[ChatBackupSettings {
                automatic_enabled: false,
                zstd_compression_enabled: true,
                max_files_per_prefix: 7,
                max_total_files: -1,
                max_total_bytes: 0,
            }]
        );

        repository
            .save_tauritavern_settings(&TauriTavernSettings {
                generation_notifications_enabled: true,
                ..TauriTavernSettings::default()
            })
            .await
            .expect("external sync writes settings");
        service.reload().await.expect("reload synchronizes runtime");
        assert!(generation_runtime.notifications_enabled());
    }

    #[tokio::test]
    async fn compression_only_update_applies_and_schedules_format_reconciliation() {
        let repository = Arc::new(TestSettingsRepository::default());
        repository
            .save_tauritavern_settings(&TauriTavernSettings {
                chat_backups: ChatBackupSettings {
                    zstd_compression_enabled: false,
                    ..ChatBackupSettings::default()
                },
                ..TauriTavernSettings::default()
            })
            .await
            .expect("seed legacy compression-disabled settings");
        let backup_runtime = Arc::new(TestChatBackupRuntime::default());
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repository,
            Arc::new(TestRequestProxyRuntime::default()),
            backup_runtime.clone(),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        let update = UpdateTauriTavernSettingsDto {
            chat_backups: Some(UpdateChatBackupSettingsDto {
                automatic_enabled: None,
                zstd_compression_enabled: Some(true),
                max_files_per_prefix: None,
                max_total_files: None,
                max_total_bytes: None,
            }),
            updates: None,
            perf_profile: None,
            chat_virtualization_enabled: None,
            cold_swipes_enabled: None,
            codemirror_editor_enabled: None,
            close_to_tray_on_close: None,
            generation_notifications_enabled: None,
            avatar_persona_original_images_enabled: None,
            dev: None,
            dynamic_theme: None,
            models: None,
            agent: None,
            world_compiler: None,
        };
        service
            .update_tauritavern_settings(update.clone())
            .await
            .expect("enable backup compression");

        assert!(backup_runtime.applied.lock().unwrap()[0].zstd_compression_enabled);
        tokio::time::timeout(Duration::from_millis(100), async {
            while backup_runtime.reconciliation_calls.load(Ordering::Acquire) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background format reconciliation was scheduled");
        assert_eq!(
            backup_runtime.reconciliation_calls.load(Ordering::Acquire),
            1
        );

        service
            .update_tauritavern_settings(update)
            .await
            .expect("repeat unchanged backup compression setting");
        tokio::task::yield_now().await;
        assert_eq!(backup_runtime.applied.lock().unwrap().len(), 1);
        assert_eq!(
            backup_runtime.reconciliation_calls.load(Ordering::Acquire),
            1
        );
    }

    #[tokio::test]
    async fn chat_backup_cleanup_failure_does_not_fail_settings_update() {
        let repository = Arc::new(TestSettingsRepository::default());
        let backup_runtime = Arc::new(TestChatBackupRuntime {
            fail_reconciliation: AtomicBool::new(true),
            ..Default::default()
        });
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repository,
            Arc::new(TestRequestProxyRuntime::default()),
            backup_runtime.clone(),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        service
            .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                chat_backups: Some(UpdateChatBackupSettingsDto {
                    automatic_enabled: Some(false),
                    zstd_compression_enabled: None,
                    max_files_per_prefix: Some(7),
                    max_total_files: None,
                    max_total_bytes: None,
                }),
                updates: None,
                perf_profile: None,
                chat_virtualization_enabled: None,
                cold_swipes_enabled: None,
                codemirror_editor_enabled: None,
                close_to_tray_on_close: None,
                generation_notifications_enabled: None,
                avatar_persona_original_images_enabled: None,
                dev: None,
                dynamic_theme: None,
                models: None,
                agent: None,
                world_compiler: None,
            })
            .await
            .expect("settings update must not await cleanup");

        tokio::time::timeout(Duration::from_millis(100), async {
            while backup_runtime.reconciliation_calls.load(Ordering::Acquire) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background cleanup was scheduled");
    }

    #[tokio::test(start_paused = true)]
    async fn sillytavern_settings_cache_expires_after_idle_ttl() {
        let repository = Arc::new(TestSettingsRepository::default());
        let service = SettingsService::with_settings_cache_ttl(
            Arc::new(TestAvatars),
            repository.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
            Duration::from_secs(30),
        );

        let _ = service
            .get_sillytavern_settings()
            .await
            .expect("initial load populates cache");
        assert_eq!(
            repository.load_user_settings_calls.load(Ordering::Acquire),
            1
        );

        let _ = service
            .get_sillytavern_settings()
            .await
            .expect("second call within TTL hits cache");
        assert_eq!(
            repository.load_user_settings_calls.load(Ordering::Acquire),
            1
        );

        // Advance paused Tokio clock past TTL so the background eviction task drops the blob.
        tokio::time::advance(Duration::from_secs(31)).await;
        for _ in 0..8 {
            if service
                .sillytavern_settings_cache
                .lock()
                .await
                .entry
                .is_none()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            service
                .sillytavern_settings_cache
                .lock()
                .await
                .entry
                .is_none(),
            "idle expiry task must release cached aggregate bytes without another caller"
        );

        let _ = service
            .get_sillytavern_settings()
            .await
            .expect("call after TTL rebuilds aggregate");
        assert_eq!(
            repository.load_user_settings_calls.load(Ordering::Acquire),
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_cache_clear_prevents_stale_backfill_and_preserves_ttl_eviction() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let repository = Arc::new(TestSettingsRepository {
            load_user_settings_gate: Some((entered.clone(), release.clone())),
            ..Default::default()
        });
        let service = Arc::new(SettingsService::with_settings_cache_ttl(
            Arc::new(TestAvatars),
            repository.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
            Duration::from_secs(30),
        ));

        let inflight = {
            let service = Arc::clone(&service);
            tokio::spawn(async move { service.get_sillytavern_settings().await })
        };

        entered.notified().await;
        // Clear cache while the first build is still in flight.
        service.clear_sillytavern_settings_cache().await;
        release.notify_one();

        let _ = inflight
            .await
            .expect("inflight join")
            .expect("inflight settings load succeeds");
        assert!(
            service
                .sillytavern_settings_cache
                .lock()
                .await
                .entry
                .is_none(),
            "stale in-flight build must not backfill cache after concurrent clear"
        );

        // Next call populates fresh cache and still expires cleanly after TTL.
        release.notify_one();
        let _ = service
            .get_sillytavern_settings()
            .await
            .expect("fresh load populates cache");
        assert!(
            service
                .sillytavern_settings_cache
                .lock()
                .await
                .entry
                .is_some()
        );

        tokio::time::advance(Duration::from_secs(31)).await;
        for _ in 0..8 {
            if service
                .sillytavern_settings_cache
                .lock()
                .await
                .entry
                .is_none()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            service
                .sillytavern_settings_cache
                .lock()
                .await
                .entry
                .is_none(),
            "fresh cache entry must still expire after TTL"
        );
    }

    struct TestAvatars;

    #[async_trait::async_trait]
    impl AvatarRepository for TestAvatars {
        async fn get_personas(&self) -> Result<Personas, DomainError> {
            Ok(Personas::default())
        }
        async fn save_persona(
            &self,
            _: &str,
            _: &tt_domain::models::persona::Persona,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn import_personas(&self, _: &Personas) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn get_avatars(&self) -> Result<Vec<tt_domain::models::avatar::Avatar>, DomainError> {
            unreachable!()
        }
        async fn delete_avatar(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn upload_avatar(
            &self,
            _: &std::path::Path,
            _: Option<String>,
            _: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<tt_domain::models::avatar::AvatarUploadResult, DomainError> {
            unreachable!()
        }
    }

    #[derive(Default)]
    struct TestSettingsRepository {
        settings: Mutex<TauriTavernSettings>,
        user_settings: StdMutex<JsonDocument>,
        fail_user_settings_load: AtomicBool,
        load_user_settings_calls: AtomicUsize,
        load_user_settings_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
        save_tauritavern_calls: AtomicUsize,
        commit_sections_calls: AtomicUsize,
        commit_sections_result:
            StdMutex<Option<tt_ports::repositories::settings_repository::SettingsCommitResult>>,
    }

    #[async_trait]
    impl SettingsRepository for TestSettingsRepository {
        async fn save_tauritavern_settings(
            &self,
            settings: &TauriTavernSettings,
        ) -> Result<(), DomainError> {
            self.save_tauritavern_calls.fetch_add(1, Ordering::AcqRel);
            *self.settings.lock().await = settings.clone();
            Ok(())
        }

        async fn load_tauritavern_settings(&self) -> Result<TauriTavernSettings, DomainError> {
            Ok(self.settings.lock().await.clone())
        }

        async fn reset_tauritavern_settings(
            &self,
            _chat_backups: ChatBackupSettings,
        ) -> Result<(), DomainError> {
            unreachable!()
        }

        async fn reset_user_settings(&self, _disabled: &[String]) -> Result<(), DomainError> {
            unreachable!()
        }

        async fn save_user_settings(
            &self,
            _settings: JsonDocument,
        ) -> Result<Personas, DomainError> {
            unreachable!()
        }

        async fn load_user_settings(&self) -> Result<StoredUserSettings, DomainError> {
            self.load_user_settings_calls.fetch_add(1, Ordering::AcqRel);
            if let Some((entered, release)) = &self.load_user_settings_gate {
                entered.notify_one();
                release.notified().await;
            }
            if self.fail_user_settings_load.load(Ordering::Acquire) {
                return Err(DomainError::NotFound(
                    "shared user settings unavailable".to_string(),
                ));
            }
            Ok(StoredUserSettings {
                settings: self.user_settings.lock().unwrap().clone(),
                revision: tt_domain::models::settings::revision::UserSettingsRevision {
                    hash_algorithm: String::new(),
                    settings_hash: String::new(),
                },
                section_hashes: BTreeMap::new(),
            })
        }

        async fn begin_commit(
            &self,
            _: Option<tt_domain::models::settings::revision::UserSettingsRevision>,
        ) -> Result<tt_contracts::byte_commit::CommitBegin, DomainError> {
            unreachable!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unreachable!()
        }
        async fn finish_commit(
            &self,
            _: &str,
            _: u64,
        ) -> Result<tt_ports::repositories::settings_repository::SettingsCommitResult, DomainError>
        {
            unreachable!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }

        async fn commit_sections(
            &self,
            _sections: BTreeMap<String, JsonDocument>,
            expected_section_hashes: BTreeMap<String, String>,
        ) -> Result<tt_ports::repositories::settings_repository::SettingsCommitResult, DomainError>
        {
            self.commit_sections_calls.fetch_add(1, Ordering::AcqRel);
            if let Some(result) = self.commit_sections_result.lock().unwrap().take() {
                return Ok(result);
            }
            Ok(
                tt_ports::repositories::settings_repository::SettingsCommitResult {
                    revision: tt_domain::models::settings::revision::UserSettingsRevision {
                        hash_algorithm: "sha256".to_string(),
                        settings_hash: "rev-default".to_string(),
                    },
                    section_hashes: expected_section_hashes,
                    personas: Personas::new(),
                },
            )
        }

        async fn update_global_worldbooks(
            &self,
            _: Vec<String>,
        ) -> Result<
            (
                Vec<String>,
                tt_domain::models::settings::revision::SettingsRevisionTransition,
            ),
            DomainError,
        > {
            unimplemented!("not used by these tests")
        }

        async fn create_snapshot(&self, _settings: JsonDocument) -> Result<String, DomainError> {
            unimplemented!("not used by these tests")
        }

        async fn get_snapshots(&self) -> Result<Vec<SettingsSnapshot>, DomainError> {
            unimplemented!("not used by these tests")
        }

        async fn load_snapshot(&self, _name: &str) -> Result<JsonDocument, DomainError> {
            unimplemented!("not used by these tests")
        }

        async fn get_sillytavern_settings_signature(
            &self,
        ) -> Result<SettingsAggregateSignature, DomainError> {
            Ok(SettingsAggregateSignature::default())
        }

        async fn get_themes(&self) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }

        async fn get_moving_ui_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }

        async fn get_quick_reply_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }

        async fn get_reasoning_presets(
            &self,
        ) -> Result<Vec<Box<serde_json::value::RawValue>>, DomainError> {
            Ok(Vec::new())
        }

        async fn get_openai_settings(&self) -> Result<(Vec<String>, Vec<String>), DomainError> {
            Ok((Vec::new(), Vec::new()))
        }

        async fn get_presets_snapshot(
            &self,
        ) -> Result<tt_ports::repositories::settings_repository::PresetsSettingsSnapshot, DomainError>
        {
            Ok(tt_ports::repositories::settings_repository::PresetsSettingsSnapshot::default())
        }

        async fn get_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(Vec::new())
        }
    }

    #[derive(Default)]
    struct TestRequestProxyRuntime {
        applied: StdMutex<Vec<String>>,
        reject_validation: AtomicBool,
    }

    impl HttpClientPoolRuntime for TestRequestProxyRuntime {
        fn validate_request_proxy_settings(
            &self,
            _settings: &RequestProxySettings,
        ) -> Result<(), DomainError> {
            if self.reject_validation.load(Ordering::Acquire) {
                return Err(DomainError::InvalidData(
                    "invalid request proxy url".to_string(),
                ));
            }
            Ok(())
        }

        fn apply_request_proxy_settings(
            &self,
            settings: &RequestProxySettings,
        ) -> Result<(), DomainError> {
            self.applied.lock().unwrap().push(settings.url.clone());
            Ok(())
        }

        fn allow_user_endpoints(&self, _origins: &[String]) {}
    }

    #[derive(Default)]
    struct RecordingAvatars {
        saved: StdMutex<Personas>,
        failing_ids: StdMutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl AvatarRepository for RecordingAvatars {
        async fn get_personas(&self) -> Result<Personas, DomainError> {
            Ok(self.saved.lock().unwrap().clone())
        }
        async fn save_persona(
            &self,
            id: &str,
            persona: &tt_domain::models::persona::Persona,
        ) -> Result<(), DomainError> {
            if self.failing_ids.lock().unwrap().iter().any(|bad| bad == id) {
                return Err(DomainError::InternalError(format!(
                    "failed to save persona {id}"
                )));
            }
            self.saved
                .lock()
                .unwrap()
                .insert(id.to_string(), persona.clone());
            Ok(())
        }
        async fn import_personas(&self, _: &Personas) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn get_avatars(&self) -> Result<Vec<tt_domain::models::avatar::Avatar>, DomainError> {
            unreachable!()
        }
        async fn delete_avatar(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn upload_avatar(
            &self,
            _: &std::path::Path,
            _: Option<String>,
            _: Option<tt_ports::avatar_images::ImageCrop>,
        ) -> Result<tt_domain::models::avatar::AvatarUploadResult, DomainError> {
            unreachable!()
        }
    }

    fn empty_tauritavern_update() -> UpdateTauriTavernSettingsDto {
        UpdateTauriTavernSettingsDto {
            updates: None,
            perf_profile: None,
            chat_virtualization_enabled: None,
            cold_swipes_enabled: None,
            codemirror_editor_enabled: None,
            chat_backups: None,
            close_to_tray_on_close: None,
            generation_notifications_enabled: None,
            avatar_persona_original_images_enabled: None,
            dev: None,
            dynamic_theme: None,
            models: None,
            agent: None,
            world_compiler: None,
        }
    }

    #[tokio::test]
    async fn commit_sections_accepts_sillytavern_and_direct_map_persona_shapes_and_rejects_invalid()
    {
        let avatars = Arc::new(RecordingAvatars::default());
        let repo = Arc::new(TestSettingsRepository::default());
        let service = SettingsService::new(
            avatars.clone(),
            repo.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        // 1. SillyTavern projection shape `{ personas, persona_descriptions }`.
        let st_res = service
            .commit_sections(CommitSettingsSectionsRequestDto {
                sections: BTreeMap::from([(
                    "power_user".to_string(),
                    serde_json::json!({"theme": "Dark"}),
                )]),
                expected_section_hashes: BTreeMap::from([(
                    "power_user".to_string(),
                    "hash-1".to_string(),
                )]),
                persona_updates: Some(serde_json::json!({
                    "personas": { "alice.png": "Alice" },
                    "persona_descriptions": { "alice.png": { "description": "ST desc" } }
                })),
            })
            .await
            .expect("ST persona projection shape succeeds");
        assert_eq!(st_res.result, "ok");
        assert!(st_res.persona_errors.is_empty());
        let saved_alice = avatars
            .saved
            .lock()
            .unwrap()
            .get("alice.png")
            .cloned()
            .expect("alice persona saved");
        assert_eq!(saved_alice.name.as_deref(), Some("Alice"));
        assert_eq!(
            saved_alice.description,
            Some(serde_json::json!({ "description": "ST desc" }))
        );

        // 2. Direct Map shape `{ "<avatar>": { name, description } }`.
        let map_res = service
            .commit_sections(CommitSettingsSectionsRequestDto {
                sections: BTreeMap::new(),
                expected_section_hashes: BTreeMap::new(),
                persona_updates: Some(serde_json::json!({
                    "bob.png": { "name": "Bob", "description": "Direct desc" }
                })),
            })
            .await
            .expect("direct map persona shape succeeds");
        assert_eq!(map_res.result, "ok");
        let saved_bob = avatars
            .saved
            .lock()
            .unwrap()
            .get("bob.png")
            .cloned()
            .expect("bob persona saved");
        assert_eq!(saved_bob.name.as_deref(), Some("Bob"));
        assert_eq!(
            saved_bob.description,
            Some(serde_json::json!("Direct desc"))
        );

        // 3. Invalid persona_updates shapes and invalid section payloads must be rejected BEFORE touching the repository.
        let calls_before = repo.commit_sections_calls.load(Ordering::Acquire);
        for invalid in [
            serde_json::json!(["not-an-object"]),
            serde_json::json!("string-shape"),
            serde_json::json!({ "bad.png": "not-a-persona-object" }),
            serde_json::json!({ "bad.png": { "name": 123 } }),
        ] {
            let err = service
                .commit_sections(CommitSettingsSectionsRequestDto {
                    sections: BTreeMap::new(),
                    expected_section_hashes: BTreeMap::new(),
                    persona_updates: Some(invalid.clone()),
                })
                .await
                .expect_err("invalid persona_updates shape must fail");
            assert!(
                matches!(err, ApplicationError::ValidationError(_)),
                "expected ValidationError for {invalid}, got {err:?}"
            );
        }
        assert!(matches!(
            service
                .commit_sections(CommitSettingsSectionsRequestDto {
                    sections: BTreeMap::from([("ui".to_string(), serde_json::json!(["not-obj"]))]),
                    expected_section_hashes: BTreeMap::from([(
                        "ui".to_string(),
                        "hash-1".to_string(),
                    )]),
                    persona_updates: None,
                })
                .await,
            Err(ApplicationError::ValidationError(_))
        ));
        assert!(matches!(
            service
                .commit_sections(CommitSettingsSectionsRequestDto {
                    sections: BTreeMap::from([("ui".to_string(), serde_json::json!({"a": 1}))]),
                    expected_section_hashes: BTreeMap::from([(
                        "ui".to_string(),
                        "   ".to_string()
                    )]),
                    persona_updates: None,
                })
                .await,
            Err(ApplicationError::ValidationError(_))
        ));
        assert_eq!(
            repo.commit_sections_calls.load(Ordering::Acquire),
            calls_before,
            "invalid commit_sections requests must not invoke repository.commit_sections"
        );
    }

    #[tokio::test]
    async fn commit_sections_partial_persona_failure_returns_partial_revision_and_clears_cache() {
        let avatars = Arc::new(RecordingAvatars::default());
        avatars
            .failing_ids
            .lock()
            .unwrap()
            .push("broken.png".to_string());
        let repo = Arc::new(TestSettingsRepository::default());
        *repo.commit_sections_result.lock().unwrap() = Some(
            tt_ports::repositories::settings_repository::SettingsCommitResult {
                revision: tt_domain::models::settings::revision::UserSettingsRevision {
                    hash_algorithm: "sha256".to_string(),
                    settings_hash: "authoritative-rev-99".to_string(),
                },
                section_hashes: BTreeMap::from([("ui".to_string(), "sec-hash-99".to_string())]),
                personas: Personas::new(),
            },
        );
        let service = SettingsService::new(
            avatars.clone(),
            repo.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        // Prime aggregate settings cache and confirm hit.
        let _ = service.get_sillytavern_settings().await.unwrap();
        let _ = service.get_sillytavern_settings().await.unwrap();
        assert_eq!(repo.load_user_settings_calls.load(Ordering::Acquire), 1);

        let res = service
            .commit_sections(CommitSettingsSectionsRequestDto {
                sections: BTreeMap::from([("ui".to_string(), serde_json::json!({"density": 1}))]),
                expected_section_hashes: BTreeMap::from([(
                    "ui".to_string(),
                    "sec-hash-98".to_string(),
                )]),
                persona_updates: Some(serde_json::json!({
                    "ok.png": { "name": "Good" },
                    "broken.png": { "name": "Bad" }
                })),
            })
            .await
            .expect("single persona failure yields partial commit result");

        assert_eq!(res.result, "partial");
        assert_eq!(res.persona_errors.len(), 1);
        assert!(
            res.persona_errors
                .get("broken.png")
                .is_some_and(|e| e.contains("failed to save persona broken.png"))
        );
        assert!(avatars.saved.lock().unwrap().contains_key("ok.png"));
        assert_eq!(
            res.tauritavern_settings_revision,
            UserSettingsRevisionDto {
                hash_algorithm: "sha256".to_string(),
                settings_hash: "authoritative-rev-99".to_string(),
                section_hashes: BTreeMap::from([("ui".to_string(), "sec-hash-99".to_string())]),
            }
        );

        // Aggregate cache must have been invalidated so next read reloads from repository.
        let _ = service.get_sillytavern_settings().await.unwrap();
        assert_eq!(repo.load_user_settings_calls.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn set_request_proxy_validates_before_persisting() {
        let repo = Arc::new(TestSettingsRepository::default());
        let proxy_runtime = Arc::new(TestRequestProxyRuntime {
            applied: StdMutex::new(Vec::new()),
            reject_validation: AtomicBool::new(true),
        });
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repo.clone(),
            proxy_runtime.clone(),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        let err = service
            .set_request_proxy(RequestProxySettings {
                enabled: true,
                url: "not-a-proxy".to_string(),
                ..RequestProxySettings::default()
            })
            .await
            .expect_err("invalid request proxy must be rejected");
        assert!(matches!(err, ApplicationError::ValidationError(_)));
        assert_eq!(
            repo.save_tauritavern_calls.load(Ordering::Acquire),
            0,
            "invalid proxy must not persist settings"
        );
        assert!(proxy_runtime.applied.lock().unwrap().is_empty());

        // When valid, settings are persisted and applied.
        proxy_runtime
            .reject_validation
            .store(false, Ordering::Release);
        service
            .set_request_proxy(RequestProxySettings {
                enabled: true,
                url: "http://127.0.0.1:7890".to_string(),
                ..RequestProxySettings::default()
            })
            .await
            .expect("valid request proxy succeeds");
        assert_eq!(repo.save_tauritavern_calls.load(Ordering::Acquire), 1);
        assert_eq!(
            proxy_runtime.applied.lock().unwrap().as_slice(),
            &["http://127.0.0.1:7890".to_string()]
        );
    }

    #[tokio::test]
    async fn update_tauritavern_settings_rejects_blank_dynamic_theme_wallpaper_and_zero_llm_api_keep()
     {
        let repo = Arc::new(TestSettingsRepository::default());
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repo.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        let cases = [
            UpdateTauriTavernSettingsDto {
                dev: Some(crate::dto::settings_dto::UpdateDevLoggingSettingsDto {
                    frontend_console_capture: None,
                    llm_api_keep: Some(0),
                }),
                ..empty_tauritavern_update()
            },
            UpdateTauriTavernSettingsDto {
                dynamic_theme: Some(crate::dto::settings_dto::UpdateDynamicThemeSettingsDto {
                    enabled: Some(true),
                    day_theme: Some("   ".to_string()),
                    night_theme: Some("Dark".to_string()),
                    wallpaper_enabled: None,
                    day_wallpaper: None,
                    night_wallpaper: None,
                }),
                ..empty_tauritavern_update()
            },
            UpdateTauriTavernSettingsDto {
                dynamic_theme: Some(crate::dto::settings_dto::UpdateDynamicThemeSettingsDto {
                    enabled: Some(true),
                    day_theme: Some("Light".to_string()),
                    night_theme: Some("".to_string()),
                    wallpaper_enabled: None,
                    day_wallpaper: None,
                    night_wallpaper: None,
                }),
                ..empty_tauritavern_update()
            },
            UpdateTauriTavernSettingsDto {
                dynamic_theme: Some(crate::dto::settings_dto::UpdateDynamicThemeSettingsDto {
                    enabled: None,
                    day_theme: None,
                    night_theme: None,
                    wallpaper_enabled: Some(true),
                    day_wallpaper: Some("  ".to_string()),
                    night_wallpaper: Some("night.png".to_string()),
                }),
                ..empty_tauritavern_update()
            },
            UpdateTauriTavernSettingsDto {
                dynamic_theme: Some(crate::dto::settings_dto::UpdateDynamicThemeSettingsDto {
                    enabled: None,
                    day_theme: None,
                    night_theme: None,
                    wallpaper_enabled: Some(true),
                    day_wallpaper: Some("day.png".to_string()),
                    night_wallpaper: Some("\t".to_string()),
                }),
                ..empty_tauritavern_update()
            },
        ];

        for dto in cases {
            let err = service
                .update_tauritavern_settings(dto)
                .await
                .expect_err("invalid settings update must be rejected");
            assert!(matches!(err, ApplicationError::ValidationError(_)));
        }
        assert_eq!(
            repo.save_tauritavern_calls.load(Ordering::Acquire),
            0,
            "rejected updates must never persist"
        );
    }

    #[tokio::test]
    async fn update_tauritavern_settings_applies_world_compiler_updates_and_clears_optional_fields()
    {
        let repo = Arc::new(TestSettingsRepository::default());
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repo.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        let updated = service
            .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                world_compiler: Some(UpdateWorldCompilerSettingsDto {
                    mode: Some(" COMPILER_LLM ".to_string()),
                    auto_vector_index_enabled: Some(false),
                    local_embedding_model: Some(format!(
                        " {} ",
                        LocalEmbeddingModel::HarrierOss270M.id()
                    )),
                    adaptive_retrieval_agent_enabled: Some(false),
                    offline_llm_compile_enabled: Some(false),
                    agent_max_steps: Some(4),
                    agent_max_total_tokens: Some(256_000),
                    agent_timeout_ms: Some(20_000),
                    vector_top_k: Some(64),
                    vector_min_score: Some(0.55),
                    agent_model_override: Some("  claude-3-5-haiku  ".to_string()),
                    embedding_source: Some(
                        tt_domain::models::settings::WorldCompilerEmbeddingSource::Local,
                    ),
                    api: None,
                }),
                ..empty_tauritavern_update()
            })
            .await
            .expect("apply valid world_compiler update");

        assert_eq!(updated.world_compiler.mode.as_deref(), Some("compiler_llm"));
        assert_eq!(updated.world_compiler.effective_mode, "compiler_llm");
        assert!(!updated.world_compiler.mode_inherited_from_legacy);
        assert!(!updated.world_compiler.auto_vector_index_enabled);
        assert_eq!(
            updated.world_compiler.local_embedding_model,
            LocalEmbeddingModel::HarrierOss270M.id()
        );
        assert!(!updated.world_compiler.adaptive_retrieval_agent_enabled);
        assert!(!updated.world_compiler.offline_llm_compile_enabled);
        assert_eq!(updated.world_compiler.agent_max_steps, 4);
        assert_eq!(updated.world_compiler.agent_max_total_tokens, 256_000);
        assert_eq!(updated.world_compiler.agent_timeout_ms, 20_000);
        assert_eq!(updated.world_compiler.vector_top_k, 64);
        assert!((updated.world_compiler.vector_min_score - 0.55).abs() < f32::EPSILON);
        assert_eq!(
            updated.world_compiler.agent_model_override.as_deref(),
            Some("claude-3-5-haiku")
        );

        let cleared = service
            .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                world_compiler: Some(UpdateWorldCompilerSettingsDto {
                    mode: Some("   ".to_string()),
                    agent_model_override: Some("".to_string()),
                    ..Default::default()
                }),
                ..empty_tauritavern_update()
            })
            .await
            .expect("clear optional world_compiler fields");

        assert_eq!(cleared.world_compiler.mode, None);
        assert_eq!(cleared.world_compiler.effective_mode, "legacy");
        assert!(!cleared.world_compiler.mode_inherited_from_legacy);
        assert_eq!(cleared.world_compiler.agent_model_override, None);
        assert_eq!(
            cleared.world_compiler.embedding_source,
            tt_domain::models::settings::WorldCompilerEmbeddingSource::Local
        );
        assert!(!cleared.world_compiler.offline_llm_compile_enabled);
        assert_eq!(
            cleared.world_compiler.local_embedding_model,
            LocalEmbeddingModel::HarrierOss270M.id()
        );
        assert_eq!(cleared.world_compiler.agent_max_steps, 4);
        assert_eq!(cleared.world_compiler.agent_max_total_tokens, 256_000);
        assert_eq!(cleared.world_compiler.agent_timeout_ms, 20_000);
        assert_eq!(cleared.world_compiler.vector_top_k, 64);
        assert_eq!(repo.save_tauritavern_calls.load(Ordering::Acquire), 2);

        let reenabled = service
            .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                world_compiler: Some(UpdateWorldCompilerSettingsDto {
                    offline_llm_compile_enabled: Some(true),
                    ..Default::default()
                }),
                ..empty_tauritavern_update()
            })
            .await
            .expect("re-enable offline_llm_compile_enabled");
        assert!(reenabled.world_compiler.offline_llm_compile_enabled);
        assert_eq!(repo.save_tauritavern_calls.load(Ordering::Acquire), 3);
    }

    #[tokio::test]
    async fn world_compiler_api_reuses_credential_only_on_the_same_normalized_base() {
        let repo = Arc::new(TestSettingsRepository::default());
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repo.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );
        let update_api = |url: &str, id: &str| UpdateTauriTavernSettingsDto {
            world_compiler: Some(UpdateWorldCompilerSettingsDto {
                api: Some(tt_domain::models::settings::WorldCompilerApi {
                    base_url: url.into(),
                    model: " side-model ".into(),
                    secret_id: id.into(),
                    embedding_model: Some(" embed-model ".into()),
                }),
                ..Default::default()
            }),
            ..empty_tauritavern_update()
        };
        service
            .update_tauritavern_settings(update_api("https://side.example/", "key-id"))
            .await
            .unwrap();
        let kept = service
            .update_tauritavern_settings(update_api("https://side.example/v1/", ""))
            .await
            .unwrap();
        let api = kept.world_compiler.api.unwrap();
        assert_eq!(api.secret_id, "key-id");
        assert_eq!(api.embedding_model.as_deref(), Some("embed-model"));
        for bad in [
            "https://other.example/v1",
            "https://side.example/v1?key=oops",
            "https://user:pass@side.example/v1",
        ] {
            assert!(
                service
                    .update_tauritavern_settings(update_api(bad, ""))
                    .await
                    .is_err()
            );
        }
        assert_eq!(repo.save_tauritavern_calls.load(Ordering::Acquire), 2);
        let cleared = service
            .update_tauritavern_settings(update_api("", ""))
            .await
            .unwrap();
        assert_eq!(cleared.world_compiler.api, None);
    }

    #[tokio::test]
    async fn world_compiler_mode_inherits_legacy_settings_until_explicitly_overridden() {
        let repo = Arc::new(TestSettingsRepository::default());
        *repo.user_settings.lock().unwrap() = JsonDocument::from_serialize(&serde_json::json!({
            "world_info_settings": {
                "world_info_compiler_mode": "compiler_llm"
            }
        }))
        .expect("serialize legacy settings");

        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repo.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        // 1. Native `mode` is None while legacy settings.json specifies `compiler_llm`.
        let inherited = service
            .get_tauritavern_settings()
            .await
            .expect("get settings with inherited legacy compiler_llm");
        assert_eq!(inherited.world_compiler.mode, None);
        assert_eq!(inherited.world_compiler.effective_mode, "compiler_llm");
        assert!(inherited.world_compiler.mode_inherited_from_legacy);
        assert!(inherited.world_compiler.offline_llm_compile_enabled);
        assert_eq!(inherited.world_compiler.agent_max_steps, 3);
        assert_eq!(inherited.world_compiler.agent_max_total_tokens, 32_000);
        assert_eq!(inherited.world_compiler.agent_timeout_ms, 12_000);

        // 2. Saving explicit `legacy` persists `Some("legacy")` and clears legacy inheritance.
        let overridden = service
            .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                world_compiler: Some(UpdateWorldCompilerSettingsDto {
                    mode: Some("legacy".to_string()),
                    ..Default::default()
                }),
                ..empty_tauritavern_update()
            })
            .await
            .expect("explicit legacy override succeeds");
        assert_eq!(overridden.world_compiler.mode.as_deref(), Some("legacy"));
        assert_eq!(overridden.world_compiler.effective_mode, "legacy");
        assert!(!overridden.world_compiler.mode_inherited_from_legacy);

        let reloaded = service
            .get_tauritavern_settings()
            .await
            .expect("reload after explicit legacy override");
        assert_eq!(reloaded.world_compiler.mode.as_deref(), Some("legacy"));
        assert_eq!(reloaded.world_compiler.effective_mode, "legacy");
        assert!(!reloaded.world_compiler.mode_inherited_from_legacy);

        // 3. Clearing native `mode` back to None re-exposes legacy inheritance.
        let cleared = service
            .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                world_compiler: Some(UpdateWorldCompilerSettingsDto {
                    mode: Some("   ".to_string()),
                    ..Default::default()
                }),
                ..empty_tauritavern_update()
            })
            .await
            .expect("clearing native mode restores legacy fallback");
        assert_eq!(cleared.world_compiler.mode, None);
        assert_eq!(cleared.world_compiler.effective_mode, "compiler_llm");
        assert!(cleared.world_compiler.mode_inherited_from_legacy);

        // 4. Flat legacy `compiler_local` also reports inheritance; explicit legacy `"legacy"`
        //    or unavailable shared user settings do not flag inheritance.
        *repo.user_settings.lock().unwrap() = JsonDocument::from_serialize(&serde_json::json!({
            "world_info_compiler_mode": "compiler_local"
        }))
        .expect("serialize flat legacy compiler_local");
        let flat_local = service
            .get_tauritavern_settings()
            .await
            .expect("get flat legacy compiler_local");
        assert_eq!(flat_local.world_compiler.mode, None);
        assert_eq!(flat_local.world_compiler.effective_mode, "compiler_local");
        assert!(flat_local.world_compiler.mode_inherited_from_legacy);

        *repo.user_settings.lock().unwrap() = JsonDocument::from_serialize(&serde_json::json!({
            "world_info_compiler_mode": "legacy"
        }))
        .expect("serialize legacy mode=legacy");
        let legacy_explicit = service
            .get_tauritavern_settings()
            .await
            .expect("get legacy mode=legacy");
        assert_eq!(legacy_explicit.world_compiler.mode, None);
        assert_eq!(legacy_explicit.world_compiler.effective_mode, "legacy");
        assert!(!legacy_explicit.world_compiler.mode_inherited_from_legacy);

        repo.fail_user_settings_load.store(true, Ordering::Release);
        let fallback = service
            .get_tauritavern_settings()
            .await
            .expect("gracefully falls back when shared user settings cannot be loaded");
        assert_eq!(fallback.world_compiler.mode, None);
        assert_eq!(fallback.world_compiler.effective_mode, "legacy");
        assert!(!fallback.world_compiler.mode_inherited_from_legacy);
    }

    #[tokio::test]
    async fn update_tauritavern_settings_rejects_invalid_world_compiler_values() {
        let repo = Arc::new(TestSettingsRepository::default());
        let service = SettingsService::new(
            Arc::new(TestAvatars),
            repo.clone(),
            Arc::new(TestRequestProxyRuntime::default()),
            Arc::new(TestChatBackupRuntime::default()),
            Arc::new(GenerationRuntime::new(None, true)),
        );

        let cases = [
            UpdateWorldCompilerSettingsDto {
                mode: Some("unknown_mode".to_string()),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                local_embedding_model: Some("unknown/embedding-model".to_string()),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                local_embedding_model: Some("   ".to_string()),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                agent_max_steps: Some(0),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                agent_max_steps: Some(5),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                agent_max_total_tokens: Some(1_999),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                agent_timeout_ms: Some(1_999),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                agent_timeout_ms: Some(60_001),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                vector_top_k: Some(7),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                vector_top_k: Some(129),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                vector_min_score: Some(0.09),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                vector_min_score: Some(0.91),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                vector_min_score: Some(f32::NAN),
                ..Default::default()
            },
            UpdateWorldCompilerSettingsDto {
                vector_min_score: Some(f32::INFINITY),
                ..Default::default()
            },
        ];

        for world_compiler in cases {
            let err = service
                .update_tauritavern_settings(UpdateTauriTavernSettingsDto {
                    world_compiler: Some(world_compiler.clone()),
                    ..empty_tauritavern_update()
                })
                .await
                .expect_err("invalid world_compiler update must be rejected");
            assert!(
                matches!(err, ApplicationError::ValidationError(_)),
                "expected ValidationError for {world_compiler:?}, got {err:?}"
            );
        }

        assert_eq!(
            repo.save_tauritavern_calls.load(Ordering::Acquire),
            0,
            "rejected world_compiler updates must never persist"
        );
    }

    #[derive(Default)]
    struct TestChatBackupRuntime {
        applied: StdMutex<Vec<ChatBackupSettings>>,
        reconciliation_calls: AtomicUsize,
        fail_reconciliation: AtomicBool,
        fail_stats: AtomicBool,
    }

    #[async_trait]
    impl ChatBackupRuntime for TestChatBackupRuntime {
        async fn apply_chat_backup_settings(
            &self,
            settings: ChatBackupSettings,
        ) -> Result<(), DomainError> {
            self.applied.lock().unwrap().push(settings);
            Ok(())
        }

        async fn reconcile_chat_backups(&self) -> Result<(), DomainError> {
            self.reconciliation_calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_reconciliation.load(Ordering::Acquire) {
                Err(DomainError::InternalError(
                    "simulated cleanup failure".into(),
                ))
            } else {
                Ok(())
            }
        }

        async fn get_chat_backup_storage_stats(
            &self,
        ) -> Result<Option<ChatBackupStorageStats>, DomainError> {
            if self.fail_stats.load(Ordering::Acquire) {
                Err(DomainError::InvalidData(
                    "simulated backup stats failure".into(),
                ))
            } else {
                Ok(None)
            }
        }
    }
}
