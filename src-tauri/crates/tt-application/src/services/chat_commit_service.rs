use std::sync::Arc;

use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::chat::{
    AppendChatMessageRequest, ChatCommitResult, DeleteChatMessagesRequest, SwitchChatSwipeRequest,
    UpdateChatMessageRequest, UpdateChatMetadataRequest,
};
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatSwipeSource,
};

use crate::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use crate::errors::ApplicationError;
use crate::services::chat_file_validation::validate_chat_history_locator;
use crate::services::chat_history_coordinator::ChatHistoryCoordinator;
use crate::services::prompt_template_service::HostVariableScopeCoordinator;

/// Coordinates target-addressed chat file access and commit scheduling.
pub struct ChatCommitService {
    repository: Arc<dyn ChatCommitRepository>,
    chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    host_scope_coordinator: Arc<HostVariableScopeCoordinator>,
}

impl ChatCommitService {
    pub fn new(
        repository: Arc<dyn ChatCommitRepository>,
        chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    ) -> Self {
        Self {
            repository,
            chat_history_coordinator,
            host_scope_coordinator: Arc::new(HostVariableScopeCoordinator::new()),
        }
    }

    pub fn with_host_scope_coordinator(
        mut self,
        coordinator: Arc<HostVariableScopeCoordinator>,
    ) -> Self {
        self.host_scope_coordinator = coordinator;
        self
    }

    pub async fn begin(
        &self,
        locator: ChatHistoryLocator,
        operation: ChatCommitOperation,
    ) -> Result<CommitBegin, ApplicationError> {
        self.begin_with_expected_revision(locator, operation, None)
            .await
    }

    pub async fn begin_with_expected_revision(
        &self,
        locator: ChatHistoryLocator,
        operation: ChatCommitOperation,
        expected_revision: Option<i64>,
    ) -> Result<CommitBegin, ApplicationError> {
        validate_chat_history_locator(&locator)?;
        if let ChatCommitOperation::MetadataExtension { namespace } = &operation
            && namespace.trim().is_empty()
        {
            return Err(ApplicationError::ValidationError(
                "namespace is required".into(),
            ));
        }
        Ok(self
            .repository
            .begin_with_expected_revision(locator, operation, expected_revision)
            .await?)
    }

    pub async fn open_payload_jsonl(
        &self,
        locator: ChatHistoryLocator,
        allow_not_found: bool,
    ) -> Result<Option<Box<dyn ByteReader>>, ApplicationError> {
        validate_chat_history_locator(&locator)?;
        found(
            self.repository.open_payload_jsonl(locator).await,
            allow_not_found,
        )
    }

    pub async fn open_payload_jsonl_with_revision(
        &self,
        locator: ChatHistoryLocator,
        allow_not_found: bool,
    ) -> Result<Option<(Box<dyn ByteReader>, i64)>, ApplicationError> {
        validate_chat_history_locator(&locator)?;
        found(
            self.repository
                .open_payload_jsonl_with_revision(locator)
                .await,
            allow_not_found,
        )
    }

    pub async fn open_payload_json(
        &self,
        locator: ChatHistoryLocator,
        allow_not_found: bool,
    ) -> Result<Option<(Box<dyn ByteReader>, i64)>, ApplicationError> {
        validate_chat_history_locator(&locator)?;
        found(
            self.repository.open_payload_json(locator).await,
            allow_not_found,
        )
    }

    pub async fn open_swipe_source(
        &self,
        locator: ChatHistoryLocator,
        allow_not_found: bool,
    ) -> Result<Option<Arc<dyn ChatSwipeSource>>, ApplicationError> {
        validate_chat_history_locator(&locator)?;
        found(
            self.repository.open_swipe_source(locator).await,
            allow_not_found,
        )
    }

    pub async fn append(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, ApplicationError> {
        Ok(self.repository.append(session_id, offset, bytes).await?)
    }

    pub async fn finish(
        &self,
        session_id: &str,
        expected_size: u64,
        commit_reason: CurrentCommitReason,
    ) -> Result<Option<tt_contracts::chat::ChatVariableProjection>, ApplicationError> {
        self.finish_with_revision(session_id, expected_size, commit_reason)
            .await
            .map(|result| result.projection)
    }

    pub async fn finish_with_revision(
        &self,
        session_id: &str,
        expected_size: u64,
        commit_reason: CurrentCommitReason,
    ) -> Result<ChatCommitResult, ApplicationError> {
        // Publication reconciles the active swipe and metadata inside the same transaction.
        let (target, projection, revision) = self
            .repository
            .finish_with_revision(session_id, expected_size)
            .await?;
        Ok(self
            .finalize_committed_mutation(
                target,
                commit_reason,
                ChatCommitResult {
                    revision,
                    projection,
                },
            )
            .await)
    }

    pub async fn abort(&self, session_id: &str) -> Result<(), ApplicationError> {
        Ok(self.repository.abort(session_id).await?)
    }

    pub async fn append_chat_message(
        &self,
        request: AppendChatMessageRequest,
        commit_reason: CurrentCommitReason,
    ) -> Result<ChatCommitResult, ApplicationError> {
        validate_chat_history_locator(&request.target)?;
        validate_required_expected_revision("append_chat_message", request.expected_revision)?;
        let target = request.target.clone();
        let result = self.repository.append_chat_message(request).await?;
        Ok(self
            .finalize_committed_mutation(target, commit_reason, result)
            .await)
    }

    pub async fn update_chat_message(
        &self,
        request: UpdateChatMessageRequest,
        commit_reason: CurrentCommitReason,
    ) -> Result<ChatCommitResult, ApplicationError> {
        validate_chat_history_locator(&request.target)?;
        validate_required_expected_revision("update_chat_message", request.expected_revision)?;
        let target = request.target.clone();
        let result = self.repository.update_chat_message(request).await?;
        Ok(self
            .finalize_committed_mutation(target, commit_reason, result)
            .await)
    }

    pub async fn delete_chat_messages(
        &self,
        request: DeleteChatMessagesRequest,
        commit_reason: CurrentCommitReason,
    ) -> Result<ChatCommitResult, ApplicationError> {
        validate_chat_history_locator(&request.target)?;
        validate_required_expected_revision("delete_chat_messages", request.expected_revision)?;
        let target = request.target.clone();
        let result = self.repository.delete_chat_messages(request).await?;
        Ok(self
            .finalize_committed_mutation(target, commit_reason, result)
            .await)
    }

    pub async fn switch_chat_swipe(
        &self,
        request: SwitchChatSwipeRequest,
        commit_reason: CurrentCommitReason,
    ) -> Result<ChatCommitResult, ApplicationError> {
        validate_chat_history_locator(&request.target)?;
        validate_required_expected_revision("switch_chat_swipe", request.expected_revision)?;
        let target = request.target.clone();
        let result = self.repository.switch_chat_swipe(request).await?;
        Ok(self
            .finalize_committed_mutation(target, commit_reason, result)
            .await)
    }

    pub async fn update_chat_metadata(
        &self,
        request: UpdateChatMetadataRequest,
        commit_reason: CurrentCommitReason,
    ) -> Result<ChatCommitResult, ApplicationError> {
        validate_chat_history_locator(&request.target)?;
        validate_required_expected_revision("update_chat_metadata", request.expected_revision)?;
        if let Some(namespace) = &request.namespace
            && namespace.trim().is_empty()
        {
            return Err(ApplicationError::ValidationError(
                "namespace is required".into(),
            ));
        }
        let target = request.target.clone();
        let result = self.repository.update_chat_metadata(request).await?;
        Ok(self
            .finalize_committed_mutation(target, commit_reason, result)
            .await)
    }

    async fn finalize_committed_mutation(
        &self,
        target: ChatHistoryLocator,
        commit_reason: CurrentCommitReason,
        result: ChatCommitResult,
    ) -> ChatCommitResult {
        // Advance the host monotonic variable/snapshot clock so structural chat edits, message
        // deletions, and swipe switches invalidate equal-revision sandbox snapshots (P1-R3-07).
        let _ = self.host_scope_coordinator.next_variable_revision();
        self.chat_history_coordinator
            .note_current_committed(target, commit_reason)
            .await;
        result
    }
}

fn validate_required_expected_revision(
    command: &str,
    expected_revision: i64,
) -> Result<(), ApplicationError> {
    if expected_revision < 1 {
        return Err(ApplicationError::ValidationError(format!(
            "{command} requires a positive expectedRevision (>= 1), got {expected_revision}"
        )));
    }
    Ok(())
}

fn found<T>(
    opened: Result<T, DomainError>,
    allow_not_found: bool,
) -> Result<Option<T>, ApplicationError> {
    match opened {
        Ok(value) => Ok(Some(value)),
        Err(DomainError::NotFound(_)) if allow_not_found => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::Value;
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;
    use tt_contracts::chat::ChatTarget;
    use tt_domain::models::chat::{Chat, ChatMessage};
    use tt_ports::repositories::chat_commit_repository::ChatCommitTarget;
    use tt_ports::repositories::chat_repository::{
        CharacterChatIdentity, ChatBackupCatalogEntry, ChatRepository, ChatSearchResult,
    };
    use tt_ports::repositories::chat_types::{
        ChatMessageSearchHit, ChatMessageSearchQuery, ChatMessagesReadResult, ChatPayloadChunk,
        ChatPayloadCursor, ChatPayloadTail, FindLastMessageQuery, LocatedChatMessage,
        PinnedCharacterChat, PinnedGroupChat,
    };
    use tt_ports::repositories::group_chat_repository::GroupChatRepository;

    #[test]
    fn validate_required_expected_revision_rejects_non_positive_values() {
        for invalid in [0, -1, i64::MIN] {
            let err = validate_required_expected_revision("append_chat_message", invalid)
                .expect_err("non-positive revision must be rejected");
            assert!(matches!(err, ApplicationError::ValidationError(_)));
        }
        assert!(validate_required_expected_revision("append_chat_message", 1).is_ok());
        assert!(validate_required_expected_revision("update_chat_metadata", 42).is_ok());
    }

    #[derive(Clone)]
    enum CommitOutcome {
        Ok(i64),
        Conflict(String),
        InternalError(String),
    }

    struct StubChatCommitRepository {
        calls: AtomicUsize,
        outcome: StdMutex<CommitOutcome>,
    }

    impl StubChatCommitRepository {
        fn new(outcome: CommitOutcome) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                outcome: StdMutex::new(outcome),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::Acquire)
        }

        fn next_result(&self) -> Result<ChatCommitResult, DomainError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            match self.outcome.lock().unwrap().clone() {
                CommitOutcome::Ok(revision) => Ok(ChatCommitResult {
                    revision,
                    projection: None,
                }),
                CommitOutcome::Conflict(msg) => Err(DomainError::Conflict(msg)),
                CommitOutcome::InternalError(msg) => Err(DomainError::InternalError(msg)),
            }
        }
    }

    #[async_trait]
    impl ChatCommitRepository for StubChatCommitRepository {
        async fn open_payload_jsonl(
            &self,
            _: ChatCommitTarget,
        ) -> Result<Box<dyn ByteReader>, DomainError> {
            unimplemented!()
        }
        async fn open_payload_json(
            &self,
            _: ChatCommitTarget,
        ) -> Result<(Box<dyn ByteReader>, i64), DomainError> {
            unimplemented!()
        }
        async fn open_swipe_source(
            &self,
            _: ChatCommitTarget,
        ) -> Result<Arc<dyn ChatSwipeSource>, DomainError> {
            unimplemented!()
        }
        async fn begin(
            &self,
            _: ChatCommitTarget,
            _: ChatCommitOperation,
        ) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish(
            &self,
            _: &str,
            _: u64,
        ) -> Result<
            (
                ChatCommitTarget,
                Option<tt_contracts::chat::ChatVariableProjection>,
            ),
            DomainError,
        > {
            unimplemented!()
        }
        async fn abort(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn append_chat_message(
            &self,
            _: AppendChatMessageRequest,
        ) -> Result<ChatCommitResult, DomainError> {
            self.next_result()
        }
        async fn update_chat_message(
            &self,
            _: UpdateChatMessageRequest,
        ) -> Result<ChatCommitResult, DomainError> {
            self.next_result()
        }
        async fn delete_chat_messages(
            &self,
            _: DeleteChatMessagesRequest,
        ) -> Result<ChatCommitResult, DomainError> {
            self.next_result()
        }
        async fn switch_chat_swipe(
            &self,
            _: SwitchChatSwipeRequest,
        ) -> Result<ChatCommitResult, DomainError> {
            self.next_result()
        }
        async fn update_chat_metadata(
            &self,
            _: UpdateChatMetadataRequest,
        ) -> Result<ChatCommitResult, DomainError> {
            self.next_result()
        }
    }

    #[derive(Default)]
    struct RecordingBackupRepo {
        character_backups: StdMutex<Vec<(String, String)>>,
        group_backups: StdMutex<Vec<String>>,
        backup_notified: Notify,
    }

    #[async_trait]
    impl ChatRepository for RecordingBackupRepo {
        async fn save(&self, _: &Chat) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn get_chat(&self, _: &str, _: &str) -> Result<Chat, DomainError> {
            unimplemented!()
        }
        async fn delete_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename_chat(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
            unimplemented!()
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
            self.character_backups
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
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_integrity(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<String>, DomainError> {
            unimplemented!()
        }
        async fn list_character_chat_identities(
            &self,
            _: &str,
        ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
            unimplemented!()
        }
        async fn has_character_chat_with_integrity(
            &self,
            _: &str,
            _: &str,
        ) -> Result<bool, DomainError> {
            unimplemented!()
        }
        async fn get_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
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

    #[async_trait]
    impl GroupChatRepository for RecordingBackupRepo {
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
            self.group_backups.lock().unwrap().push(chat_id.to_string());
            self.backup_notified.notify_waiters();
            Ok(())
        }
        async fn delete_group_chat_payload(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn rename_group_chat_payload(&self, _: &str, _: &str) -> Result<String, DomainError> {
            unimplemented!()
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
        async fn get_group_chat_metadata(
            &self,
            _: &str,
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
            unimplemented!()
        }
        async fn get_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<serde_json::value::RawValue>, DomainError> {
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

    fn valid_char_target() -> ChatTarget {
        ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "session-1.jsonl".to_string(),
        }
    }

    fn invalid_char_target() -> ChatTarget {
        ChatTarget::Character {
            character_id: "CON".to_string(),
            file_name: "session-1.jsonl".to_string(),
        }
    }

    fn make_service(
        outcome: CommitOutcome,
    ) -> (
        ChatCommitService,
        Arc<StubChatCommitRepository>,
        Arc<HostVariableScopeCoordinator>,
        Arc<ChatHistoryCoordinator>,
        Arc<RecordingBackupRepo>,
    ) {
        let repo = Arc::new(StubChatCommitRepository::new(outcome));
        let backups = Arc::new(RecordingBackupRepo::default());
        let history = Arc::new(ChatHistoryCoordinator::new(
            backups.clone(),
            backups.clone(),
        ));
        let host_scope = Arc::new(HostVariableScopeCoordinator::new());
        let service = ChatCommitService::new(repo.clone(), history.clone())
            .with_host_scope_coordinator(host_scope.clone());
        (service, repo, host_scope, history, backups)
    }

    #[tokio::test]
    async fn granular_methods_reject_invalid_locator_non_positive_revision_and_blank_namespace() {
        let (service, repo, host_scope, _history, _backups) = make_service(CommitOutcome::Ok(2));
        let rev_before = host_scope.current_variable_revision();

        // 1. Invalid locators across all 5 methods.
        let invalid_targets = [
            invalid_char_target(),
            ChatTarget::Character {
                character_id: "Alice".to_string(),
                file_name: "*.jsonl".to_string(),
            },
            ChatTarget::Group {
                chat_id: "   ".to_string(),
            },
        ];
        for target in invalid_targets {
            assert!(matches!(
                service
                    .append_chat_message(
                        AppendChatMessageRequest {
                            target: target.clone(),
                            message_json: "{}".to_string(),
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .update_chat_message(
                        UpdateChatMessageRequest {
                            target: target.clone(),
                            msg_idx: 0,
                            message_json: "{}".to_string(),
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .delete_chat_messages(
                        DeleteChatMessagesRequest {
                            target: target.clone(),
                            msg_indices: vec![0],
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .switch_chat_swipe(
                        SwitchChatSwipeRequest {
                            target: target.clone(),
                            msg_idx: 0,
                            swipe_id: 1,
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .update_chat_metadata(
                        UpdateChatMetadataRequest {
                            target,
                            metadata_json: "{}".to_string(),
                            namespace: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
        }

        // 2. expected_revision <= 0 across all 5 methods.
        for bad_rev in [0, -1] {
            assert!(matches!(
                service
                    .append_chat_message(
                        AppendChatMessageRequest {
                            target: valid_char_target(),
                            message_json: "{}".to_string(),
                            metadata_json: None,
                            expected_revision: bad_rev,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .update_chat_message(
                        UpdateChatMessageRequest {
                            target: valid_char_target(),
                            msg_idx: 0,
                            message_json: "{}".to_string(),
                            metadata_json: None,
                            expected_revision: bad_rev,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .delete_chat_messages(
                        DeleteChatMessagesRequest {
                            target: valid_char_target(),
                            msg_indices: vec![0],
                            metadata_json: None,
                            expected_revision: bad_rev,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .switch_chat_swipe(
                        SwitchChatSwipeRequest {
                            target: valid_char_target(),
                            msg_idx: 0,
                            swipe_id: 1,
                            metadata_json: None,
                            expected_revision: bad_rev,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
            assert!(matches!(
                service
                    .update_chat_metadata(
                        UpdateChatMetadataRequest {
                            target: valid_char_target(),
                            metadata_json: "{}".to_string(),
                            namespace: Some("variables".to_string()),
                            expected_revision: bad_rev,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
        }

        // 3. Blank namespace in update_chat_metadata.
        for blank_ns in ["", "   ", "\t\n"] {
            assert!(matches!(
                service
                    .update_chat_metadata(
                        UpdateChatMetadataRequest {
                            target: valid_char_target(),
                            metadata_json: "{}".to_string(),
                            namespace: Some(blank_ns.to_string()),
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await,
                Err(ApplicationError::ValidationError(_))
            ));
        }

        assert_eq!(
            repo.call_count(),
            0,
            "validation failures must never reach ChatCommitRepository"
        );
        assert_eq!(host_scope.current_variable_revision(), rev_before);
    }

    #[tokio::test(start_paused = true)]
    async fn successful_granular_commits_advance_revision_and_notify_history_coordinator() {
        for case in 0..5 {
            let (service, repo, host_scope, history, backups) =
                make_service(CommitOutcome::Ok(10 + case as i64));
            let cancel = CancellationToken::new();
            let worker = tokio::spawn(history.clone().run(cancel.clone()));
            let rev_before = host_scope.current_variable_revision();
            let target = ChatTarget::Character {
                character_id: "Alice".to_string(),
                file_name: format!("chat-{case}.jsonl"),
            };

            let result = match case {
                0 => service
                    .append_chat_message(
                        AppendChatMessageRequest {
                            target: target.clone(),
                            message_json: "{}".to_string(),
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await
                    .expect("append succeeds"),
                1 => service
                    .update_chat_message(
                        UpdateChatMessageRequest {
                            target: target.clone(),
                            msg_idx: 0,
                            message_json: "{}".to_string(),
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await
                    .expect("update succeeds"),
                2 => service
                    .delete_chat_messages(
                        DeleteChatMessagesRequest {
                            target: target.clone(),
                            msg_indices: vec![0],
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await
                    .expect("delete succeeds"),
                3 => service
                    .switch_chat_swipe(
                        SwitchChatSwipeRequest {
                            target: target.clone(),
                            msg_idx: 0,
                            swipe_id: 1,
                            metadata_json: None,
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await
                    .expect("switch swipe succeeds"),
                _ => service
                    .update_chat_metadata(
                        UpdateChatMetadataRequest {
                            target: target.clone(),
                            metadata_json: "{}".to_string(),
                            namespace: Some("variables".to_string()),
                            expected_revision: 1,
                        },
                        CurrentCommitReason::Mutation,
                    )
                    .await
                    .expect("update metadata succeeds"),
            };

            assert_eq!(result.revision, 10 + case as i64);
            assert_eq!(repo.call_count(), 1);
            assert_eq!(
                host_scope.current_variable_revision(),
                rev_before + 1,
                "case {case} must advance host_scope_coordinator revision"
            );

            // Advance paused virtual clock past the 2s quiet period and confirm automatic history fires.
            let notified = backups.backup_notified.notified();
            tokio::pin!(notified);
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_secs(3)).await;
            tokio::time::timeout(Duration::from_secs(1), notified)
                .await
                .unwrap_or_else(|_| panic!("case {case} must notify ChatHistoryCoordinator"));

            assert_eq!(
                *backups.character_backups.lock().unwrap(),
                vec![("Alice".to_string(), format!("chat-{case}.jsonl"))]
            );

            cancel.cancel();
            worker.await.expect("worker exits cleanly");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn repository_errors_and_conflicts_never_advance_revision_or_notify_history() {
        for outcome in [
            CommitOutcome::Conflict("stale revision".to_string()),
            CommitOutcome::InternalError("sqlite busy".to_string()),
        ] {
            let is_conflict = matches!(outcome, CommitOutcome::Conflict(_));
            let (service, repo, host_scope, history, backups) = make_service(outcome);
            let cancel = CancellationToken::new();
            let worker = tokio::spawn(history.clone().run(cancel.clone()));
            let rev_before = host_scope.current_variable_revision();

            let err_append = service
                .append_chat_message(
                    AppendChatMessageRequest {
                        target: valid_char_target(),
                        message_json: "{}".to_string(),
                        metadata_json: None,
                        expected_revision: 1,
                    },
                    CurrentCommitReason::Mutation,
                )
                .await
                .expect_err("append fails");
            let err_update = service
                .update_chat_message(
                    UpdateChatMessageRequest {
                        target: valid_char_target(),
                        msg_idx: 0,
                        message_json: "{}".to_string(),
                        metadata_json: None,
                        expected_revision: 1,
                    },
                    CurrentCommitReason::Mutation,
                )
                .await
                .expect_err("update fails");
            let err_delete = service
                .delete_chat_messages(
                    DeleteChatMessagesRequest {
                        target: valid_char_target(),
                        msg_indices: vec![0],
                        metadata_json: None,
                        expected_revision: 1,
                    },
                    CurrentCommitReason::Mutation,
                )
                .await
                .expect_err("delete fails");
            let err_swipe = service
                .switch_chat_swipe(
                    SwitchChatSwipeRequest {
                        target: valid_char_target(),
                        msg_idx: 0,
                        swipe_id: 1,
                        metadata_json: None,
                        expected_revision: 1,
                    },
                    CurrentCommitReason::Mutation,
                )
                .await
                .expect_err("switch swipe fails");
            let err_meta = service
                .update_chat_metadata(
                    UpdateChatMetadataRequest {
                        target: valid_char_target(),
                        metadata_json: "{}".to_string(),
                        namespace: None,
                        expected_revision: 1,
                    },
                    CurrentCommitReason::Mutation,
                )
                .await
                .expect_err("update metadata fails");

            for err in [err_append, err_update, err_delete, err_swipe, err_meta] {
                if is_conflict {
                    assert!(matches!(err, ApplicationError::Conflict(_)));
                } else {
                    assert!(matches!(err, ApplicationError::InternalError(_)));
                }
            }

            assert_eq!(repo.call_count(), 5);
            assert_eq!(
                host_scope.current_variable_revision(),
                rev_before,
                "failed/conflicted commits must never advance host_scope_coordinator revision"
            );

            tokio::time::advance(Duration::from_secs(10)).await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(
                backups.character_backups.lock().unwrap().is_empty(),
                "failed/conflicted commits must never schedule automatic chat history"
            );

            cancel.cancel();
            worker.await.expect("worker exits cleanly");
        }
    }
}
