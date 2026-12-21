use crate::presentation::commands::chunk_body::{chunk_bytes_from_request, commit_headers};
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_history_dto::CurrentCommitReason;
use tt_application::dto::settings_dto::UserSettingsSaveResultDto;
use tt_application::dto::world_info_dto::WorldInfoCommitResultDto;
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::extension_store_service::ExtensionStoreService;
use tt_application::services::settings_service::SettingsService;
use tt_application::services::world_info_service::WorldInfoService;
use tt_contracts::chat::ChatCommitResult;

/// Shared presentation-layer adapter unifying the append/finish/abort phase of
/// chunked byte commits across ExtensionStore, WorldInfo, Settings, and Chat.
pub(super) trait ChunkedCommitService {
    type FinishInput;
    type FinishOutput;

    async fn append_chunk(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, CommandError>;

    async fn finish_session(
        &self,
        session_id: &str,
        expected_size: u64,
        input: Self::FinishInput,
    ) -> Result<Self::FinishOutput, CommandError>;

    async fn abort_session(&self, session_id: &str) -> Result<(), CommandError>;
}

pub(super) async fn append_commit_chunk<S: ChunkedCommitService>(
    service: &S,
    request: tauri::ipc::Request<'_>,
) -> Result<u64, CommandError> {
    let (session_id, offset) = commit_headers(&request)?;
    let bytes = chunk_bytes_from_request(&request)?;
    service.append_chunk(session_id, offset, &bytes).await
}

pub(super) async fn finish_commit<S: ChunkedCommitService>(
    service: &S,
    session_id: &str,
    expected_size: u64,
    input: S::FinishInput,
) -> Result<S::FinishOutput, CommandError> {
    service
        .finish_session(session_id, expected_size, input)
        .await
}

pub(super) async fn abort_commit<S: ChunkedCommitService>(
    service: &S,
    session_id: &str,
) -> Result<(), CommandError> {
    service.abort_session(session_id).await
}

impl ChunkedCommitService for ExtensionStoreService {
    type FinishInput = ();
    type FinishOutput = ();

    async fn append_chunk(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, CommandError> {
        self.append_commit(session_id, offset, bytes)
            .await
            .map_err(Into::into)
    }

    async fn finish_session(
        &self,
        session_id: &str,
        expected_size: u64,
        _input: (),
    ) -> Result<(), CommandError> {
        self.finish_commit(session_id, expected_size)
            .await
            .map_err(Into::into)
    }

    async fn abort_session(&self, session_id: &str) -> Result<(), CommandError> {
        self.abort_commit(session_id).await.map_err(Into::into)
    }
}

impl ChunkedCommitService for WorldInfoService {
    type FinishInput = ();
    type FinishOutput = WorldInfoCommitResultDto;

    async fn append_chunk(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, CommandError> {
        self.append_commit(session_id, offset, bytes)
            .await
            .map_err(Into::into)
    }

    async fn finish_session(
        &self,
        session_id: &str,
        expected_size: u64,
        _input: (),
    ) -> Result<WorldInfoCommitResultDto, CommandError> {
        self.finish_commit_with_revision(session_id, expected_size)
            .await
            .map_err(Into::into)
    }

    async fn abort_session(&self, session_id: &str) -> Result<(), CommandError> {
        self.abort_commit(session_id).await.map_err(Into::into)
    }
}

impl ChunkedCommitService for SettingsService {
    type FinishInput = ();
    type FinishOutput = UserSettingsSaveResultDto;

    async fn append_chunk(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, CommandError> {
        self.append_commit(session_id, offset, bytes)
            .await
            .map_err(Into::into)
    }

    async fn finish_session(
        &self,
        session_id: &str,
        expected_size: u64,
        _input: (),
    ) -> Result<UserSettingsSaveResultDto, CommandError> {
        self.finish_commit(session_id, expected_size)
            .await
            .map_err(Into::into)
    }

    async fn abort_session(&self, session_id: &str) -> Result<(), CommandError> {
        self.abort_commit(session_id).await.map_err(Into::into)
    }
}

impl ChunkedCommitService for ChatCommitService {
    type FinishInput = CurrentCommitReason;
    type FinishOutput = ChatCommitResult;

    async fn append_chunk(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, CommandError> {
        self.append(session_id, offset, bytes)
            .await
            .map_err(Into::into)
    }

    async fn finish_session(
        &self,
        session_id: &str,
        expected_size: u64,
        commit_reason: CurrentCommitReason,
    ) -> Result<ChatCommitResult, CommandError> {
        self.finish_with_revision(session_id, expected_size, commit_reason)
            .await
            .map_err(Into::into)
    }

    async fn abort_session(&self, session_id: &str) -> Result<(), CommandError> {
        self.abort(session_id).await.map_err(Into::into)
    }
}
