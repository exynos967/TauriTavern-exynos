use std::sync::Arc;

use async_trait::async_trait;

use tt_adapter_storage_core::sqlite::SqliteLibrary;
use tt_application::services::character_service::CharacterService;
use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
use tt_application::services::mcp_service::McpService;
use tt_application::services::settings_service::SettingsService;
use tt_domain::errors::DomainError;
use tt_ports::sync::DataChangeReconciler;

pub(in crate::app) struct ServiceCacheReconciler {
    pub(in crate::app) sqlite_library: Arc<SqliteLibrary>,
    pub(in crate::app) character_service: Arc<CharacterService>,
    pub(in crate::app) settings_service: Arc<SettingsService>,
    pub(in crate::app) mcp_service: Arc<McpService>,
    pub(in crate::app) chat_history_coordinator: Arc<ChatHistoryCoordinator>,
}

#[async_trait]
impl DataChangeReconciler for ServiceCacheReconciler {
    async fn reconcile(&self, reason: &str) -> Result<(), DomainError> {
        tracing::info!(
            reason = reason,
            "Refreshing SQLite state and runtime caches after external data change"
        );

        // Selective sync (`tt_sync_pull` / `lan_sync`) mutates SQLite strictly through
        // transactional `SqliteSyncProjection::apply_mutations` and never swaps `library.db`
        // on disk, so a full-database `PRAGMA quick_check` scan is unnecessary overhead.
        // Archive imports and other file-level replacements still run `reopen_and_verify`.
        if !matches!(reason, "tt_sync_pull" | "lan_sync") {
            let library = Arc::clone(&self.sqlite_library);
            tokio::task::spawn_blocking(move || library.reopen_and_verify())
                .await
                .map_err(|error| {
                    DomainError::InternalError(format!("SQLite reconcile task failed: {error}"))
                })??;
        }

        self.chat_history_coordinator.invalidate_all_pending().await;
        self.mcp_service.clear_catalog_memory();

        self.character_service.clear_cache().await?;
        self.settings_service.reload().await?;

        Ok(())
    }
}
