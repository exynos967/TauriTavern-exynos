use std::sync::Arc;

use tt_contracts::byte_commit::CommitBegin;
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatSwipeSource,
};

use crate::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use crate::errors::ApplicationError;
use crate::services::chat_file_validation::validate_chat_history_locator;
use crate::services::chat_history_coordinator::ChatHistoryCoordinator;

/// Coordinates target-addressed chat file access and commit scheduling.
pub struct ChatCommitService {
    repository: Arc<dyn ChatCommitRepository>,
    chat_history_coordinator: Arc<ChatHistoryCoordinator>,
}

impl ChatCommitService {
    pub fn new(
        repository: Arc<dyn ChatCommitRepository>,
        chat_history_coordinator: Arc<ChatHistoryCoordinator>,
    ) -> Self {
        Self {
            repository,
            chat_history_coordinator,
        }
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
    ) -> Result<Option<Box<dyn ByteReader>>, ApplicationError> {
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
    ) -> Result<tt_contracts::chat::ChatCommitResult, ApplicationError> {
        // Publication reconciles the active swipe and metadata inside the same transaction.
        let (target, projection, revision) = self
            .repository
            .finish_with_revision(session_id, expected_size)
            .await?;
        // Advance the host monotonic variable/snapshot clock so structural chat edits, message
        // deletions, and swipe switches invalidate equal-revision sandbox snapshots (P1-R3-07).
        let _ = crate::services::prompt_template_service::next_host_variable_revision();
        self.chat_history_coordinator
            .note_current_committed(target, commit_reason)
            .await;
        Ok(tt_contracts::chat::ChatCommitResult {
            revision,
            projection,
        })
    }

    pub async fn abort(&self, session_id: &str) -> Result<(), ApplicationError> {
        Ok(self.repository.abort(session_id).await?)
    }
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
