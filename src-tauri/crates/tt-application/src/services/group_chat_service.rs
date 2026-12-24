use std::path::Path;
use std::sync::Arc;

use serde_json::value::RawValue;

use crate::dto::chat_dto::{
    ChatSearchResultDto, DeleteGroupChatDto, ImportGroupChatDto, RenameGroupChatDto,
    RestoreGroupChatBackupDto,
};
use crate::dto::chat_history_dto::ChatHistoryLocator;
use crate::errors::ApplicationError;
use crate::services::agent_workspace_lifecycle_service::AgentWorkspaceLifecycleService;
use crate::services::chat_file_validation::validate_chat_file_name;
use crate::services::chat_history_coordinator::ChatHistoryCoordinator;
use tt_ports::repositories::chat_types::{
    ChatMessageSearchHit, ChatMessageSearchQuery, ChatPayloadChunk, ChatPayloadCursor,
    ChatPayloadTail, FindLastMessageQuery, LocatedChatMessage, PinnedGroupChat,
};
use tt_ports::repositories::group_chat_repository::GroupChatRepository;

/// Service for managing group chats (JSONL payloads).
pub struct GroupChatService {
    group_chat_repository: Arc<dyn GroupChatRepository>,
    agent_workspace_lifecycle_service: Arc<AgentWorkspaceLifecycleService>,
    chat_history_coordinator: Arc<ChatHistoryCoordinator>,
}

impl GroupChatService {
    pub fn new(
        group_chat_repository: Arc<dyn GroupChatRepository>,
        agent_workspace_lifecycle_service: Arc<AgentWorkspaceLifecycleService>,
        chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    ) -> Self {
        Self {
            group_chat_repository,
            agent_workspace_lifecycle_service,
            chat_history_coordinator,
        }
    }

    /// List group chat summaries without loading full chat payloads.
    pub async fn list_group_chat_summaries(
        &self,
        chat_ids: Option<&[String]>,
        include_metadata: bool,
    ) -> Result<Vec<ChatSearchResultDto>, ApplicationError> {
        let results = self
            .group_chat_repository
            .list_group_chat_summaries(chat_ids, include_metadata)
            .await?;

        Ok(results)
    }

    /// List recent group chat summaries without full summary scan.
    pub async fn list_recent_group_chat_summaries(
        &self,
        chat_ids: Option<&[String]>,
        include_metadata: bool,
        max_entries: usize,
        pinned: &[PinnedGroupChat],
    ) -> Result<Vec<ChatSearchResultDto>, ApplicationError> {
        let results = self
            .group_chat_repository
            .list_recent_group_chat_summaries(chat_ids, include_metadata, max_entries, pinned)
            .await?;

        Ok(results)
    }

    /// Search group chats with optional chat ID filtering.
    pub async fn search_group_chats(
        &self,
        query: &str,
        chat_ids: Option<&[String]>,
    ) -> Result<Vec<ChatSearchResultDto>, ApplicationError> {
        let results = self
            .group_chat_repository
            .search_group_chats(query, chat_ids)
            .await?;

        Ok(results)
    }

    pub async fn get_group_chat_summary(
        &self,
        chat_id: &str,
        include_metadata: bool,
    ) -> Result<ChatSearchResultDto, ApplicationError> {
        Ok(self
            .group_chat_repository
            .get_group_chat_summary(chat_id, include_metadata)
            .await?)
    }

    pub async fn get_group_chat_metadata(
        &self,
        chat_id: &str,
    ) -> Result<Box<RawValue>, ApplicationError> {
        Ok(self
            .group_chat_repository
            .get_group_chat_metadata(chat_id)
            .await?)
    }

    pub async fn get_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
    ) -> Result<Box<RawValue>, ApplicationError> {
        Ok(self
            .group_chat_repository
            .get_group_chat_store_json(chat_id, namespace, key)
            .await?)
    }

    pub async fn set_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), ApplicationError> {
        self.group_chat_repository
            .set_group_chat_store_json(chat_id, namespace, key, value_json)
            .await?;
        Ok(())
    }

    pub async fn update_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), ApplicationError> {
        self.group_chat_repository
            .update_group_chat_store_json(chat_id, namespace, key, value_json)
            .await?;
        Ok(())
    }

    pub async fn rename_group_chat_store_key(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
        new_key: &str,
    ) -> Result<(), ApplicationError> {
        self.group_chat_repository
            .rename_group_chat_store_key(chat_id, namespace, key, new_key)
            .await?;
        Ok(())
    }

    pub async fn delete_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
    ) -> Result<(), ApplicationError> {
        self.group_chat_repository
            .delete_group_chat_store_json(chat_id, namespace, key)
            .await?;
        Ok(())
    }

    pub async fn list_group_chat_store_keys(
        &self,
        chat_id: &str,
        namespace: &str,
    ) -> Result<Vec<String>, ApplicationError> {
        Ok(self
            .group_chat_repository
            .list_group_chat_store_keys(chat_id, namespace)
            .await?)
    }

    pub async fn find_last_group_chat_message(
        &self,
        chat_id: &str,
        query: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, ApplicationError> {
        Ok(self
            .group_chat_repository
            .find_last_group_chat_message(chat_id, query)
            .await?)
    }

    pub async fn search_group_chat_messages(
        &self,
        chat_id: &str,
        query: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, ApplicationError> {
        Ok(self
            .group_chat_repository
            .search_group_chat_messages(chat_id, query)
            .await?)
    }

    /// Get the tail window for a group chat JSONL payload.
    pub async fn get_group_chat_payload_tail_lines(
        &self,
        chat_id: &str,
        max_lines: usize,
    ) -> Result<ChatPayloadTail, ApplicationError> {
        self.group_chat_repository
            .get_group_chat_payload_tail_lines(chat_id, max_lines)
            .await
            .map_err(Into::into)
    }

    /// Get JSONL lines before the current group chat window cursor.
    pub async fn get_group_chat_payload_before_lines(
        &self,
        chat_id: &str,
        cursor: ChatPayloadCursor,
        max_lines: usize,
    ) -> Result<ChatPayloadChunk, ApplicationError> {
        self.group_chat_repository
            .get_group_chat_payload_before_lines(chat_id, cursor, max_lines)
            .await
            .map_err(Into::into)
    }

    /// Get multiple windows of JSONL lines before the current group chat window cursor.
    ///
    /// This is equivalent to calling `get_group_chat_payload_before_lines` repeatedly, but returns
    /// multiple pages in one IPC round-trip.
    pub async fn get_group_chat_payload_before_pages_lines(
        &self,
        chat_id: &str,
        cursor: ChatPayloadCursor,
        max_lines: usize,
        max_pages: usize,
    ) -> Result<Vec<ChatPayloadChunk>, ApplicationError> {
        if max_lines == 0 || max_pages == 0 {
            return Err(ApplicationError::ValidationError(
                "max_lines and max_pages must be greater than 0".to_string(),
            ));
        }

        let mut pages = Vec::with_capacity(max_pages);
        let mut next_cursor = cursor;

        for _ in 0..max_pages {
            let page = self
                .group_chat_repository
                .get_group_chat_payload_before_lines(chat_id, next_cursor, max_lines)
                .await?;

            next_cursor = page.cursor;
            let done = page.lines.is_empty() || !page.has_more_before;
            pages.push(page);

            if done {
                break;
            }
        }

        Ok(pages)
    }

    /// Delete a group chat payload file.
    pub async fn delete_group_chat(&self, dto: DeleteGroupChatDto) -> Result<(), ApplicationError> {
        validate_chat_file_name(&dto.id, "Group chat id")?;
        let _run_guard = self
            .agent_workspace_lifecycle_service
            .lock_run_lifecycle()
            .await;

        let target = AgentWorkspaceLifecycleService::group_target(&dto.id)?;
        self.agent_workspace_lifecycle_service
            .ensure_chat_workspace_inactive(&target)
            .await?;

        self.group_chat_repository
            .delete_group_chat_payload(&dto.id)
            .await?;
        self.chat_history_coordinator
            .invalidate(&group_locator(&dto.id))
            .await;
        self.agent_workspace_lifecycle_service
            .delete_chat_workspace_locked(&target)
            .await?;
        Ok(())
    }

    /// Rename a group chat payload file.
    pub async fn rename_group_chat(
        &self,
        dto: RenameGroupChatDto,
    ) -> Result<String, ApplicationError> {
        validate_chat_file_name(&dto.old_file_name, "Old group chat file name")?;
        validate_chat_file_name(&dto.new_file_name, "New group chat file name")?;

        let committed_file_name = self
            .group_chat_repository
            .rename_group_chat_payload(&dto.old_file_name, &dto.new_file_name)
            .await?;
        self.chat_history_coordinator
            .invalidate(&group_locator(&dto.old_file_name))
            .await;
        self.chat_history_coordinator
            .invalidate(&group_locator(&committed_file_name))
            .await;
        Ok(committed_file_name)
    }

    /// Import a group chat payload and return the created chat id.
    pub async fn import_group_chat(
        &self,
        dto: ImportGroupChatDto,
    ) -> Result<String, ApplicationError> {
        self.group_chat_repository
            .import_group_chat_payload(Path::new(&dto.file_path))
            .await
            .map_err(Into::into)
    }

    /// Restore a group chat directly from a history backup.
    pub async fn restore_group_chat_backup(
        &self,
        dto: RestoreGroupChatBackupDto,
    ) -> Result<String, ApplicationError> {
        if dto.backup_name.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "Backup file name cannot be empty".to_string(),
            ));
        }

        self.group_chat_repository
            .restore_group_chat_backup(&dto.backup_name)
            .await
            .map_err(Into::into)
    }
}

fn group_locator(chat_id: &str) -> ChatHistoryLocator {
    ChatHistoryLocator::Group {
        chat_id: chat_id.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::Value;
    use tokio::sync::{Mutex, Notify};
    use tokio_util::sync::CancellationToken;
    use tt_domain::errors::DomainError;
    use tt_ports::repositories::agent_workspace_lifecycle_repository::{
        AgentChatWorkspaceDeletion, AgentPersistentStatePrune, AgentPersistentStatePruneRequest,
        AgentWorkspaceLifecycleRepository,
    };
    use tt_ports::repositories::chat_repository::{ChatRepository, ChatSearchResult};
    use tt_ports::repositories::chat_types::ChatMessagesReadResult;

    use crate::dto::chat_history_dto::CurrentCommitReason;
    use crate::services::agent_identity::workspace_id_for_stable_chat_id;
    use crate::test_support::StaticRunActivity;

    #[derive(Default)]
    struct InMemoryGroupChatRepo {
        deleted_ids: StdMutex<Vec<String>>,
        auto_backups: StdMutex<Vec<String>>,
        backup_notified: Notify,
        rename_suffix: Option<String>,
    }

    #[async_trait]
    impl GroupChatRepository for InMemoryGroupChatRepo {
        async fn list_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn list_recent_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
            _: usize,
            _: &[PinnedGroupChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn search_group_chats(
            &self,
            _: &str,
            _: Option<&[String]>,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_payload_tail_lines(
            &self,
            _: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_payload_before_lines(
            &self,
            _: &str,
            _: ChatPayloadCursor,
            _: usize,
        ) -> Result<ChatPayloadChunk, DomainError> {
            unimplemented!()
        }
        async fn backup_group_chat_automatic(&self, chat_id: &str) -> Result<(), DomainError> {
            self.auto_backups.lock().unwrap().push(chat_id.to_string());
            self.backup_notified.notify_waiters();
            Ok(())
        }
        async fn delete_group_chat_payload(&self, chat_id: &str) -> Result<(), DomainError> {
            self.deleted_ids.lock().unwrap().push(chat_id.to_string());
            Ok(())
        }
        async fn rename_group_chat_payload(
            &self,
            _old_file_name: &str,
            new_file_name: &str,
        ) -> Result<String, DomainError> {
            Ok(match &self.rename_suffix {
                Some(suffix) => format!("{new_file_name}{suffix}"),
                None => new_file_name.to_string(),
            })
        }
        async fn import_group_chat_payload(&self, _: &Path) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn restore_group_chat_backup(&self, _: &str) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_summary(
            &self,
            _: &str,
            _: bool,
        ) -> Result<ChatSearchResult, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_metadata(&self, _: &str) -> Result<Box<RawValue>, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<RawValue>, DomainError> {
            unimplemented!()
        }
        async fn set_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn update_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename_group_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn list_group_chat_store_keys(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn find_last_group_chat_message(
            &self,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            unimplemented!()
        }
        async fn read_group_chat_messages(
            &self,
            _: &str,
            _: &[usize],
        ) -> Result<ChatMessagesReadResult, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_raw_message(
            &self,
            _: &str,
            _: usize,
        ) -> Result<Option<Value>, DomainError> {
            unimplemented!()
        }
        async fn search_group_chat_messages(
            &self,
            _: &str,
            _: ChatMessageSearchQuery,
        ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
            unimplemented!()
        }
    }

    #[derive(Default)]
    struct RecordingLifecycleRepo {
        deleted_workspaces: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl AgentWorkspaceLifecycleRepository for RecordingLifecycleRepo {
        async fn copy_persistent_states(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn delete_chat_workspace(
            &self,
            workspace_id: &str,
        ) -> Result<AgentChatWorkspaceDeletion, DomainError> {
            self.deleted_workspaces
                .lock()
                .await
                .push(workspace_id.to_string());
            Ok(AgentChatWorkspaceDeletion {
                workspace_id: workspace_id.to_string(),
                removed: true,
                run_ids: Vec::new(),
            })
        }
        async fn prune_persistent_states(
            &self,
            workspace_id: &str,
            _: AgentPersistentStatePruneRequest,
        ) -> Result<AgentPersistentStatePrune, DomainError> {
            Ok(AgentPersistentStatePrune {
                workspace_id: workspace_id.to_string(),
                removed_state_ids: Vec::new(),
            })
        }
    }

    fn dummy_chat_repo() -> Arc<dyn ChatRepository> {
        Arc::new(crate::services::noop_deps_test_support::NoopDeps)
    }

    #[tokio::test]
    async fn delete_group_chat_rejects_active_agent_run_before_mutating_storage() {
        let group_repo = Arc::new(InMemoryGroupChatRepo::default());
        let lifecycle_repo = Arc::new(RecordingLifecycleRepo::default());
        let lifecycle = Arc::new(AgentWorkspaceLifecycleService::new(
            lifecycle_repo.clone(),
            StaticRunActivity::with_active(vec!["run-group-1".to_string()]),
            Arc::new(Mutex::new(())),
        ));
        let history = Arc::new(ChatHistoryCoordinator::new(
            dummy_chat_repo(),
            group_repo.clone(),
        ));
        let service = GroupChatService::new(group_repo.clone(), lifecycle, history);

        let err = service
            .delete_group_chat(DeleteGroupChatDto {
                id: "group-chat-1".to_string(),
            })
            .await
            .expect_err("active agent run must reject delete_group_chat");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg) if msg.contains("agent.workspace_in_use")
        ));
        assert!(group_repo.deleted_ids.lock().unwrap().is_empty());
        assert!(lifecycle_repo.deleted_workspaces.lock().await.is_empty());
    }

    #[tokio::test]
    async fn delete_group_chat_deletes_payload_and_workspace_when_inactive() {
        let group_repo = Arc::new(InMemoryGroupChatRepo::default());
        let lifecycle_repo = Arc::new(RecordingLifecycleRepo::default());
        let lifecycle = Arc::new(AgentWorkspaceLifecycleService::new(
            lifecycle_repo.clone(),
            StaticRunActivity::none(),
            Arc::new(Mutex::new(())),
        ));
        let history = Arc::new(ChatHistoryCoordinator::new(
            dummy_chat_repo(),
            group_repo.clone(),
        ));
        let service = GroupChatService::new(group_repo.clone(), lifecycle, history);

        service
            .delete_group_chat(DeleteGroupChatDto {
                id: "group-chat-1".to_string(),
            })
            .await
            .expect("delete inactive group chat");

        assert_eq!(
            *group_repo.deleted_ids.lock().unwrap(),
            vec!["group-chat-1"]
        );
        let expected_workspace = workspace_id_for_stable_chat_id(
            &tt_domain::models::agent::AgentChatRef::Group {
                chat_id: "group-chat-1".to_string(),
            },
            "group-chat-1",
        )
        .unwrap();
        assert_eq!(
            lifecycle_repo.deleted_workspaces.lock().await.as_slice(),
            std::slice::from_ref(&expected_workspace)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rename_group_chat_invalidates_both_old_and_committed_new_locators() {
        let group_repo = Arc::new(InMemoryGroupChatRepo {
            rename_suffix: Some("-committed".to_string()),
            ..Default::default()
        });
        let lifecycle = Arc::new(AgentWorkspaceLifecycleService::new(
            Arc::new(RecordingLifecycleRepo::default()),
            StaticRunActivity::none(),
            Arc::new(Mutex::new(())),
        ));
        let history = Arc::new(ChatHistoryCoordinator::new(
            dummy_chat_repo(),
            group_repo.clone(),
        ));
        let service = GroupChatService::new(group_repo.clone(), lifecycle, history.clone());

        history
            .note_current_committed(group_locator("group-old"), CurrentCommitReason::Mutation)
            .await;
        history
            .note_current_committed(
                group_locator("group-new-committed"),
                CurrentCommitReason::Mutation,
            )
            .await;
        history
            .note_current_committed(
                group_locator("group-control"),
                CurrentCommitReason::Mutation,
            )
            .await;

        let committed = service
            .rename_group_chat(RenameGroupChatDto {
                old_file_name: "group-old".to_string(),
                new_file_name: "group-new".to_string(),
            })
            .await
            .expect("rename group chat");
        assert_eq!(committed, "group-new-committed");

        let cancel = CancellationToken::new();
        let worker = tokio::spawn(history.clone().run(cancel.clone()));
        let notified = group_repo.backup_notified.notified();
        tokio::pin!(notified);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("control group backup should fire");

        tokio::time::advance(Duration::from_secs(600)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            *group_repo.auto_backups.lock().unwrap(),
            vec!["group-control".to_string()]
        );

        cancel.cancel();
        worker.await.expect("worker exits cleanly");
    }
}
