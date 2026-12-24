use std::path::Path;
use std::sync::Arc;
use tt_ports::byte_reader::ByteReader;

use serde_json::Value;
use serde_json::value::RawValue;

use crate::dto::chat_dto::{
    ChatSearchResultDto, ImportCharacterChatsDto, RenameChatDto, RestoreCharacterChatBackupDto,
};
use crate::dto::chat_history_dto::ChatHistoryLocator;
use crate::errors::ApplicationError;
use crate::services::agent_workspace_lifecycle_service::{
    AgentChatWorkspaceTarget, AgentWorkspaceLifecycleService,
};
use crate::services::chat_file_validation::{
    validate_character_path_component, validate_chat_file_name,
};
use crate::services::chat_history_coordinator::ChatHistoryCoordinator;
use tt_ports::repositories::agent_workspace_lifecycle_repository::{
    AgentPersistentStatePrune, AgentPersistentStatePruneRequest,
};
use tt_ports::repositories::chat_repository::{ChatBackupCatalogEntry, ChatRepository};
use tt_ports::repositories::chat_types::{
    ChatMessageSearchHit, ChatMessageSearchQuery, ChatPayloadChunk, ChatPayloadCursor,
    ChatPayloadTail, FindLastMessageQuery, LocatedChatMessage, PinnedCharacterChat,
};

/// Service for managing chats
pub struct ChatService {
    chat_repository: Arc<dyn ChatRepository>,
    agent_workspace_lifecycle_service: Arc<AgentWorkspaceLifecycleService>,
    chat_history_coordinator: Arc<ChatHistoryCoordinator>,
}

impl ChatService {
    /// Create a new ChatService
    pub fn new(
        chat_repository: Arc<dyn ChatRepository>,
        agent_workspace_lifecycle_service: Arc<AgentWorkspaceLifecycleService>,
        chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    ) -> Self {
        Self {
            chat_repository,
            agent_workspace_lifecycle_service,
            chat_history_coordinator,
        }
    }

    /// Rename a chat
    pub async fn rename_chat(&self, dto: RenameChatDto) -> Result<String, ApplicationError> {
        validate_character_path_component(&dto.character_name)?;
        validate_chat_file_name(&dto.old_file_name, "Old chat file name")?;
        validate_chat_file_name(&dto.new_file_name, "New chat file name")?;

        tracing::info!(
            "Renaming chat: {}/{} -> {}/{}",
            dto.character_name,
            dto.old_file_name,
            dto.character_name,
            dto.new_file_name
        );

        let committed_file_name = self
            .chat_repository
            .rename_chat(&dto.character_name, &dto.old_file_name, &dto.new_file_name)
            .await?;

        self.chat_history_coordinator
            .invalidate(&character_locator(&dto.character_name, &dto.old_file_name))
            .await;
        self.chat_history_coordinator
            .invalidate(&character_locator(
                &dto.character_name,
                &committed_file_name,
            ))
            .await;

        Ok(committed_file_name)
    }

    /// Delete a chat
    pub async fn delete_chat(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<(), ApplicationError> {
        tracing::info!("Deleting chat: {}/{}", character_name, file_name);
        let _run_guard = self
            .agent_workspace_lifecycle_service
            .lock_run_lifecycle()
            .await;

        let integrity = self
            .chat_repository
            .get_character_chat_integrity(character_name, file_name)
            .await?;
        let target = integrity
            .as_deref()
            .map(|integrity| {
                AgentWorkspaceLifecycleService::character_target(
                    character_name,
                    file_name,
                    integrity,
                )
            })
            .transpose()?;
        if let Some(target) = target.as_ref() {
            self.agent_workspace_lifecycle_service
                .ensure_chat_workspace_inactive(target)
                .await?;
        }

        self.chat_repository
            .delete_chat(character_name, file_name)
            .await?;
        self.chat_history_coordinator
            .invalidate(&character_locator(character_name, file_name))
            .await;

        if let Some(target) = target
            && let Err(error) = self
                .cleanup_deleted_chat_workspace(character_name, &target)
                .await
        {
            tracing::error!(
                target: tt_contracts::observability::USER_VISIBLE_ERROR,
                "Deleted chat '{character_name}/{file_name}' but could not clean its Agent workspace: {error}"
            );
        }

        Ok(())
    }

    /// Search for chats
    pub async fn search_chats(
        &self,
        query: &str,
        character_filter: Option<&str>,
    ) -> Result<Vec<ChatSearchResultDto>, ApplicationError> {
        tracing::info!("Searching chats for: {}", query);

        let results = self
            .chat_repository
            .search_chats(query, character_filter)
            .await?;

        Ok(results)
    }

    /// List chat summaries without loading full chat payloads.
    pub async fn list_chat_summaries(
        &self,
        character_filter: Option<&str>,
        include_metadata: bool,
    ) -> Result<Vec<ChatSearchResultDto>, ApplicationError> {
        tracing::info!("Listing chat summaries");

        let results = self
            .chat_repository
            .list_chat_summaries(character_filter, include_metadata)
            .await?;

        Ok(results)
    }

    /// List recent character chat summaries without full summary scan.
    pub async fn list_recent_chat_summaries(
        &self,
        character_filter: Option<&str>,
        include_metadata: bool,
        max_entries: usize,
        pinned: &[PinnedCharacterChat],
    ) -> Result<Vec<ChatSearchResultDto>, ApplicationError> {
        tracing::info!("Listing recent character chat summaries");

        let results = self
            .chat_repository
            .list_recent_chat_summaries(character_filter, include_metadata, max_entries, pinned)
            .await?;

        Ok(results)
    }

    /// List chat backups.
    pub async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResultDto>, ApplicationError> {
        tracing::info!("Listing chat backups");

        Ok(self.chat_repository.list_chat_backups().await?)
    }

    /// List chat backup metadata without reading backup payloads.
    pub async fn list_chat_backup_catalog(
        &self,
    ) -> Result<Vec<ChatBackupCatalogEntry>, ApplicationError> {
        tracing::info!("Listing chat backup catalog");

        Ok(self.chat_repository.list_chat_backup_catalog().await?)
    }

    /// Open the decoded JSONL payload of a logical chat backup.
    pub async fn open_chat_backup_download(
        &self,
        backup_file_name: &str,
    ) -> Result<Box<dyn ByteReader>, ApplicationError> {
        if backup_file_name.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "Backup file name cannot be empty".to_string(),
            ));
        }

        Ok(self
            .chat_repository
            .open_chat_backup_download(backup_file_name)
            .await?)
    }

    /// Restore a character chat directly from a history backup.
    pub async fn restore_character_chat_backup(
        &self,
        dto: RestoreCharacterChatBackupDto,
    ) -> Result<Vec<String>, ApplicationError> {
        if dto.backup_name.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "Backup file name cannot be empty".to_string(),
            ));
        }
        validate_character_path_component(&dto.character_name)?;
        if dto.character_display_name.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "Character display name cannot be empty".to_string(),
            ));
        }

        self.chat_repository
            .restore_character_chat_backup(
                &dto.backup_name,
                &dto.character_name,
                &dto.character_display_name,
            )
            .await
            .map_err(Into::into)
    }

    /// Delete a chat backup file.
    pub async fn delete_chat_backup(&self, backup_file_name: &str) -> Result<(), ApplicationError> {
        if backup_file_name.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "Backup file name cannot be empty".to_string(),
            ));
        }

        self.chat_repository
            .delete_chat_backup(backup_file_name)
            .await
            .map_err(Into::into)
    }

    pub async fn get_character_chat_summary(
        &self,
        character_name: &str,
        file_name: &str,
        include_metadata: bool,
    ) -> Result<ChatSearchResultDto, ApplicationError> {
        let summary = self
            .chat_repository
            .get_character_chat_summary(character_name, file_name, include_metadata)
            .await?;
        Ok(ChatSearchResultDto::from(summary))
    }

    pub async fn get_character_chat_integrity(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Option<String>, ApplicationError> {
        Ok(self
            .chat_repository
            .get_character_chat_integrity(character_name, file_name)
            .await?)
    }

    pub async fn get_character_chat_metadata(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Box<RawValue>, ApplicationError> {
        Ok(self
            .chat_repository
            .get_character_chat_metadata(character_name, file_name)
            .await?)
    }

    pub async fn get_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
    ) -> Result<Box<RawValue>, ApplicationError> {
        Ok(self
            .chat_repository
            .get_character_chat_store_json(character_name, file_name, namespace, key)
            .await?)
    }

    pub async fn set_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), ApplicationError> {
        self.chat_repository
            .set_character_chat_store_json(character_name, file_name, namespace, key, value_json)
            .await?;
        Ok(())
    }

    pub async fn update_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), ApplicationError> {
        self.chat_repository
            .update_character_chat_store_json(character_name, file_name, namespace, key, value_json)
            .await?;
        Ok(())
    }

    pub async fn rename_character_chat_store_key(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
        new_key: &str,
    ) -> Result<(), ApplicationError> {
        self.chat_repository
            .rename_character_chat_store_key(character_name, file_name, namespace, key, new_key)
            .await?;
        Ok(())
    }

    pub async fn delete_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
    ) -> Result<(), ApplicationError> {
        self.chat_repository
            .delete_character_chat_store_json(character_name, file_name, namespace, key)
            .await?;
        Ok(())
    }

    pub async fn list_character_chat_store_keys(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
    ) -> Result<Vec<String>, ApplicationError> {
        Ok(self
            .chat_repository
            .list_character_chat_store_keys(character_name, file_name, namespace)
            .await?)
    }

    pub async fn find_last_character_chat_message(
        &self,
        character_name: &str,
        file_name: &str,
        query: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, ApplicationError> {
        Ok(self
            .chat_repository
            .find_last_character_chat_message(character_name, file_name, query)
            .await?)
    }

    pub async fn search_character_chat_messages(
        &self,
        character_name: &str,
        file_name: &str,
        query: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, ApplicationError> {
        Ok(self
            .chat_repository
            .search_character_chat_messages(character_name, file_name, query)
            .await?)
    }

    pub async fn get_chat_payload(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Vec<Value>, ApplicationError> {
        self.chat_repository
            .get_chat_payload(character_name, file_name)
            .await
            .map_err(Into::into)
    }

    pub async fn prune_agent_persistent_states(
        &self,
        target: &AgentChatWorkspaceTarget,
        request: AgentPersistentStatePruneRequest,
    ) -> Result<AgentPersistentStatePrune, ApplicationError> {
        self.agent_workspace_lifecycle_service
            .prune_persistent_states(target, request)
            .await
    }

    pub async fn copy_agent_persistent_states(
        &self,
        source: &AgentChatWorkspaceTarget,
        target: &AgentChatWorkspaceTarget,
    ) -> Result<(), ApplicationError> {
        self.agent_workspace_lifecycle_service
            .copy_persistent_states(source, target)
            .await
    }

    async fn cleanup_deleted_chat_workspace(
        &self,
        character_name: &str,
        target: &AgentChatWorkspaceTarget,
    ) -> Result<(), ApplicationError> {
        if self
            .chat_repository
            .has_character_chat_with_integrity(character_name, &target.stable_chat_id)
            .await?
        {
            return Ok(());
        }
        self.agent_workspace_lifecycle_service
            .delete_chat_workspace_locked(target)
            .await
            .map(|_| ())
    }

    /// Get the tail window for a character chat JSONL payload.
    pub async fn get_chat_payload_tail_lines(
        &self,
        character_name: &str,
        file_name: &str,
        max_lines: usize,
    ) -> Result<ChatPayloadTail, ApplicationError> {
        self.chat_repository
            .get_chat_payload_tail_lines(character_name, file_name, max_lines)
            .await
            .map_err(Into::into)
    }

    /// Get JSONL lines before the current character chat window cursor.
    pub async fn get_chat_payload_before_lines(
        &self,
        character_name: &str,
        file_name: &str,
        cursor: ChatPayloadCursor,
        max_lines: usize,
    ) -> Result<ChatPayloadChunk, ApplicationError> {
        self.chat_repository
            .get_chat_payload_before_lines(character_name, file_name, cursor, max_lines)
            .await
            .map_err(Into::into)
    }

    /// Get multiple windows of JSONL lines before the current character chat window cursor.
    ///
    /// This is equivalent to calling `get_chat_payload_before_lines` repeatedly, but returns
    /// multiple pages in one IPC round-trip.
    pub async fn get_chat_payload_before_pages_lines(
        &self,
        character_name: &str,
        file_name: &str,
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
                .chat_repository
                .get_chat_payload_before_lines(character_name, file_name, next_cursor, max_lines)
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

    /// Import one or more character chats from an uploaded file.
    pub async fn import_character_chats(
        &self,
        dto: ImportCharacterChatsDto,
    ) -> Result<Vec<String>, ApplicationError> {
        if dto.character_name.trim().is_empty() {
            return Err(ApplicationError::ValidationError(
                "Character name cannot be empty".to_string(),
            ));
        }

        let character_display_name = dto
            .character_display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&dto.character_name);
        let user_name = dto
            .user_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("User");

        self.chat_repository
            .import_chat_payload(
                &dto.character_name,
                character_display_name,
                user_name,
                Path::new(&dto.file_path),
                &dto.file_type,
            )
            .await
            .map_err(Into::into)
    }
}

fn character_locator(character_id: &str, file_name: &str) -> ChatHistoryLocator {
    ChatHistoryLocator::Character {
        character_id: character_id.to_string(),
        file_name: file_name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::{Mutex, Notify};
    use tokio_util::sync::CancellationToken;
    use tt_domain::errors::DomainError;
    use tt_domain::models::chat::{Chat, ChatMessage};
    use tt_ports::repositories::agent_workspace_lifecycle_repository::{
        AgentChatWorkspaceDeletion, AgentWorkspaceLifecycleRepository,
    };
    use tt_ports::repositories::chat_repository::{CharacterChatIdentity, ChatSearchResult};
    use tt_ports::repositories::chat_types::ChatMessagesReadResult;
    use tt_ports::repositories::group_chat_repository::GroupChatRepository;

    use crate::dto::chat_history_dto::CurrentCommitReason;
    use crate::services::agent_identity::workspace_id_for_stable_chat_id;
    use crate::test_support::StaticRunActivity;

    #[derive(Default)]
    struct InMemoryChatRepo {
        /// `(character_name, file_name) -> Option<integrity>`
        chats: StdMutex<HashMap<(String, String), Option<String>>>,
        deleted_calls: StdMutex<Vec<(String, String)>>,
        auto_backups: StdMutex<Vec<(String, String)>>,
        backup_notified: Notify,
        rename_suffix: Option<String>,
    }

    impl InMemoryChatRepo {
        fn insert_chat(&self, character_name: &str, file_name: &str, integrity: Option<&str>) {
            self.chats.lock().unwrap().insert(
                (character_name.to_string(), file_name.to_string()),
                integrity.map(str::to_string),
            );
        }
    }

    #[async_trait]
    impl ChatRepository for InMemoryChatRepo {
        async fn save(&self, _: &Chat) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn get_chat(&self, _: &str, _: &str) -> Result<Chat, DomainError> {
            unimplemented!()
        }
        async fn delete_chat(
            &self,
            character_name: &str,
            file_name: &str,
        ) -> Result<(), DomainError> {
            self.deleted_calls
                .lock()
                .unwrap()
                .push((character_name.to_string(), file_name.to_string()));
            self.chats
                .lock()
                .unwrap()
                .remove(&(character_name.to_string(), file_name.to_string()));
            Ok(())
        }
        async fn rename_chat(
            &self,
            character_name: &str,
            old_file_name: &str,
            new_file_name: &str,
        ) -> Result<String, DomainError> {
            let committed = match &self.rename_suffix {
                Some(suffix) => format!("{new_file_name}{suffix}"),
                None => new_file_name.to_string(),
            };
            let mut chats = self.chats.lock().unwrap();
            let entry = chats
                .remove(&(character_name.to_string(), old_file_name.to_string()))
                .unwrap_or(None);
            chats.insert((character_name.to_string(), committed.clone()), entry);
            Ok(committed)
        }
        async fn add_message(&self, _: &str, _: &str, _: ChatMessage) -> Result<Chat, DomainError> {
            unimplemented!()
        }
        async fn search_chats(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn list_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn list_recent_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
            _: usize,
            _: &[PinnedCharacterChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn backup_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn backup_chat_automatic(
            &self,
            character_name: &str,
            file_name: &str,
        ) -> Result<(), DomainError> {
            self.auto_backups
                .lock()
                .unwrap()
                .push((character_name.to_string(), file_name.to_string()));
            self.backup_notified.notify_waiters();
            Ok(())
        }
        async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
            unimplemented!()
        }
        async fn list_chat_backup_catalog(
            &self,
        ) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
            unimplemented!()
        }
        async fn open_chat_backup_download(
            &self,
            _: &str,
        ) -> Result<Box<dyn ByteReader>, DomainError> {
            unimplemented!()
        }
        async fn restore_character_chat_backup(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn delete_chat_backup(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn get_chat_payload(&self, _: &str, _: &str) -> Result<Vec<Value>, DomainError> {
            unimplemented!()
        }
        async fn get_chat_payload_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
        async fn get_chat_payload_tail_lines(
            &self,
            _: &str,
            _: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            unimplemented!()
        }
        async fn get_chat_payload_before_lines(
            &self,
            _: &str,
            _: &str,
            _: ChatPayloadCursor,
            _: usize,
        ) -> Result<ChatPayloadChunk, DomainError> {
            unimplemented!()
        }
        async fn import_chat_payload(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Path,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_summary(
            &self,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<ChatSearchResult, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_metadata(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Box<RawValue>, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_integrity(
            &self,
            character_name: &str,
            file_name: &str,
        ) -> Result<Option<String>, DomainError> {
            Ok(self
                .chats
                .lock()
                .unwrap()
                .get(&(character_name.to_string(), file_name.to_string()))
                .cloned()
                .flatten())
        }
        async fn list_character_chat_identities(
            &self,
            character_name: &str,
        ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
            Ok(self
                .chats
                .lock()
                .unwrap()
                .iter()
                .filter(|((ch, _), _)| ch == character_name)
                .map(|((_, file_name), integrity)| CharacterChatIdentity {
                    file_name: file_name.clone(),
                    integrity: integrity.clone(),
                })
                .collect())
        }
        async fn has_character_chat_with_integrity(
            &self,
            character_name: &str,
            integrity: &str,
        ) -> Result<bool, DomainError> {
            Ok(self.chats.lock().unwrap().iter().any(|((ch, _), stored)| {
                ch == character_name && stored.as_deref() == Some(integrity)
            }))
        }
        async fn get_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<RawValue>, DomainError> {
            unimplemented!()
        }
        async fn set_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn update_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename_character_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn list_character_chat_store_keys(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unimplemented!()
        }
        async fn find_last_character_chat_message(
            &self,
            _: &str,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            unimplemented!()
        }
        async fn read_character_chat_messages(
            &self,
            _: &str,
            _: &str,
            _: &[usize],
        ) -> Result<ChatMessagesReadResult, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_raw_message(
            &self,
            _: &str,
            _: &str,
            _: usize,
        ) -> Result<Option<Value>, DomainError> {
            unimplemented!()
        }
        async fn search_character_chat_messages(
            &self,
            _: &str,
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

    fn dummy_group_repo() -> Arc<dyn GroupChatRepository> {
        Arc::new(crate::services::noop_deps_test_support::NoopDeps)
    }

    #[tokio::test]
    async fn delete_chat_rejects_active_agent_run_before_mutating_storage() {
        let chat_repo = Arc::new(InMemoryChatRepo::default());
        chat_repo.insert_chat("Alice", "chat-1.jsonl", Some("integrity-1"));
        let lifecycle_repo = Arc::new(RecordingLifecycleRepo::default());
        let lifecycle = Arc::new(AgentWorkspaceLifecycleService::new(
            lifecycle_repo.clone(),
            StaticRunActivity::with_active(vec!["run-active-1".to_string()]),
            Arc::new(Mutex::new(())),
        ));
        let history = Arc::new(ChatHistoryCoordinator::new(
            chat_repo.clone(),
            dummy_group_repo(),
        ));
        let service = ChatService::new(chat_repo.clone(), lifecycle, history);

        let err = service
            .delete_chat("Alice", "chat-1.jsonl")
            .await
            .expect_err("active agent run must block delete_chat");
        assert!(matches!(
            err,
            ApplicationError::ValidationError(ref msg) if msg.contains("agent.workspace_in_use")
        ));
        assert!(
            chat_repo.deleted_calls.lock().unwrap().is_empty(),
            "chat storage must not be mutated when an Agent run is active"
        );
        assert!(lifecycle_repo.deleted_workspaces.lock().await.is_empty());
    }

    #[tokio::test]
    async fn delete_branch_chat_preserves_shared_integrity_workspace_until_last_branch_removed() {
        let chat_repo = Arc::new(InMemoryChatRepo::default());
        chat_repo.insert_chat("Alice", "branch-a.jsonl", Some("shared-integrity"));
        chat_repo.insert_chat("Alice", "branch-b.jsonl", Some("shared-integrity"));
        let lifecycle_repo = Arc::new(RecordingLifecycleRepo::default());
        let lifecycle = Arc::new(AgentWorkspaceLifecycleService::new(
            lifecycle_repo.clone(),
            StaticRunActivity::none(),
            Arc::new(Mutex::new(())),
        ));
        let history = Arc::new(ChatHistoryCoordinator::new(
            chat_repo.clone(),
            dummy_group_repo(),
        ));
        let service = ChatService::new(chat_repo.clone(), lifecycle, history);

        // Deleting first branch preserves shared workspace because branch-b still references it.
        service
            .delete_chat("Alice", "branch-a.jsonl")
            .await
            .expect("delete first branch");
        assert!(
            lifecycle_repo.deleted_workspaces.lock().await.is_empty(),
            "shared integrity workspace must be preserved while another branch exists"
        );

        // Deleting last remaining branch cleans up the shared workspace.
        let expected_workspace = workspace_id_for_stable_chat_id(
            &tt_domain::models::agent::AgentChatRef::Character {
                character_id: "Alice".to_string(),
                file_name: "branch-b.jsonl".to_string(),
            },
            "shared-integrity",
        )
        .unwrap();
        service
            .delete_chat("Alice", "branch-b.jsonl")
            .await
            .expect("delete last branch");
        assert_eq!(
            lifecycle_repo.deleted_workspaces.lock().await.as_slice(),
            std::slice::from_ref(&expected_workspace)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rename_chat_invalidates_both_old_and_committed_new_locators() {
        let chat_repo = Arc::new(InMemoryChatRepo {
            rename_suffix: Some(".jsonl".to_string()),
            ..Default::default()
        });
        chat_repo.insert_chat("Alice", "old.jsonl", Some("int-1"));
        let lifecycle = Arc::new(AgentWorkspaceLifecycleService::new(
            Arc::new(RecordingLifecycleRepo::default()),
            StaticRunActivity::none(),
            Arc::new(Mutex::new(())),
        ));
        let history = Arc::new(ChatHistoryCoordinator::new(
            chat_repo.clone(),
            dummy_group_repo(),
        ));
        let service = ChatService::new(chat_repo.clone(), lifecycle, history.clone());

        // Pre-enqueue pending automatic backups for old, committed-new, and an unrelated control chat.
        history
            .note_current_committed(
                character_locator("Alice", "old.jsonl"),
                CurrentCommitReason::Mutation,
            )
            .await;
        history
            .note_current_committed(
                character_locator("Alice", "renamed.jsonl"),
                CurrentCommitReason::Mutation,
            )
            .await;
        history
            .note_current_committed(
                character_locator("Alice", "control.jsonl"),
                CurrentCommitReason::Mutation,
            )
            .await;

        let committed = service
            .rename_chat(RenameChatDto {
                character_name: "Alice".to_string(),
                old_file_name: "old.jsonl".to_string(),
                new_file_name: "renamed".to_string(),
            })
            .await
            .expect("rename chat");
        assert_eq!(committed, "renamed.jsonl");

        let cancel = CancellationToken::new();
        let worker = tokio::spawn(history.clone().run(cancel.clone()));
        let notified = chat_repo.backup_notified.notified();
        tokio::pin!(notified);
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(3)).await;
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("control chat backup should fire");

        // Advance well past minimum_interval as well to ensure neither old nor new ever fires.
        tokio::time::advance(Duration::from_secs(600)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            *chat_repo.auto_backups.lock().unwrap(),
            vec![("Alice".to_string(), "control.jsonl".to_string())]
        );

        cancel.cancel();
        worker.await.expect("worker exits cleanly");
    }
}
