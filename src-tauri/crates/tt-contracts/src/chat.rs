use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatVariableProjection {
    pub state_id: String,
    pub variables: serde_json::Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_world_info: Option<Value>,
    pub message_index: usize,
    pub swipe_id: usize,
    #[serde(default)]
    pub pointer_written: bool,
}

/// Authoritative result of a committed chat mutation, always carrying the new monotonic SQLite
/// revision and flattening any reconciled variable projection for legacy frontend callers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatCommitResult {
    pub revision: i64,
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<ChatVariableProjection>,
}

/// Request to append a single chat message to an existing chat with required CAS revision guard.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppendChatMessageRequest {
    pub target: ChatTarget,
    pub message_json: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<String>,
    pub expected_revision: i64,
}

/// Request to update a single chat message row by 0-based `msg_idx` with required CAS revision guard.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChatMessageRequest {
    pub target: ChatTarget,
    pub msg_idx: usize,
    pub message_json: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<String>,
    pub expected_revision: i64,
}

/// Request to delete one or more chat messages by 0-based `msg_idx` and compact subsequent indices.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteChatMessagesRequest {
    pub target: ChatTarget,
    pub msg_indices: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<String>,
    pub expected_revision: i64,
}

/// Request to switch the active swipe on a single persisted chat message directly in SQLite.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchChatSwipeRequest {
    pub target: ChatTarget,
    pub msg_idx: usize,
    pub swipe_id: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_json: Option<String>,
    pub expected_revision: i64,
}

/// Request to update a chat's header metadata (or a single extension namespace) directly in one call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChatMetadataRequest {
    pub target: ChatTarget,
    pub metadata_json: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub expected_revision: i64,
}

/// Unified locator for character and group chat payloads across ports, application, and IPC.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ChatTarget {
    #[serde(rename = "character")]
    Character {
        #[serde(rename = "characterId")]
        character_id: String,
        #[serde(rename = "fileName")]
        file_name: String,
    },
    #[serde(rename = "group")]
    Group {
        #[serde(rename = "chatId")]
        chat_id: String,
    },
}

impl fmt::Display for ChatTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Character {
                character_id,
                file_name,
            } => write!(f, "{character_id}/{file_name}"),
            Self::Group { chat_id } => write!(f, "group:{chat_id}"),
        }
    }
}

/// Chat search result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSearchResult {
    pub character_name: String,
    pub file_name: String,
    pub file_size: u64,
    pub message_count: usize,
    pub preview: String,
    pub date: i64,
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_metadata: Option<Box<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

/// Current file identity, read independently of rebuildable directory summaries.
#[derive(Debug, Clone)]
pub struct CharacterChatIdentity {
    pub file_name: String,
    pub integrity: Option<String>,
}

/// Metadata-only entry for the chat backup catalog.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatBackupCatalogEntry {
    pub file_name: String,
    pub stored_size: u64,
    pub backup_date: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_count: Option<usize>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatBackupStorageStats {
    pub original_bytes: u64,
    pub stored_bytes: u64,
}

/// Pinned character chat reference used by recent-chat queries.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct PinnedCharacterChat {
    pub character_name: String,
    pub file_name: String,
}

/// Pinned group chat reference used by recent-chat queries.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct PinnedGroupChat {
    pub chat_id: String,
}

/// Cursor for paged JSONL chat payload reads.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ChatPayloadCursor {
    pub offset: u64,
    pub size: u64,
    pub modified_millis: i64,
}

/// Tail page for a chat JSONL payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPayloadTail {
    pub header: String,
    pub lines: Vec<String>,
    pub cursor: ChatPayloadCursor,
    pub has_more_before: bool,
}

/// Chunk returned for pagination requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatPayloadChunk {
    pub lines: Vec<String>,
    pub cursor: ChatPayloadCursor,
    pub has_more_before: bool,
}

/// Chat message role used by locate, read, and search operations.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum ChatMessageRole {
    User,
    Assistant,
    System,
    Tool,
}

/// Query for locating the last matching message in a chat payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FindLastMessageQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ChatMessageRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_top_level_keys: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_extra_keys: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_limit: Option<usize>,
}

/// Located message result with a 0-based absolute message index.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocatedChatMessage {
    pub index: usize,
    pub message: Value,
}

/// Filters for chat message search queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessageSearchFilters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<ChatMessageRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_index: Option<usize>,
    /// Maximum number of messages scanned from the end of the chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_limit: Option<usize>,
}

/// Query payload for searching messages inside a chat.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessageSearchQuery {
    /// Internal text view; never accepted from serialized requests.
    #[serde(skip)]
    pub macro_engine: Option<std::sync::Arc<tt_domain::macro_engine::MacroEngine>>,
    pub query: String,
    pub limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<ChatMessageSearchFilters>,
}

/// One chat message loaded by absolute 0-based message index.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessageReadItem {
    pub index: usize,
    pub role: ChatMessageRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_date: Option<String>,
    pub text: String,
}

/// Result for reading selected messages from a chat payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessagesReadResult {
    pub total_messages: usize,
    pub messages: Vec<ChatMessageReadItem>,
}

/// Search hit returned for chat message search queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessageSearchHit {
    pub index: usize,
    pub score: f32,
    pub snippet: String,
    pub role: ChatMessageRole,
    pub text: String,
}
