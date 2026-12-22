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
}
