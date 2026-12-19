//! Unified fail-fast chat & group-chat payload loader and absolute-index message reader.
//!
//! Enforces a single truth across `ContextCompilerService`, `PromptTemplateService`,
//! `TavernHelperService`, and `AgentRuntimeService`:
//! - Explicit `DomainError::NotFound` returns an empty chat (`(None, Vec::new())`).
//! - Any storage error, invalid header JSON, or corrupt JSONL message line fails fast
//!   with exact chat locator and absolute 0-based message index context.
//! - Group chats paginate backward across all pages so chats exceeding any single page
//!   size retain complete history and exact absolute indices.

use serde_json::Value;
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentChatRef;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;

const GROUP_CHAT_PAGE_SIZE: usize = 5_000;

/// Loads the full chat header (if present) and all parsed JSONL messages in exact 0-based
/// absolute order. Returns `(None, Vec::new())` ONLY when the chat does not exist (`NotFound`).
pub(crate) async fn load_chat_header_and_messages(
    chat_ref: &AgentChatRef,
    chat_repository: &dyn ChatRepository,
    group_chat_repository: &dyn GroupChatRepository,
) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
    match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => {
            let records = match chat_repository
                .get_chat_payload(character_id, file_name)
                .await
            {
                Ok(recs) => recs,
                Err(DomainError::NotFound(_)) => return Ok((None, Vec::new())),
                Err(err) => return Err(ApplicationError::from(err)),
            };
            split_header_and_messages(records)
        }
        AgentChatRef::Group { chat_id } => {
            load_full_group_chat_header_and_messages(chat_id, group_chat_repository).await
        }
    }
}

/// Reads a single raw JSON message by exact 0-based absolute index for either character or group chats.
/// Returns `Ok(None)` when the chat exists but `index` is out of bounds; fails fast on storage or JSON errors.
pub(crate) async fn read_raw_message_by_index(
    chat_ref: &AgentChatRef,
    index: usize,
    chat_repository: &dyn ChatRepository,
    group_chat_repository: &dyn GroupChatRepository,
) -> Result<Option<Value>, ApplicationError> {
    let raw = match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => {
            chat_repository
                .get_character_chat_raw_message(character_id, file_name, index)
                .await
        }
        AgentChatRef::Group { chat_id } => {
            group_chat_repository
                .get_group_chat_raw_message(chat_id, index)
                .await
        }
    };
    raw.map_err(ApplicationError::from)
}

async fn load_full_group_chat_header_and_messages(
    chat_id: &str,
    group_chat_repository: &dyn GroupChatRepository,
) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
    let tail = match group_chat_repository
        .get_group_chat_payload_tail_lines(chat_id, GROUP_CHAT_PAGE_SIZE)
        .await
    {
        Ok(tail) => tail,
        Err(DomainError::NotFound(_)) => return Ok((None, Vec::new())),
        Err(err) => return Err(ApplicationError::from(err)),
    };

    let header = if tail.header.trim().is_empty() {
        None
    } else {
        let parsed = serde_json::from_str::<Value>(&tail.header).map_err(|err| {
            ApplicationError::ValidationError(format!(
                "Invalid group chat header JSON for `group:{chat_id}`: {err}"
            ))
        })?;
        Some(parsed)
    };

    let mut pages: Vec<(usize, Vec<String>)> = vec![(tail.cursor.offset as usize, tail.lines)];
    let mut cursor = tail.cursor;
    let mut has_more = tail.has_more_before;

    while has_more {
        let chunk = group_chat_repository
            .get_group_chat_payload_before_lines(chat_id, cursor, GROUP_CHAT_PAGE_SIZE)
            .await
            .map_err(ApplicationError::from)?;
        if chunk.lines.is_empty() {
            if chunk.has_more_before {
                return Err(ApplicationError::InternalError(format!(
                    "Group chat pagination stalled before offset {} for `group:{chat_id}`",
                    cursor.offset
                )));
            }
            break;
        }
        let page_start = chunk.cursor.offset as usize;
        pages.push((page_start, chunk.lines));
        cursor = chunk.cursor;
        has_more = chunk.has_more_before;
    }

    pages.reverse();
    let total_lines: usize = pages.iter().map(|(_, lines)| lines.len()).sum();
    let mut messages = Vec::with_capacity(total_lines);
    for (page_start, lines) in pages {
        for (rel_idx, line) in lines.into_iter().enumerate() {
            let abs_idx = page_start + rel_idx;
            let parsed = serde_json::from_str::<Value>(&line).map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "Invalid JSONL message at index {abs_idx} for `group:{chat_id}`: {err}"
                ))
            })?;
            messages.push(parsed);
        }
    }

    Ok((header, messages))
}

fn split_header_and_messages(
    records: Vec<Value>,
) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
    if records.is_empty() {
        return Ok((None, Vec::new()));
    }
    let first_is_header = records[0].get("chat_metadata").is_some()
        || (records[0].get("mes").is_none() && records[0].get("is_user").is_none());
    if first_is_header {
        let mut iter = records.into_iter();
        let header = iter.next();
        Ok((header, iter.collect()))
    } else {
        Ok((None, records))
    }
}

use crate::errors::ApplicationError;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use async_trait::async_trait;
    use serde_json::value::RawValue;
    use serde_json::{Value, json};
    use tt_contracts::chat::{
        CharacterChatIdentity, ChatBackupCatalogEntry, ChatMessageSearchHit,
        ChatMessageSearchQuery, ChatMessagesReadResult, ChatPayloadChunk, ChatPayloadCursor,
        ChatPayloadTail, ChatSearchResult, FindLastMessageQuery, LocatedChatMessage,
        PinnedCharacterChat, PinnedGroupChat,
    };
    use tt_domain::errors::DomainError;
    use tt_domain::models::agent::AgentChatRef;
    use tt_domain::models::chat::{Chat, ChatMessage};
    use tt_ports::byte_reader::ByteReader;
    use tt_ports::repositories::chat_repository::ChatRepository;
    use tt_ports::repositories::group_chat_repository::GroupChatRepository;

    use super::load_chat_header_and_messages;

    struct DummyChatRepo;

    #[async_trait]
    impl ChatRepository for DummyChatRepo {
        async fn save(&self, _: &Chat) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn get_chat(&self, _: &str, _: &str) -> Result<Chat, DomainError> {
            unreachable!()
        }
        async fn delete_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn rename_chat(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
            unreachable!()
        }
        async fn add_message(&self, _: &str, _: &str, _: ChatMessage) -> Result<Chat, DomainError> {
            unreachable!()
        }
        async fn search_chats(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unreachable!()
        }
        async fn list_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unreachable!()
        }
        async fn list_recent_chat_summaries(
            &self,
            _: Option<&str>,
            _: bool,
            _: usize,
            _: &[PinnedCharacterChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unreachable!()
        }
        async fn backup_chat(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn backup_chat_automatic(&self, _: &str, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
            unreachable!()
        }
        async fn list_chat_backup_catalog(
            &self,
        ) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
            unreachable!()
        }
        async fn open_chat_backup_download(
            &self,
            _: &str,
        ) -> Result<Box<dyn ByteReader>, DomainError> {
            unreachable!()
        }
        async fn restore_character_chat_backup(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unreachable!()
        }
        async fn delete_chat_backup(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn get_chat_payload(
            &self,
            _: &str,
            file_name: &str,
        ) -> Result<Vec<Value>, DomainError> {
            match file_name {
                "missing" => Err(DomainError::NotFound("missing".to_string())),
                _ => Err(DomainError::InternalError("disk io boom".to_string())),
            }
        }
        async fn get_chat_payload_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
            unreachable!()
        }
        async fn get_chat_payload_tail_lines(
            &self,
            _: &str,
            _: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            unreachable!()
        }
        async fn get_chat_payload_before_lines(
            &self,
            _: &str,
            _: &str,
            _: ChatPayloadCursor,
            _: usize,
        ) -> Result<ChatPayloadChunk, DomainError> {
            unreachable!()
        }
        async fn import_chat_payload(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &Path,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unreachable!()
        }
        async fn get_character_chat_summary(
            &self,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<ChatSearchResult, DomainError> {
            unreachable!()
        }
        async fn get_character_chat_metadata(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Box<RawValue>, DomainError> {
            unreachable!()
        }
        async fn get_character_chat_integrity(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<String>, DomainError> {
            unreachable!()
        }
        async fn list_character_chat_identities(
            &self,
            _: &str,
        ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
            unreachable!()
        }
        async fn has_character_chat_with_integrity(
            &self,
            _: &str,
            _: &str,
        ) -> Result<bool, DomainError> {
            unreachable!()
        }
        async fn get_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<RawValue>, DomainError> {
            unreachable!()
        }
        async fn set_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn update_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn rename_character_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn delete_character_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn list_character_chat_store_keys(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unreachable!()
        }
        async fn find_last_character_chat_message(
            &self,
            _: &str,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            unreachable!()
        }
        async fn read_character_chat_messages(
            &self,
            _: &str,
            _: &str,
            _: &[usize],
        ) -> Result<ChatMessagesReadResult, DomainError> {
            unreachable!()
        }
        async fn get_character_chat_raw_message(
            &self,
            _: &str,
            _: &str,
            _: usize,
        ) -> Result<Option<Value>, DomainError> {
            unreachable!()
        }
        async fn search_character_chat_messages(
            &self,
            _: &str,
            _: &str,
            _: ChatMessageSearchQuery,
        ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
            unreachable!()
        }
    }

    struct FakeGroupRepo {
        tail: Option<ChatPayloadTail>,
        before: Option<ChatPayloadChunk>,
    }

    #[async_trait]
    impl GroupChatRepository for FakeGroupRepo {
        async fn list_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unreachable!()
        }
        async fn list_recent_group_chat_summaries(
            &self,
            _: Option<&[String]>,
            _: bool,
            _: usize,
            _: &[PinnedGroupChat],
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unreachable!()
        }
        async fn search_group_chats(
            &self,
            _: &str,
            _: Option<&[String]>,
        ) -> Result<Vec<ChatSearchResult>, DomainError> {
            unreachable!()
        }
        async fn get_group_chat_payload_tail_lines(
            &self,
            _: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            self.tail
                .clone()
                .ok_or_else(|| DomainError::NotFound("group missing".to_string()))
        }
        async fn get_group_chat_payload_before_lines(
            &self,
            _: &str,
            _: ChatPayloadCursor,
            _: usize,
        ) -> Result<ChatPayloadChunk, DomainError> {
            Ok(self.before.clone().expect("before page"))
        }
        async fn backup_group_chat_automatic(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn delete_group_chat_payload(&self, _: &str) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn rename_group_chat_payload(&self, _: &str, _: &str) -> Result<String, DomainError> {
            unreachable!()
        }
        async fn import_group_chat_payload(&self, _: &Path) -> Result<String, DomainError> {
            unreachable!()
        }
        async fn restore_group_chat_backup(&self, _: &str) -> Result<String, DomainError> {
            unreachable!()
        }
        async fn get_group_chat_summary(
            &self,
            _: &str,
            _: bool,
        ) -> Result<ChatSearchResult, DomainError> {
            unreachable!()
        }
        async fn get_group_chat_metadata(&self, _: &str) -> Result<Box<RawValue>, DomainError> {
            unreachable!()
        }
        async fn get_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Box<RawValue>, DomainError> {
            unreachable!()
        }
        async fn set_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn update_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn rename_group_chat_store_key(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn delete_group_chat_store_json(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(), DomainError> {
            unreachable!()
        }
        async fn list_group_chat_store_keys(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Vec<String>, DomainError> {
            unreachable!()
        }
        async fn find_last_group_chat_message(
            &self,
            _: &str,
            _: FindLastMessageQuery,
        ) -> Result<Option<LocatedChatMessage>, DomainError> {
            unreachable!()
        }
        async fn read_group_chat_messages(
            &self,
            _: &str,
            _: &[usize],
        ) -> Result<ChatMessagesReadResult, DomainError> {
            unreachable!()
        }
        async fn get_group_chat_raw_message(
            &self,
            _: &str,
            _: usize,
        ) -> Result<Option<Value>, DomainError> {
            unreachable!()
        }
        async fn search_group_chat_messages(
            &self,
            _: &str,
            _: ChatMessageSearchQuery,
        ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn loader_paginates_group_history_and_fails_fast_on_corrupt_header_or_jsonl() {
        let dummy_chat = DummyChatRepo;
        let group_ref = AgentChatRef::Group {
            chat_id: "g1".to_string(),
        };

        // 1. Multi-page group pagination stitches pages in exact order.
        let paged_repo = FakeGroupRepo {
            tail: Some(ChatPayloadTail {
                header: json!({ "chat_metadata": { "tag": "ok" } }).to_string(),
                lines: vec![
                    json!({ "mes": "msg-2" }).to_string(),
                    json!({ "mes": "msg-3" }).to_string(),
                ],
                cursor: ChatPayloadCursor {
                    offset: 2,
                    size: 100,
                    modified_millis: 1,
                },
                has_more_before: true,
            }),
            before: Some(ChatPayloadChunk {
                lines: vec![
                    json!({ "mes": "msg-0" }).to_string(),
                    json!({ "mes": "msg-1" }).to_string(),
                ],
                cursor: ChatPayloadCursor {
                    offset: 0,
                    size: 100,
                    modified_millis: 1,
                },
                has_more_before: false,
            }),
        };
        let (header, msgs) = load_chat_header_and_messages(&group_ref, &dummy_chat, &paged_repo)
            .await
            .expect("multi-page group load succeeds");
        assert_eq!(header.unwrap()["chat_metadata"]["tag"], json!("ok"));
        let texts: Vec<&str> = msgs.iter().map(|m| m["mes"].as_str().unwrap()).collect();
        assert_eq!(texts, vec!["msg-0", "msg-1", "msg-2", "msg-3"]);

        // 2. Corrupt JSONL line at absolute index 50001 fails fast with exact index & locator.
        let corrupt_line_repo = FakeGroupRepo {
            tail: Some(ChatPayloadTail {
                header: json!({ "chat_metadata": {} }).to_string(),
                lines: vec![
                    json!({ "mes": "valid-50000" }).to_string(),
                    "{not valid json".to_string(),
                ],
                cursor: ChatPayloadCursor {
                    offset: 50_000,
                    size: 100,
                    modified_millis: 1,
                },
                has_more_before: false,
            }),
            before: None,
        };
        let err = load_chat_header_and_messages(&group_ref, &dummy_chat, &corrupt_line_repo)
            .await
            .expect_err("corrupt JSONL line must fail fast");
        assert!(
            err.to_string().contains("50001") && err.to_string().contains("group:g1"),
            "error must report exact absolute index and locator: {err}"
        );

        // 3. Corrupt header fails fast.
        let corrupt_header_repo = FakeGroupRepo {
            tail: Some(ChatPayloadTail {
                header: "{broken header".to_string(),
                lines: Vec::new(),
                cursor: ChatPayloadCursor {
                    offset: 0,
                    size: 10,
                    modified_millis: 1,
                },
                has_more_before: false,
            }),
            before: None,
        };
        let err = load_chat_header_and_messages(&group_ref, &dummy_chat, &corrupt_header_repo)
            .await
            .expect_err("corrupt header must fail fast");
        assert!(err.to_string().contains("header"));

        // 4. Explicit NotFound returns empty; real storage errors propagate.
        let missing_char = AgentChatRef::Character {
            character_id: "Alice".to_string(),
            file_name: "missing".to_string(),
        };
        let (h, m) = load_chat_header_and_messages(&missing_char, &dummy_chat, &paged_repo)
            .await
            .expect("NotFound returns empty chat");
        assert!(h.is_none() && m.is_empty());

        let broken_char = AgentChatRef::Character {
            character_id: "Alice".to_string(),
            file_name: "broken".to_string(),
        };
        let err = load_chat_header_and_messages(&broken_char, &dummy_chat, &paged_repo)
            .await
            .expect_err("storage IO error must propagate");
        assert!(err.to_string().contains("disk io boom"));
    }
}
