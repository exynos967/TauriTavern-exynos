use crate::byte_reader::ByteReader;
use async_trait::async_trait;
use std::path::Path;
use std::sync::Arc;
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::chat::{
    AppendChatMessageRequest, ChatCommitResult, DeleteChatMessagesRequest, SwitchChatSwipeRequest,
    UpdateChatMessageRequest, UpdateChatMetadataRequest,
};
use tt_domain::errors::DomainError;

/// An opened chat file retained by the current page, independent of later path replacements.
#[async_trait]
pub trait ChatSwipeSource: Send + Sync {
    fn projection(self: Arc<Self>, source_id: u32) -> Box<dyn ByteReader>;
    fn revision(&self) -> Option<i64> {
        None
    }
    async fn record(self: Arc<Self>, record: usize) -> Result<Box<dyn ByteReader>, DomainError>;
    /// Adapter-internal expansion of a staged payload; application services do not call this
    /// operation or handle its file paths.
    async fn restore_payload(
        self: Arc<Self>,
        source_id: u32,
        input: &Path,
        output: &Path,
        hash: bool,
    ) -> Result<RestoredChatPayload, DomainError>;

    /// In-memory expansion of a staged payload without temporary disk roundtrips.
    async fn restore_payload_bytes(
        self: Arc<Self>,
        source_id: u32,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, DomainError> {
        let _ = (source_id, input);
        Err(DomainError::InternalError(
            "In-memory cold swipe restore is not implemented for this swipe source".into(),
        ))
    }
}

#[derive(Clone)]
pub struct ColdSwipeCommitSource {
    pub id: u32,
    pub source: Arc<dyn ChatSwipeSource>,
}

/// What the staged JSON changes. Transport and publication share one lifecycle.
pub enum ChatCommitOperation {
    /// Replace the complete JSONL, optionally restoring unloaded swipe content.
    Payload {
        force: bool,
        cold_source: Option<ColdSwipeCommitSource>,
    },
    /// Replace `chat_metadata` on an existing file, retaining header fields and body bytes.
    Metadata,
    /// Set one namespace on the latest disk metadata; a staged JSON null deletes it.
    MetadataExtension { namespace: String },
}

pub struct RestoredChatPayload {
    pub size: u64,
    pub sha256: Option<[u8; 32]>,
}

pub use tt_contracts::chat::ChatTarget as ChatCommitTarget;

/// Target-addressed chat file reads and atomic payload or metadata commits.
#[async_trait]
pub trait ChatCommitRepository: Send + Sync {
    /// The file's bytes as stored, bounded by its size when opened.
    async fn open_payload_jsonl(
        &self,
        target: ChatCommitTarget,
    ) -> Result<Box<dyn ByteReader>, DomainError>;

    /// The file's bytes together with its monotonic SQLite revision from the same read snapshot.
    async fn open_payload_jsonl_with_revision(
        &self,
        target: ChatCommitTarget,
    ) -> Result<(Box<dyn ByteReader>, i64), DomainError> {
        Ok((self.open_payload_jsonl(target).await?, 0))
    }

    /// The JSON array and its revision from the same read snapshot.
    async fn open_payload_json(
        &self,
        target: ChatCommitTarget,
    ) -> Result<(Box<dyn ByteReader>, i64), DomainError>;

    async fn open_swipe_source(
        &self,
        target: ChatCommitTarget,
    ) -> Result<Arc<dyn ChatSwipeSource>, DomainError>;
    async fn begin(
        &self,
        target: ChatCommitTarget,
        operation: ChatCommitOperation,
    ) -> Result<CommitBegin, DomainError>;

    /// Begin a staged chat commit with optional optimistic-locking revision check.
    /// When `expected_revision` is `Some(expected)`, `finish` atomically validates that the
    /// persisted revision equals `expected` (`0` for newly created chats) or fails with
    /// `DomainError::Conflict`.
    async fn begin_with_expected_revision(
        &self,
        target: ChatCommitTarget,
        operation: ChatCommitOperation,
        _expected_revision: Option<i64>,
    ) -> Result<CommitBegin, DomainError> {
        self.begin(target, operation).await
    }

    async fn append(&self, session_id: &str, offset: u64, bytes: &[u8])
    -> Result<u64, DomainError>;

    async fn finish(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<
        (
            ChatCommitTarget,
            Option<tt_contracts::chat::ChatVariableProjection>,
        ),
        DomainError,
    >;

    /// Complete a staged chat commit and return the target, optional variable projection,
    /// and the new authoritative SQLite revision committed inside the same write transaction.
    async fn finish_with_revision(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<
        (
            ChatCommitTarget,
            Option<tt_contracts::chat::ChatVariableProjection>,
            i64,
        ),
        DomainError,
    > {
        let (target, projection) = self.finish(session_id, expected_size).await?;
        Ok((target, projection, 0))
    }

    /// Aborting an absent or already-consumed session is a successful no-op.
    async fn abort(&self, session_id: &str) -> Result<(), DomainError>;

    /// Appends a single message row to an existing chat with mandatory CAS (`expected_revision >= 1`).
    async fn append_chat_message(
        &self,
        _request: AppendChatMessageRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        Err(DomainError::InternalError(
            "append_chat_message is not implemented for this repository".into(),
        ))
    }

    /// Updates a single message row in-place with mandatory CAS (`expected_revision >= 1`) and cold-swipe restore.
    async fn update_chat_message(
        &self,
        _request: UpdateChatMessageRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        Err(DomainError::InternalError(
            "update_chat_message is not implemented for this repository".into(),
        ))
    }

    /// Deletes selected message rows and compacts subsequent `msg_idx` values atomically with mandatory CAS (`expected_revision >= 1`).
    async fn delete_chat_messages(
        &self,
        _request: DeleteChatMessagesRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        Err(DomainError::InternalError(
            "delete_chat_messages is not implemented for this repository".into(),
        ))
    }

    /// Switches the active swipe on a single persisted message row directly from SQLite with mandatory CAS (`expected_revision >= 1`).
    async fn switch_chat_swipe(
        &self,
        _request: SwitchChatSwipeRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        Err(DomainError::InternalError(
            "switch_chat_swipe is not implemented for this repository".into(),
        ))
    }

    /// Directly updates chat header metadata (or a single extension namespace) in one O(1) call with mandatory CAS (`expected_revision >= 1`).
    async fn update_chat_metadata(
        &self,
        _request: UpdateChatMetadataRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        Err(DomainError::InternalError(
            "update_chat_metadata is not implemented for this repository".into(),
        ))
    }
}
