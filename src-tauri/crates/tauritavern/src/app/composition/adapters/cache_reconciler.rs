use std::sync::Arc;

use async_trait::async_trait;

use tt_adapter_storage_core::sqlite::{SqliteLibrary, now_epoch_ms};
use tt_application::services::character_service::CharacterService;
use tt_application::services::chat_history_coordinator::ChatHistoryCoordinator;
use tt_application::services::mcp_service::McpService;
use tt_application::services::settings_service::SettingsService;
use tt_application::services::world_compiler_service::WorldCompilerService;
use tt_contracts::sync::SyncAppliedEvent;
use tt_domain::errors::DomainError;
use tt_ports::sync::{DataChangeReconciler, SyncHostEvents};

pub(in crate::app) struct ServiceCacheReconciler {
    pub(in crate::app) sqlite_library: Arc<SqliteLibrary>,
    pub(in crate::app) character_service: Arc<CharacterService>,
    pub(in crate::app) settings_service: Arc<SettingsService>,
    pub(in crate::app) mcp_service: Arc<McpService>,
    pub(in crate::app) chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    pub(in crate::app) world_compiler_service: Option<Arc<WorldCompilerService>>,
    pub(in crate::app) sync_host_events: Option<Arc<dyn SyncHostEvents>>,
}

impl ServiceCacheReconciler {
    async fn reconcile_inner(
        &self,
        reason: &str,
        dataset_ids: &[String],
        all_datasets: bool,
    ) -> Result<(), DomainError> {
        tracing::info!(
            reason = reason,
            dataset_count = dataset_ids.len(),
            all_datasets = all_datasets,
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
        if let Some(world_compiler) = &self.world_compiler_service {
            world_compiler.invalidate_after_external_sync();
        }

        self.character_service.clear_cache().await?;
        self.settings_service.reload().await?;

        if let Some(events) = &self.sync_host_events {
            events.publish_sync_applied(SyncAppliedEvent::from_reconcile(
                reason,
                dataset_ids,
                all_datasets,
                now_epoch_ms(),
            ));
        }

        Ok(())
    }
}

#[async_trait]
impl DataChangeReconciler for ServiceCacheReconciler {
    async fn reconcile(&self, reason: &str) -> Result<(), DomainError> {
        self.reconcile_inner(reason, &[], true).await
    }

    async fn reconcile_datasets(
        &self,
        reason: &str,
        dataset_ids: &[String],
    ) -> Result<(), DomainError> {
        self.reconcile_inner(reason, dataset_ids, dataset_ids.is_empty())
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio::sync::Mutex;

    use super::*;
    use tt_adapter_http::HttpClientPool;
    use tt_adapter_mcp::RmcpMcpGateway;
    use tt_adapter_media::{FileAvatarRepository, MediaAvatarImageProcessor};
    use tt_adapter_storage_core::file_system::DataDirectory;
    use tt_adapter_storage_core::sqlite::migration::sha256_hex;
    use tt_adapter_storage_core::sqlite::rusqlite::params;
    use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error};
    use tt_adapter_storage_core::{
        SqliteChatRepository, SqliteMcpServerRepository, SqliteSettingsRepository,
    };
    use tt_adapter_storage_userdata::{
        SqliteAgentRepository, SqliteCharacterRepository, SqliteWorldInfoRepository,
    };
    use tt_application::errors::ApplicationError;
    use tt_application::services::agent_workspace_lifecycle_service::{
        AgentRunActivity, AgentWorkspaceLifecycleService,
    };
    use tt_application::services::generation_runtime::GenerationRuntime;
    use tt_domain::json_document::JsonDocument;
    use tt_domain::models::settings::{ChatBackupSettings, TauriTavernSettings};
    use tt_ports::repositories::agent_workspace_lifecycle_repository::AgentWorkspaceLifecycleRepository;

    struct NoActiveAgentRuns;

    #[async_trait]
    impl AgentRunActivity for NoActiveAgentRuns {
        async fn active_run_ids(&self) -> Result<Vec<String>, ApplicationError> {
            Ok(Vec::new())
        }

        async fn active_run_ids_for_workspace(
            &self,
            _workspace_id: &str,
        ) -> Result<Vec<String>, ApplicationError> {
            Ok(Vec::new())
        }
    }

    fn build_test_reconciler(
        data_root: &Path,
        reopen_target_library: Arc<SqliteLibrary>,
        repo_library: Arc<SqliteLibrary>,
    ) -> ServiceCacheReconciler {
        let data_dir = DataDirectory::new(data_root.to_path_buf());
        let chat_repo = Arc::new(SqliteChatRepository::new(
            Arc::clone(&repo_library),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let char_repo = Arc::new(SqliteCharacterRepository::new(
            Arc::clone(&repo_library),
            data_dir.characters().to_path_buf(),
            data_dir.default_user().join("user").join("images"),
            data_dir.default_avatar().to_path_buf(),
            Arc::new(MediaAvatarImageProcessor),
        ));
        let world_repo = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&repo_library),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let settings_repo = Arc::new(SqliteSettingsRepository::new(
            Arc::clone(&repo_library),
            data_dir.default_user().to_path_buf(),
            JsonDocument::parse(b"{}").expect("valid empty default settings"),
            TauriTavernSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let mcp_repo = Arc::new(SqliteMcpServerRepository::new(Arc::clone(&repo_library)));
        let http_pool = Arc::new(HttpClientPool::new("tauritavern-cache-reconciler-test"));
        let agent_repo = Arc::new(SqliteAgentRepository::new(
            Arc::clone(&repo_library),
            data_root.join("_tauritavern/agent-workspaces"),
        ));
        let lifecycle_repo: Arc<dyn AgentWorkspaceLifecycleRepository> = agent_repo;
        let lifecycle_service = Arc::new(AgentWorkspaceLifecycleService::new(
            lifecycle_repo,
            Arc::new(NoActiveAgentRuns),
            Arc::new(Mutex::new(())),
        ));
        let coordinator = Arc::new(ChatHistoryCoordinator::new(
            chat_repo.clone(),
            chat_repo.clone(),
        ));

        ServiceCacheReconciler {
            sqlite_library: reopen_target_library,
            character_service: Arc::new(CharacterService::new(
                char_repo,
                chat_repo.clone(),
                world_repo,
                lifecycle_service,
                coordinator.clone(),
            )),
            settings_service: Arc::new(SettingsService::new(
                Arc::new(FileAvatarRepository::new(
                    data_dir.default_user().join("User Avatars"),
                )),
                settings_repo,
                http_pool.clone(),
                chat_repo,
                Arc::new(GenerationRuntime::new(None, false)),
            )),
            mcp_service: Arc::new(McpService::new(
                mcp_repo,
                Arc::new(RmcpMcpGateway::new(http_pool)),
                false,
            )),
            chat_history_coordinator: coordinator,
            world_compiler_service: None,
            sync_host_events: None,
        }
    }

    fn write_core_section_keeping_signature(
        library: &SqliteLibrary,
        raw_json: &str,
        fixed_sha: &str,
    ) {
        library
            .with_tx(|tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO settings_sections (section, raw_json, sha256, updated_at_ms)
                     VALUES ('core', ?1, ?2, 10000)",
                    params![raw_json, fixed_sha],
                )
                .map_err(|e| map_sqlite_error("update core settings_section", e))?;
                Ok(())
            })
            .expect("update core section");
    }

    #[tokio::test]
    async fn reconcile_skips_reopen_for_selective_sync_even_when_quarantined_and_refreshes_caches()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let probe_root = temp.path().join("probe");
        let backing_root = temp.path().join("backing");
        std::fs::create_dir_all(probe_root.join("default-user")).unwrap();
        std::fs::create_dir_all(backing_root.join("default-user")).unwrap();

        let probe_lib = SqliteLibrary::open(&probe_root).expect("open probe sqlite");
        let backing_lib = SqliteLibrary::open(&backing_root).expect("open backing sqlite");

        let fixed_sha = sha256_hex(b"fixed-sig");
        write_core_section_keeping_signature(
            &backing_lib,
            r#"{"reconcile_marker":"v1"}"#,
            &fixed_sha,
        );

        let reconciler = build_test_reconciler(
            &backing_root,
            Arc::clone(&probe_lib),
            Arc::clone(&backing_lib),
        );

        // First call initializes missing default settings sections; second call caches the
        // steady-state aggregate signature with v1.
        let _ = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("initialize default settings sections");
        let cached_v1 = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("warm settings cache");
        assert!(String::from_utf8_lossy(&cached_v1.bytes).contains("v1"));

        // Quarantine `probe_lib`: any call to `reopen_and_verify()` MUST fail fast with "probe".
        probe_lib.quarantine_writes("probe");

        // Mutate backing SQLite keeping signature identical so only explicit cache clear refreshes it.
        write_core_section_keeping_signature(
            &backing_lib,
            r#"{"reconcile_marker":"v2-tt-sync"}"#,
            &fixed_sha,
        );
        let still_cached = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("read stale cache before reconcile");
        assert!(String::from_utf8_lossy(&still_cached.bytes).contains("v1"));

        // `tt_sync_pull` MUST skip `reopen_and_verify` (succeeds despite quarantine) AND refresh cache.
        reconciler
            .reconcile("tt_sync_pull")
            .await
            .expect("tt_sync_pull must skip reopen_and_verify");
        let after_tt_sync = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("read refreshed cache after tt_sync_pull");
        assert!(String::from_utf8_lossy(&after_tt_sync.bytes).contains("v2-tt-sync"));

        // `lan_sync` MUST likewise skip `reopen_and_verify` AND refresh cache.
        write_core_section_keeping_signature(
            &backing_lib,
            r#"{"reconcile_marker":"v3-lan-sync"}"#,
            &fixed_sha,
        );
        let still_cached_v2 = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("read stale v2 cache before lan_sync reconcile");
        assert!(String::from_utf8_lossy(&still_cached_v2.bytes).contains("v2-tt-sync"));
        reconciler
            .reconcile("lan_sync")
            .await
            .expect("lan_sync must skip reopen_and_verify");
        let after_lan_sync = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("read refreshed cache after lan_sync");
        assert!(String::from_utf8_lossy(&after_lan_sync.bytes).contains("v3-lan-sync"));

        // `import` MUST call `reopen_and_verify`, failing fast because `probe_lib` is quarantined.
        let import_err = reconciler
            .reconcile("import")
            .await
            .expect_err("import must call reopen_and_verify and fail when quarantined");
        let msg = import_err.to_string();
        assert!(
            msg.contains("write-quarantined") && msg.contains("probe"),
            "expected quarantine error from reopen_and_verify, got: {msg}"
        );
    }

    #[tokio::test]
    async fn reconcile_import_reopens_closed_connections_and_increments_reopen_epoch() {
        let temp = tempfile::tempdir().expect("tempdir");
        let data_root = temp.path().join("node");
        std::fs::create_dir_all(data_root.join("default-user")).unwrap();

        let library = SqliteLibrary::open(&data_root).expect("open sqlite");
        let fixed_sha = sha256_hex(b"fixed-sig-epoch");
        write_core_section_keeping_signature(&library, r#"{"epoch_marker":"initial"}"#, &fixed_sha);

        let reconciler =
            build_test_reconciler(&data_root, Arc::clone(&library), Arc::clone(&library));

        let initial = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("warm settings cache");
        assert!(String::from_utf8_lossy(&initial.bytes).contains("initial"));

        let live_epoch = library.reopen_epoch();
        write_core_section_keeping_signature(
            &library,
            r#"{"epoch_marker":"after-selective-sync"}"#,
            &fixed_sha,
        );
        reconciler
            .reconcile("tt_sync_pull")
            .await
            .expect("tt_sync_pull reconcile");
        reconciler
            .reconcile("lan_sync")
            .await
            .expect("lan_sync reconcile");
        assert_eq!(
            library.reopen_epoch(),
            live_epoch,
            "selective sync reconcile must keep live SQLite connections open"
        );
        let after_sync = reconciler
            .settings_service
            .get_sillytavern_settings()
            .await
            .expect("read refreshed cache");
        assert!(String::from_utf8_lossy(&after_sync.bytes).contains("after-selective-sync"));

        // Archive import closes all connections before replacing library.db, then calls reconcile("import").
        library
            .close_all_connections()
            .expect("close all sqlite connections");
        let closed_epoch = library.reopen_epoch();
        assert_eq!(closed_epoch, live_epoch + 1);

        reconciler
            .reconcile("import")
            .await
            .expect("import reconcile must reopen and verify");
        assert_eq!(
            library.reopen_epoch(),
            closed_epoch + 1,
            "reconcile(\"import\") must call reopen_and_verify and increment reopen_epoch"
        );
    }

    #[tokio::test]
    async fn reconcile_emits_sync_applied_event_with_exact_scopes_only_on_success() {
        use std::sync::Mutex as StdMutex;
        use tt_contracts::lan_discovery::LanDiscoveredDevice;
        use tt_contracts::sync::SyncJobEvent;
        use tt_contracts::sync_automation::{SyncAutomationStatus, SyncAutomationToastEvent};

        struct RecordingEvents(StdMutex<Vec<SyncAppliedEvent>>);

        #[async_trait]
        impl SyncHostEvents for RecordingEvents {
            fn publish_sync_job(&self, _: SyncJobEvent) {}
            fn publish_automation_status(&self, _: SyncAutomationStatus) {}
            fn publish_automation_toast(&self, _: SyncAutomationToastEvent) {}
            fn report_lan_server_error(&self, _: String) {}
            fn pairing_completed(&self) {}
            async fn set_lan_discovery_enabled(&self, _: bool) -> Result<(), DomainError> {
                Ok(())
            }
            fn publish_lan_devices_changed(&self, _: Vec<LanDiscoveredDevice>) {}
            fn publish_sync_applied(&self, event: SyncAppliedEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let probe_root = temp.path().join("probe");
        let backing_root = temp.path().join("backing");
        std::fs::create_dir_all(probe_root.join("default-user")).unwrap();
        std::fs::create_dir_all(backing_root.join("default-user")).unwrap();

        let probe_lib = SqliteLibrary::open(&probe_root).expect("open probe");
        let backing_lib = SqliteLibrary::open(&backing_root).expect("open backing");
        let recorded = Arc::new(RecordingEvents(StdMutex::new(Vec::new())));

        let mut reconciler = build_test_reconciler(
            &backing_root,
            Arc::clone(&probe_lib),
            Arc::clone(&backing_lib),
        );
        reconciler.sync_host_events = Some(recorded.clone());

        reconciler
            .reconcile_datasets("tt_sync_pull", &["chat.character.history".to_string()])
            .await
            .expect("selective reconcile succeeds");
        reconciler
            .reconcile("import")
            .await
            .expect("full import reconcile succeeds");

        // Failed reconcile (quarantined DB on `import`) MUST NOT emit a false `sync:applied` event!
        probe_lib.quarantine_writes("probe-failure");
        assert!(reconciler.reconcile("import").await.is_err());

        let events = recorded.0.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].reason, "tt_sync_pull");
        assert!(!events[0].all_datasets);
        assert_eq!(events[0].scopes, vec!["chats"]);
        assert_eq!(events[0].dataset_ids, vec!["chat.character.history"]);

        assert_eq!(events[1].reason, "import");
        assert!(events[1].all_datasets);
        assert!(events[1].scopes.contains(&"settings".to_string()));
        assert!(events[1].scopes.contains(&"chats".to_string()));
        assert!(events[1].scopes.contains(&"characters".to_string()));
    }

    #[tokio::test]
    async fn reconcile_invalidates_world_compiler_runtime_caches_and_embedding_route() {
        use tt_adapter_storage_userdata::SqliteWorldCompilerRepository;

        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("data");
        std::fs::create_dir_all(root.join("default-user")).unwrap();

        let library = SqliteLibrary::open(&root).expect("open sqlite");
        let wi_repo = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&library),
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let compiler_repo = Arc::new(SqliteWorldCompilerRepository::new(Arc::clone(&library)));
        let world_compiler = Arc::new(WorldCompilerService::new(wi_repo, compiler_repo));

        let mut reconciler =
            build_test_reconciler(&root, Arc::clone(&library), Arc::clone(&library));
        reconciler.world_compiler_service = Some(Arc::clone(&world_compiler));

        reconciler
            .reconcile_datasets("tt_sync_pull", &["world_info".to_string()])
            .await
            .expect("reconcile with wired world_compiler_service succeeds");
        assert_eq!(
            world_compiler
                .turn_memory_diagnostics_snapshot()
                .active_sessions,
            0
        );
    }
}
