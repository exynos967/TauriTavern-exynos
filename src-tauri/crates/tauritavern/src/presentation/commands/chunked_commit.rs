use std::sync::Arc;

use serde::Deserialize;
use tauri::{ResourceId, Runtime, State, Webview};

use crate::app::AppState;
use crate::presentation::commands::chunk_body::{
    chunk_bytes_from_request, commit_domain_header, commit_headers,
};
use crate::presentation::commands::helpers::to_json_value;
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use tt_application::dto::settings_dto::{UserSettingsRevisionDto, UserSettingsSaveResultDto};
use tt_application::dto::world_info_dto::WorldInfoCommitResultDto;
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::extension_store_service::ExtensionStoreService;
use tt_application::services::settings_service::SettingsService;
use tt_application::services::world_info_service::WorldInfoService;
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::chat::ChatCommitResult;
use tt_contracts::extension_store::WriteOperation;
use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkedCommitDomain {
    Chat,
    Settings,
    WorldInfo,
    ExtensionStore,
}

impl ChunkedCommitDomain {
    fn parse_header(raw: &str) -> Result<Self, CommandError> {
        match raw.trim() {
            "chat" => Ok(Self::Chat),
            "settings" => Ok(Self::Settings),
            "world_info" => Ok(Self::WorldInfo),
            "extension_store" => Ok(Self::ExtensionStore),
            other => Err(CommandError::BadRequest(format!(
                "Unknown chunked commit domain: {other}"
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ChatCommitOperationDto {
    Payload {
        force: bool,
        #[serde(rename = "coldSourceId")]
        cold_source_id: Option<ResourceId>,
    },
    Metadata,
    MetadataExtension {
        namespace: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "domain", rename_all = "snake_case")]
pub enum BeginChunkedCommitRequest {
    Chat {
        target: ChatHistoryLocator,
        operation: ChatCommitOperationDto,
        #[serde(default, rename = "expectedRevision")]
        expected_revision: Option<i64>,
    },
    Settings {
        #[serde(default, rename = "expectedRevision")]
        expected_revision: Option<UserSettingsRevisionDto>,
    },
    WorldInfo {
        #[serde(default, rename = "expectedRevision")]
        expected_revision: Option<i64>,
    },
    ExtensionStore {
        namespace: String,
        key: String,
        #[serde(default)]
        table: Option<String>,
        operation: WriteOperation,
    },
}

#[derive(Deserialize)]
#[serde(tag = "domain", rename_all = "snake_case")]
pub enum FinishChunkedCommitRequest {
    Chat {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "expectedSize")]
        expected_size: u64,
        #[serde(default, rename = "commitReason")]
        commit_reason: CurrentCommitReason,
    },
    Settings {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "expectedSize")]
        expected_size: u64,
    },
    WorldInfo {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "expectedSize")]
        expected_size: u64,
    },
    ExtensionStore {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "expectedSize")]
        expected_size: u64,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbortChunkedCommitRequest {
    pub domain: ChunkedCommitDomain,
    pub session_id: String,
}

#[tauri::command]
pub async fn begin_chunked_commit<R: Runtime>(
    request: BeginChunkedCommitRequest,
    webview: Webview<R>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CommitBegin, CommandError> {
    match request {
        BeginChunkedCommitRequest::Chat {
            target,
            operation,
            expected_revision,
        } => {
            let operation = match operation {
                ChatCommitOperationDto::Payload {
                    force,
                    cold_source_id,
                } => ChatCommitOperation::Payload {
                    force,
                    cold_source: cold_source_id
                        .map(|id| super::chat_swipe_commands::commit_source(&webview, id))
                        .transpose()?,
                },
                ChatCommitOperationDto::Metadata => ChatCommitOperation::Metadata,
                ChatCommitOperationDto::MetadataExtension { namespace } => {
                    ChatCommitOperation::MetadataExtension { namespace }
                }
            };
            app_state
                .services
                .library
                .chat_commit_service
                .begin_with_expected_revision(target, operation, expected_revision)
                .await
                .map_err(Into::into)
        }
        BeginChunkedCommitRequest::Settings { expected_revision } => app_state
            .services
            .library
            .settings_service
            .begin_commit(expected_revision)
            .await
            .map_err(Into::into),
        BeginChunkedCommitRequest::WorldInfo { expected_revision } => app_state
            .services
            .library
            .world_info_service
            .begin_commit_with_expected_revision(expected_revision)
            .await
            .map_err(Into::into),
        BeginChunkedCommitRequest::ExtensionStore {
            namespace,
            key,
            table,
            operation,
        } => app_state
            .services
            .library
            .extension_store_service
            .begin_commit(&namespace, table.as_deref(), &key, operation)
            .await
            .map_err(Into::into),
    }
}

#[tauri::command]
pub async fn append_chunked_commit_chunk(
    request: tauri::ipc::Request<'_>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<u64, CommandError> {
    let domain = ChunkedCommitDomain::parse_header(commit_domain_header(&request)?)?;
    match domain {
        ChunkedCommitDomain::Chat => {
            append_commit_chunk(&*app_state.services.library.chat_commit_service, request).await
        }
        ChunkedCommitDomain::Settings => {
            append_commit_chunk(&*app_state.services.library.settings_service, request).await
        }
        ChunkedCommitDomain::WorldInfo => {
            append_commit_chunk(&*app_state.services.library.world_info_service, request).await
        }
        ChunkedCommitDomain::ExtensionStore => {
            append_commit_chunk(
                &*app_state.services.library.extension_store_service,
                request,
            )
            .await
        }
    }
}

#[tauri::command]
pub async fn finish_chunked_commit(
    request: FinishChunkedCommitRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<serde_json::Value, CommandError> {
    match request {
        FinishChunkedCommitRequest::Chat {
            session_id,
            expected_size,
            commit_reason,
        } => {
            let result = finish_commit(
                &*app_state.services.library.chat_commit_service,
                &session_id,
                expected_size,
                commit_reason,
            )
            .await?;
            to_json_value(result)
        }
        FinishChunkedCommitRequest::Settings {
            session_id,
            expected_size,
        } => {
            let result = finish_commit(
                &*app_state.services.library.settings_service,
                &session_id,
                expected_size,
                (),
            )
            .await?;
            to_json_value(result)
        }
        FinishChunkedCommitRequest::WorldInfo {
            session_id,
            expected_size,
        } => {
            let result = finish_commit(
                &*app_state.services.library.world_info_service,
                &session_id,
                expected_size,
                (),
            )
            .await?;
            to_json_value(result)
        }
        FinishChunkedCommitRequest::ExtensionStore {
            session_id,
            expected_size,
        } => {
            finish_commit(
                &*app_state.services.library.extension_store_service,
                &session_id,
                expected_size,
                (),
            )
            .await?;
            Ok(serde_json::Value::Null)
        }
    }
}

#[tauri::command]
pub async fn abort_chunked_commit(
    request: AbortChunkedCommitRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    match request.domain {
        ChunkedCommitDomain::Chat => {
            abort_commit(
                &*app_state.services.library.chat_commit_service,
                &request.session_id,
            )
            .await
        }
        ChunkedCommitDomain::Settings => {
            abort_commit(
                &*app_state.services.library.settings_service,
                &request.session_id,
            )
            .await
        }
        ChunkedCommitDomain::WorldInfo => {
            abort_commit(
                &*app_state.services.library.world_info_service,
                &request.session_id,
            )
            .await
        }
        ChunkedCommitDomain::ExtensionStore => {
            abort_commit(
                &*app_state.services.library.extension_store_service,
                &request.session_id,
            )
            .await
        }
    }
}

/// Shared presentation-layer adapter unifying the append/finish/abort phase of
/// chunked byte commits across ExtensionStore, WorldInfo, Settings, and Chat.
trait ChunkedCommitService {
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

async fn append_commit_chunk<S: ChunkedCommitService>(
    service: &S,
    request: tauri::ipc::Request<'_>,
) -> Result<u64, CommandError> {
    let (session_id, offset) = commit_headers(&request)?;
    let bytes = chunk_bytes_from_request(&request)?;
    service.append_chunk(session_id, offset, &bytes).await
}

async fn finish_commit<S: ChunkedCommitService>(
    service: &S,
    session_id: &str,
    expected_size: u64,
    input: S::FinishInput,
) -> Result<S::FinishOutput, CommandError> {
    service
        .finish_session(session_id, expected_size, input)
        .await
}

async fn abort_commit<S: ChunkedCommitService>(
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn begin_request_deserializes_all_four_domains_with_optional_fields() {
        let chat_req: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "chat",
            "target": {
                "kind": "character",
                "characterId": "Alice",
                "fileName": "chat_1.jsonl"
            },
            "operation": {
                "kind": "payload",
                "force": false,
                "coldSourceId": 42
            },
            "expectedRevision": 7
        }))
        .expect("chat begin request");
        assert!(matches!(
            chat_req,
            BeginChunkedCommitRequest::Chat {
                target: ChatHistoryLocator::Character { ref character_id, ref file_name },
                operation: ChatCommitOperationDto::Payload { force: false, cold_source_id: Some(42) },
                expected_revision: Some(7),
            } if character_id == "Alice" && file_name == "chat_1.jsonl"
        ));

        let chat_minimal: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "chat",
            "target": { "kind": "group", "chatId": "grp-1" },
            "operation": { "kind": "metadata" }
        }))
        .expect("chat minimal begin request");
        assert!(matches!(
            chat_minimal,
            BeginChunkedCommitRequest::Chat {
                target: ChatHistoryLocator::Group { ref chat_id },
                operation: ChatCommitOperationDto::Metadata,
                expected_revision: None,
            } if chat_id == "grp-1"
        ));

        let settings_with_rev: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "settings",
            "expectedRevision": {
                "hash_algorithm": "sha256",
                "settings_hash": "abc123"
            }
        }))
        .expect("settings begin with revision");
        assert!(matches!(
            settings_with_rev,
            BeginChunkedCommitRequest::Settings {
                expected_revision: Some(ref rev)
            } if rev.hash_algorithm == "sha256" && rev.settings_hash == "abc123"
        ));

        let settings_null: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "settings",
            "expectedRevision": null
        }))
        .expect("settings begin with null revision");
        assert!(matches!(
            settings_null,
            BeginChunkedCommitRequest::Settings {
                expected_revision: None
            }
        ));

        let world_info_with_rev: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "world_info",
            "expectedRevision": 3
        }))
        .expect("world_info begin with revision");
        assert!(matches!(
            world_info_with_rev,
            BeginChunkedCommitRequest::WorldInfo {
                expected_revision: Some(3)
            }
        ));

        let world_info_default: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "world_info"
        }))
        .expect("world_info begin without revision");
        assert!(matches!(
            world_info_default,
            BeginChunkedCommitRequest::WorldInfo {
                expected_revision: None
            }
        ));

        let ext_with_table: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "extension_store",
            "namespace": "ext.ns",
            "key": "state",
            "table": "custom",
            "operation": "setJson"
        }))
        .expect("extension_store begin with table");
        assert!(matches!(
            ext_with_table,
            BeginChunkedCommitRequest::ExtensionStore {
                ref namespace,
                ref key,
                table: Some(ref table),
                operation: WriteOperation::SetJson,
            } if namespace == "ext.ns" && key == "state" && table == "custom"
        ));

        let ext_without_table: BeginChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "extension_store",
            "namespace": "ext.ns",
            "key": "blob.bin",
            "operation": "setBlob"
        }))
        .expect("extension_store begin without table");
        assert!(matches!(
            ext_without_table,
            BeginChunkedCommitRequest::ExtensionStore {
                ref namespace,
                ref key,
                table: None,
                operation: WriteOperation::SetBlob,
            } if namespace == "ext.ns" && key == "blob.bin"
        ));
    }

    #[test]
    fn finish_and_abort_requests_deserialize_all_four_domains_and_reject_unknown() {
        let chat_finish_default: FinishChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "chat",
            "sessionId": "sess-chat-1",
            "expectedSize": 1024
        }))
        .expect("chat finish with default commitReason");
        assert!(matches!(
            chat_finish_default,
            FinishChunkedCommitRequest::Chat {
                ref session_id,
                expected_size: 1024,
                commit_reason: CurrentCommitReason::Mutation,
            } if session_id == "sess-chat-1"
        ));

        let chat_finish_explicit: FinishChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "chat",
            "sessionId": "sess-chat-2",
            "expectedSize": 2048,
            "commitReason": "generationCheckpoint"
        }))
        .expect("chat finish with explicit commitReason");
        assert!(matches!(
            chat_finish_explicit,
            FinishChunkedCommitRequest::Chat {
                ref session_id,
                expected_size: 2048,
                commit_reason: CurrentCommitReason::GenerationCheckpoint,
            } if session_id == "sess-chat-2"
        ));

        let settings_finish: FinishChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "settings",
            "sessionId": "sess-settings",
            "expectedSize": 512
        }))
        .expect("settings finish");
        assert!(matches!(
            settings_finish,
            FinishChunkedCommitRequest::Settings {
                ref session_id,
                expected_size: 512,
            } if session_id == "sess-settings"
        ));

        let world_finish: FinishChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "world_info",
            "sessionId": "sess-wi",
            "expectedSize": 256
        }))
        .expect("world_info finish");
        assert!(matches!(
            world_finish,
            FinishChunkedCommitRequest::WorldInfo {
                ref session_id,
                expected_size: 256,
            } if session_id == "sess-wi"
        ));

        let ext_finish: FinishChunkedCommitRequest = serde_json::from_value(json!({
            "domain": "extension_store",
            "sessionId": "sess-ext",
            "expectedSize": 64
        }))
        .expect("extension_store finish");
        assert!(matches!(
            ext_finish,
            FinishChunkedCommitRequest::ExtensionStore {
                ref session_id,
                expected_size: 64,
            } if session_id == "sess-ext"
        ));

        for (raw, expected) in [
            ("chat", ChunkedCommitDomain::Chat),
            ("settings", ChunkedCommitDomain::Settings),
            ("world_info", ChunkedCommitDomain::WorldInfo),
            ("extension_store", ChunkedCommitDomain::ExtensionStore),
        ] {
            let abort: AbortChunkedCommitRequest = serde_json::from_value(json!({
                "domain": raw,
                "sessionId": format!("sess-{raw}")
            }))
            .expect("abort request");
            assert_eq!(abort.domain, expected);
            assert_eq!(abort.session_id, format!("sess-{raw}"));
            assert_eq!(
                ChunkedCommitDomain::parse_header(raw).expect("valid header"),
                expected
            );
        }

        assert!(
            serde_json::from_value::<BeginChunkedCommitRequest>(json!({
                "domain": "unknown_domain"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<FinishChunkedCommitRequest>(json!({
                "domain": "unknown_domain",
                "sessionId": "s",
                "expectedSize": 1
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<AbortChunkedCommitRequest>(json!({
                "domain": "unknown_domain",
                "sessionId": "s"
            }))
            .is_err()
        );
        assert!(matches!(
            ChunkedCommitDomain::parse_header("unknown_domain"),
            Err(CommandError::BadRequest(msg)) if msg.contains("unknown_domain")
        ));
    }
}
