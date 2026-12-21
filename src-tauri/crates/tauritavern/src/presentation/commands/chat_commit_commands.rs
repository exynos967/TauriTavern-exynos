use std::sync::Arc;

use serde::Deserialize;
use tauri::{ResourceId, Runtime, State, Webview};

use crate::app::AppState;
use crate::presentation::commands::chunked_commit::{
    abort_commit, append_commit_chunk, finish_commit,
};
use crate::presentation::errors::CommandError;
use tt_application::dto::chat_history_dto::{ChatHistoryLocator, CurrentCommitReason};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::chat::{
    AppendChatMessageRequest, ChatCommitResult, DeleteChatMessagesRequest, SwitchChatSwipeRequest,
    UpdateChatMessageRequest, UpdateChatMetadataRequest,
};
use tt_ports::repositories::chat_commit_repository::ChatCommitOperation;

#[derive(Deserialize)]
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

#[tauri::command]
pub async fn begin_chat_commit<R: Runtime>(
    target: ChatHistoryLocator,
    operation: ChatCommitOperationDto,
    expected_revision: Option<i64>,
    webview: Webview<R>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<CommitBegin, CommandError> {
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

#[tauri::command]
pub async fn append_chat_commit_chunk(
    request: tauri::ipc::Request<'_>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<u64, CommandError> {
    append_commit_chunk(&*app_state.services.library.chat_commit_service, request).await
}

#[tauri::command]
pub async fn finish_chat_commit(
    session_id: String,
    expected_size: u64,
    commit_reason: CurrentCommitReason,
    app_state: State<'_, Arc<AppState>>,
) -> Result<tt_contracts::chat::ChatCommitResult, CommandError> {
    finish_commit(
        &*app_state.services.library.chat_commit_service,
        &session_id,
        expected_size,
        commit_reason,
    )
    .await
}

#[tauri::command]
pub async fn abort_chat_commit(
    session_id: String,
    app_state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    abort_commit(
        &*app_state.services.library.chat_commit_service,
        &session_id,
    )
    .await
}

fn require_expected_revision(
    command: &str,
    expected_revision: Option<i64>,
) -> Result<i64, CommandError> {
    match expected_revision {
        Some(rev) if rev >= 1 => Ok(rev),
        Some(rev) => Err(CommandError::BadRequest(format!(
            "{command} requires a positive expectedRevision (>= 1), got {rev}"
        ))),
        None => Err(CommandError::BadRequest(format!(
            "{command} requires expectedRevision (>= 1)"
        ))),
    }
}

#[tauri::command]
pub async fn append_chat_message(
    target: ChatHistoryLocator,
    message_json: String,
    metadata_json: Option<String>,
    expected_revision: Option<i64>,
    commit_reason: Option<CurrentCommitReason>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCommitResult, CommandError> {
    let expected_revision = require_expected_revision("append_chat_message", expected_revision)?;
    app_state
        .services
        .library
        .chat_commit_service
        .append_chat_message(
            AppendChatMessageRequest {
                target,
                message_json,
                metadata_json,
                expected_revision,
            },
            commit_reason.unwrap_or_default(),
        )
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn update_chat_message(
    target: ChatHistoryLocator,
    msg_idx: usize,
    message_json: String,
    metadata_json: Option<String>,
    expected_revision: Option<i64>,
    commit_reason: Option<CurrentCommitReason>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCommitResult, CommandError> {
    let expected_revision = require_expected_revision("update_chat_message", expected_revision)?;
    app_state
        .services
        .library
        .chat_commit_service
        .update_chat_message(
            UpdateChatMessageRequest {
                target,
                msg_idx,
                message_json,
                metadata_json,
                expected_revision,
            },
            commit_reason.unwrap_or_default(),
        )
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn delete_chat_messages(
    target: ChatHistoryLocator,
    msg_indices: Vec<usize>,
    metadata_json: Option<String>,
    expected_revision: Option<i64>,
    commit_reason: Option<CurrentCommitReason>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCommitResult, CommandError> {
    let expected_revision = require_expected_revision("delete_chat_messages", expected_revision)?;
    app_state
        .services
        .library
        .chat_commit_service
        .delete_chat_messages(
            DeleteChatMessagesRequest {
                target,
                msg_indices,
                metadata_json,
                expected_revision,
            },
            commit_reason.unwrap_or_default(),
        )
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn switch_chat_swipe(
    target: ChatHistoryLocator,
    msg_idx: usize,
    swipe_id: usize,
    metadata_json: Option<String>,
    expected_revision: Option<i64>,
    commit_reason: Option<CurrentCommitReason>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCommitResult, CommandError> {
    let expected_revision = require_expected_revision("switch_chat_swipe", expected_revision)?;
    app_state
        .services
        .library
        .chat_commit_service
        .switch_chat_swipe(
            SwitchChatSwipeRequest {
                target,
                msg_idx,
                swipe_id,
                metadata_json,
                expected_revision,
            },
            commit_reason.unwrap_or_default(),
        )
        .await
        .map_err(Into::into)
}

#[tauri::command]
pub async fn update_chat_metadata(
    target: ChatHistoryLocator,
    metadata_json: String,
    namespace: Option<String>,
    expected_revision: Option<i64>,
    commit_reason: Option<CurrentCommitReason>,
    app_state: State<'_, Arc<AppState>>,
) -> Result<ChatCommitResult, CommandError> {
    let expected_revision = require_expected_revision("update_chat_metadata", expected_revision)?;
    app_state
        .services
        .library
        .chat_commit_service
        .update_chat_metadata(
            UpdateChatMetadataRequest {
                target,
                metadata_json,
                namespace,
                expected_revision,
            },
            commit_reason.unwrap_or_default(),
        )
        .await
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_expected_revision_rejects_missing_and_non_positive_values_for_all_granular_commands()
    {
        for cmd in [
            "append_chat_message",
            "update_chat_message",
            "delete_chat_messages",
            "switch_chat_swipe",
            "update_chat_metadata",
        ] {
            assert!(matches!(
                require_expected_revision(cmd, None),
                Err(CommandError::BadRequest(msg)) if msg.contains(cmd) && msg.contains("expectedRevision")
            ));
            for invalid in [0, -1, -99] {
                assert!(matches!(
                    require_expected_revision(cmd, Some(invalid)),
                    Err(CommandError::BadRequest(msg)) if msg.contains(cmd) && msg.contains("expectedRevision")
                ));
            }
            assert_eq!(require_expected_revision(cmd, Some(1)).unwrap(), 1);
            assert_eq!(require_expected_revision(cmd, Some(7)).unwrap(), 7);
        }
    }
}
