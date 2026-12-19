//! Unified fail-fast chat & group-chat payload loader and absolute-index message reader.
//!
//! Enforces a single truth across `ContextCompilerService`, `PromptTemplateService`,
//! `TavernHelperService`, and `AgentRuntimeService`:
//! - Explicit `DomainError::NotFound` returns an empty chat (`(None, Vec::new())`).
//! - Both character and group chats use the repository's structured header/lines pagination
//!   ports (`*_tail_lines` + `*_before_lines`) so headers are never guessed from message
//!   shape heuristics and first messages without legacy `mes`/`is_user` fields are never dropped.
//! - Backward pagination enforces strict monotonic cursor progress (`next.offset < prev.offset`)
//!   and `has_more_before`/`offset` consistency so corrupt pagination metadata fails fast
//!   instead of looping infinitely or truncating history.
//! - Every non-empty header and JSONL message line must parse as a JSON object; any storage
//!   error or format corruption fails fast with exact chat locator and 0-based absolute index.

use serde_json::Value;
use tt_contracts::chat::{ChatPayloadChunk, ChatPayloadCursor, ChatPayloadTail};
use tt_domain::errors::DomainError;
use tt_domain::models::agent::AgentChatRef;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;

use crate::errors::ApplicationError;

const CHAT_PAGINATION_PAGE_SIZE: usize = 5_000;

/// Loads the full chat header (if present) and all parsed JSONL messages in exact 0-based
/// absolute order. Returns `(None, Vec::new())` ONLY when the chat does not exist (`NotFound`).
pub(crate) async fn load_chat_header_and_messages(
    chat_ref: &AgentChatRef,
    chat_repository: &dyn ChatRepository,
    group_chat_repository: &dyn GroupChatRepository,
) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
    let locator = format_chat_locator(chat_ref);
    let tail = match fetch_tail_lines(
        chat_ref,
        chat_repository,
        group_chat_repository,
        CHAT_PAGINATION_PAGE_SIZE,
    )
    .await
    {
        Ok(tail) => tail,
        Err(DomainError::NotFound(_)) => return Ok((None, Vec::new())),
        Err(err) => return Err(ApplicationError::from(err)),
    };

    let header = parse_optional_header_object(&tail.header, &locator)?;

    validate_tail_cursor(&tail, &locator)?;

    let mut pages: Vec<(usize, Vec<String>)> =
        vec![(offset_to_usize(tail.cursor.offset, &locator)?, tail.lines)];
    let mut cursor = tail.cursor;
    let mut has_more = tail.has_more_before;

    while has_more {
        let prev_offset = cursor.offset;
        let chunk = fetch_before_lines(
            chat_ref,
            chat_repository,
            group_chat_repository,
            cursor,
            CHAT_PAGINATION_PAGE_SIZE,
        )
        .await
        .map_err(ApplicationError::from)?;

        validate_before_chunk(&chunk, prev_offset, &locator)?;

        let page_start = offset_to_usize(chunk.cursor.offset, &locator)?;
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
                    "Invalid JSONL message at index {abs_idx} for `{locator}`: {err}"
                ))
            })?;
            if !parsed.is_object() {
                return Err(ApplicationError::ValidationError(format!(
                    "Invalid JSONL message at index {abs_idx} for `{locator}`: expected JSON object"
                )));
            }
            messages.push(parsed);
        }
    }

    Ok((header, messages))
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
    }?;
    if let Some(ref val) = raw
        && !val.is_object()
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid JSONL message at index {index} for `{}`: expected JSON object",
            format_chat_locator(chat_ref)
        )));
    }
    Ok(raw)
}

async fn fetch_tail_lines(
    chat_ref: &AgentChatRef,
    chat_repository: &dyn ChatRepository,
    group_chat_repository: &dyn GroupChatRepository,
    max_lines: usize,
) -> Result<ChatPayloadTail, DomainError> {
    match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => {
            chat_repository
                .get_chat_payload_tail_lines(character_id, file_name, max_lines)
                .await
        }
        AgentChatRef::Group { chat_id } => {
            group_chat_repository
                .get_group_chat_payload_tail_lines(chat_id, max_lines)
                .await
        }
    }
}

async fn fetch_before_lines(
    chat_ref: &AgentChatRef,
    chat_repository: &dyn ChatRepository,
    group_chat_repository: &dyn GroupChatRepository,
    cursor: ChatPayloadCursor,
    max_lines: usize,
) -> Result<ChatPayloadChunk, DomainError> {
    match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => {
            chat_repository
                .get_chat_payload_before_lines(character_id, file_name, cursor, max_lines)
                .await
        }
        AgentChatRef::Group { chat_id } => {
            group_chat_repository
                .get_group_chat_payload_before_lines(chat_id, cursor, max_lines)
                .await
        }
    }
}

fn format_chat_locator(chat_ref: &AgentChatRef) -> String {
    match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => format!("character:{character_id}/{file_name}"),
        AgentChatRef::Group { chat_id } => format!("group:{chat_id}"),
    }
}

fn parse_optional_header_object(
    raw_header: &str,
    locator: &str,
) -> Result<Option<Value>, ApplicationError> {
    if raw_header.trim().is_empty() {
        return Ok(None);
    }
    let parsed = serde_json::from_str::<Value>(raw_header).map_err(|err| {
        ApplicationError::ValidationError(format!(
            "Invalid chat header JSON for `{locator}`: {err}"
        ))
    })?;
    if !parsed.is_object() {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid chat header JSON for `{locator}`: expected JSON object"
        )));
    }
    Ok(Some(parsed))
}

fn offset_to_usize(offset: u64, locator: &str) -> Result<usize, ApplicationError> {
    usize::try_from(offset).map_err(|_| {
        ApplicationError::InternalError(format!(
            "Chat pagination cursor offset {offset} exceeds platform usize for `{locator}`"
        ))
    })
}

fn validate_tail_cursor(tail: &ChatPayloadTail, locator: &str) -> Result<(), ApplicationError> {
    if tail.has_more_before && tail.cursor.offset == 0 {
        return Err(ApplicationError::InternalError(format!(
            "Inconsistent tail pagination cursor for `{locator}`: has_more_before is true at offset 0"
        )));
    }
    if !tail.has_more_before && tail.cursor.offset > 0 {
        return Err(ApplicationError::InternalError(format!(
            "Inconsistent tail pagination cursor for `{locator}`: has_more_before is false at non-zero offset {}",
            tail.cursor.offset
        )));
    }
    if tail.has_more_before && tail.lines.is_empty() {
        return Err(ApplicationError::InternalError(format!(
            "Inconsistent tail pagination cursor for `{locator}`: empty tail page while has_more_before is true at offset {}",
            tail.cursor.offset
        )));
    }
    Ok(())
}

fn validate_before_chunk(
    chunk: &ChatPayloadChunk,
    prev_offset: u64,
    locator: &str,
) -> Result<(), ApplicationError> {
    if chunk.lines.is_empty() {
        return Err(ApplicationError::InternalError(format!(
            "Chat pagination stalled before offset {prev_offset} for `{locator}`: received empty page (returned offset {}, has_more_before={})",
            chunk.cursor.offset, chunk.has_more_before
        )));
    }
    if chunk.cursor.offset >= prev_offset {
        return Err(ApplicationError::InternalError(format!(
            "Chat pagination cursor did not advance for `{locator}`: previous offset {prev_offset}, returned offset {}",
            chunk.cursor.offset
        )));
    }
    if chunk.cursor.offset.saturating_add(chunk.lines.len() as u64) > prev_offset {
        return Err(ApplicationError::InternalError(format!(
            "Chat pagination page overlaps previous offset for `{locator}`: returned offset {} + {} lines exceeds previous offset {prev_offset}",
            chunk.cursor.offset,
            chunk.lines.len()
        )));
    }
    if chunk.has_more_before && chunk.cursor.offset == 0 {
        return Err(ApplicationError::InternalError(format!(
            "Inconsistent pagination cursor for `{locator}`: has_more_before is true at offset 0"
        )));
    }
    if !chunk.has_more_before && chunk.cursor.offset > 0 {
        return Err(ApplicationError::InternalError(format!(
            "Inconsistent pagination cursor for `{locator}`: has_more_before is false at non-zero offset {}",
            chunk.cursor.offset
        )));
    }
    Ok(())
}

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

    struct FakeChatRepo {
        tail: Option<ChatPayloadTail>,
        before: Option<ChatPayloadChunk>,
    }

    #[async_trait]
    impl ChatRepository for FakeChatRepo {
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
        async fn get_chat_payload(&self, _: &str, _: &str) -> Result<Vec<Value>, DomainError> {
            unreachable!("structured loader must use tail/before ports, not flat payload guessing")
        }
        async fn get_chat_payload_bytes(&self, _: &str, _: &str) -> Result<Vec<u8>, DomainError> {
            unreachable!()
        }
        async fn get_chat_payload_tail_lines(
            &self,
            _: &str,
            file_name: &str,
            _: usize,
        ) -> Result<ChatPayloadTail, DomainError> {
            match file_name {
                "missing" => Err(DomainError::NotFound("missing".to_string())),
                "broken" => Err(DomainError::InternalError("disk io boom".to_string())),
                _ => self
                    .tail
                    .clone()
                    .ok_or_else(|| DomainError::NotFound(file_name.to_string())),
            }
        }
        async fn get_chat_payload_before_lines(
            &self,
            _: &str,
            _: &str,
            _: ChatPayloadCursor,
            _: usize,
        ) -> Result<ChatPayloadChunk, DomainError> {
            Ok(self.before.clone().expect("before page"))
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
    async fn loader_paginates_structured_history_guards_cursors_and_preserves_first_messages() {
        let empty_chat = FakeChatRepo {
            tail: None,
            before: None,
        };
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
        let (header, msgs) = load_chat_header_and_messages(&group_ref, &empty_chat, &paged_repo)
            .await
            .expect("multi-page group load succeeds");
        assert_eq!(header.unwrap()["chat_metadata"]["tag"], json!("ok"));
        let texts: Vec<&str> = msgs.iter().map(|m| m["mes"].as_str().unwrap()).collect();
        assert_eq!(texts, vec!["msg-0", "msg-1", "msg-2", "msg-3"]);

        // 2. Non-advancing pagination cursor (same or greater offset) fails fast instead of looping.
        for bad_offset in [2u64, 5u64] {
            let stuck_repo = FakeGroupRepo {
                tail: Some(ChatPayloadTail {
                    header: json!({ "chat_metadata": {} }).to_string(),
                    lines: vec![json!({ "mes": "msg-2" }).to_string()],
                    cursor: ChatPayloadCursor {
                        offset: 2,
                        size: 100,
                        modified_millis: 1,
                    },
                    has_more_before: true,
                }),
                before: Some(ChatPayloadChunk {
                    lines: vec![json!({ "mes": "dup" }).to_string()],
                    cursor: ChatPayloadCursor {
                        offset: bad_offset,
                        size: 100,
                        modified_millis: 1,
                    },
                    has_more_before: true,
                }),
            };
            let err = load_chat_header_and_messages(&group_ref, &empty_chat, &stuck_repo)
                .await
                .expect_err("non-advancing cursor must fail fast");
            assert!(
                err.to_string().contains("did not advance") && err.to_string().contains("group:g1"),
                "expected non-advancing cursor error, got: {err}"
            );
        }

        // 3. Inconsistent has_more_before vs offset fails fast (both tail and before).
        let truncated_tail_repo = FakeGroupRepo {
            tail: Some(ChatPayloadTail {
                header: json!({ "chat_metadata": {} }).to_string(),
                lines: vec![json!({ "mes": "tail-only" }).to_string()],
                cursor: ChatPayloadCursor {
                    offset: 10,
                    size: 100,
                    modified_millis: 1,
                },
                has_more_before: false,
            }),
            before: None,
        };
        let err = load_chat_header_and_messages(&group_ref, &empty_chat, &truncated_tail_repo)
            .await
            .expect_err("has_more_before=false with non-zero offset must fail fast");
        assert!(
            err.to_string()
                .contains("Inconsistent tail pagination cursor")
        );

        // 4. Character chat first message without legacy `mes`/`is_user` (e.g. tool/role-content)
        // is preserved intact alongside its structured header — zero header-guessing loss.
        let modern_char_repo = FakeChatRepo {
            tail: Some(ChatPayloadTail {
                header: json!({ "user_name": "Traveler", "chat_metadata": { "id": "c1" } })
                    .to_string(),
                lines: vec![
                    json!({ "role": "tool", "tool_call_id": "call_1", "content": "result" })
                        .to_string(),
                    json!({ "role": "assistant", "content": "next turn" }).to_string(),
                ],
                cursor: ChatPayloadCursor {
                    offset: 0,
                    size: 120,
                    modified_millis: 1,
                },
                has_more_before: false,
            }),
            before: None,
        };
        let char_ref = AgentChatRef::Character {
            character_id: "Alice".to_string(),
            file_name: "modern.jsonl".to_string(),
        };
        let (char_header, char_msgs) =
            load_chat_header_and_messages(&char_ref, &modern_char_repo, &paged_repo)
                .await
                .expect("structured character chat preserves first modern message");
        assert_eq!(char_header.unwrap()["chat_metadata"]["id"], json!("c1"));
        assert_eq!(char_msgs.len(), 2);
        assert_eq!(char_msgs[0]["role"], json!("tool"));
        assert_eq!(char_msgs[0]["tool_call_id"], json!("call_1"));

        // 5. Corrupt JSONL line at absolute index 50001 fails fast with exact index & locator.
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
                has_more_before: true,
            }),
            before: Some(ChatPayloadChunk {
                lines: vec![json!({ "mes": "prefix" }).to_string()],
                cursor: ChatPayloadCursor {
                    offset: 0,
                    size: 100,
                    modified_millis: 1,
                },
                has_more_before: false,
            }),
        };
        let err = load_chat_header_and_messages(&group_ref, &empty_chat, &corrupt_line_repo)
            .await
            .expect_err("corrupt JSONL line must fail fast");
        assert!(
            err.to_string().contains("50001") && err.to_string().contains("group:g1"),
            "error must report exact absolute index and locator: {err}"
        );

        // 6. Corrupt or non-object header fails fast.
        for bad_header in ["{broken header", "[\"not\", \"object\"]"] {
            let corrupt_header_repo = FakeGroupRepo {
                tail: Some(ChatPayloadTail {
                    header: bad_header.to_string(),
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
            let err = load_chat_header_and_messages(&group_ref, &empty_chat, &corrupt_header_repo)
                .await
                .expect_err("corrupt or non-object header must fail fast");
            assert!(err.to_string().contains("header"));
        }

        // 7. Explicit NotFound returns empty; real storage errors propagate.
        let missing_char = AgentChatRef::Character {
            character_id: "Alice".to_string(),
            file_name: "missing".to_string(),
        };
        let (h, m) = load_chat_header_and_messages(&missing_char, &empty_chat, &paged_repo)
            .await
            .expect("NotFound returns empty chat");
        assert!(h.is_none() && m.is_empty());

        let broken_char = AgentChatRef::Character {
            character_id: "Alice".to_string(),
            file_name: "broken".to_string(),
        };
        let err = load_chat_header_and_messages(&broken_char, &empty_chat, &paged_repo)
            .await
            .expect_err("storage IO error must propagate");
        assert!(err.to_string().contains("disk io boom"));
    }
}
