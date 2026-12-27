use std::path::Path;

use async_trait::async_trait;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, value::RawValue};

use crate::sqlite::migration::parse_chat_jsonl_records;
use crate::sqlite::{map_sqlite_error, now_epoch_ms};
use tt_contracts::chat::{
    CharacterChatIdentity, ChatBackupCatalogEntry, ChatMessageSearchHit, ChatMessageSearchQuery,
    ChatMessagesReadResult, ChatPayloadChunk, ChatPayloadCursor, ChatPayloadTail, ChatSearchResult,
    FindLastMessageQuery, LocatedChatMessage, PinnedCharacterChat, PinnedGroupChat,
};
use tt_domain::errors::DomainError;
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;

use super::{ChatScope, SqliteChatRepository, next_unique_chat_stem};

#[async_trait]
impl ChatRepository for SqliteChatRepository {
    async fn save(&self, chat: &Chat) -> Result<(), DomainError> {
        self.save_with_options(chat, false).await
    }

    async fn save_with_options(&self, chat: &Chat, force: bool) -> Result<(), DomainError> {
        self.save_with_expected_revision(chat, force, None)
            .await
            .map(|_| ())
    }

    async fn save_with_expected_revision(
        &self,
        chat: &Chat,
        force: bool,
        expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
        let file_name = chat
            .file_name
            .as_deref()
            .ok_or_else(|| DomainError::InvalidData("Chat file name is not set".to_string()))?;
        let owner_key = Self::owner_key_for_character(&chat.character_name);
        let stem = Self::normalize_stem(file_name)?;
        let bytes = Self::encode_chat_model_jsonl(chat)?;
        self.library
            .tx_async(move |tx| {
                let (_, rev) = Self::upsert_chat_bytes_with_revision_in_tx(
                    tx,
                    "character",
                    &owner_key,
                    &stem,
                    &bytes,
                    force,
                    expected_revision,
                )?;
                Ok(rev)
            })
            .await
    }

    async fn get_chat_revision(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Option<i64>, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let stem = Self::normalize_stem(file_name)?;
        self.library
            .read_async(move |conn| {
                conn.query_row(
                    "SELECT revision FROM chats
                     WHERE kind = 'character' AND owner_key = ?1 AND file_name = ?2",
                    params![owner_key, stem],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| map_sqlite_error("Query character chat revision", e))
            })
            .await
    }

    async fn get_chat(&self, character_name: &str, file_name: &str) -> Result<Chat, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let stem = Self::normalize_stem(file_name)?;
        let fallback = character_name.to_owned();
        let stem_ret = stem.clone();
        let bytes = self
            .library
            .read_async(move |conn| {
                Self::build_jsonl_bytes_from_db(conn, "character", &owner_key, &stem)
            })
            .await?;
        let parsed = parse_chat_jsonl_records(&bytes)?;
        Self::parse_chat_model(&fallback, &stem_ret, &parsed)
    }

    async fn delete_chat(&self, character_name: &str, file_name: &str) -> Result<(), DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let stem = Self::normalize_stem(file_name)?;
        self.library
            .tx_async(move |tx| {
                let integrity: Option<Option<String>> = tx
                    .query_row(
                        "SELECT integrity FROM chats WHERE kind = 'character' AND owner_key = ?1 AND file_name = ?2",
                        params![owner_key, stem],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Lookup character chat before delete", e))?;
                let Some(integrity) = integrity else {
                    return Err(DomainError::NotFound(format!(
                        "Chat not found: {owner_key}/{stem}"
                    )));
                };
                tx.execute(
                    "DELETE FROM chats WHERE kind = 'character' AND owner_key = ?1 AND file_name = ?2",
                    params![owner_key, stem],
                )
                .map_err(|e| map_sqlite_error("Delete character chat", e))?;
                if let Some(integrity) = integrity.filter(|v| !v.is_empty()) {
                    let remaining: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM chats
                             WHERE kind = 'character' AND owner_key = ?1 AND integrity = ?2",
                            params![owner_key, integrity],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Count remaining chats by integrity", e))?;
                    if remaining == 0 {
                        tx.execute(
                            "DELETE FROM chat_store_kv
                             WHERE scope_kind = 'character' AND owner_key = ?1 AND owner_identity = ?2",
                            params![owner_key, integrity],
                        )
                        .map_err(|e| map_sqlite_error("Delete orphaned character chat_store_kv", e))?;
                    }
                }
                Ok(())
            })
            .await
    }

    async fn rename_chat(
        &self,
        character_name: &str,
        old_file_name: &str,
        new_file_name: &str,
    ) -> Result<String, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let old_stem = Self::normalize_stem(old_file_name)?;
        let new_stem = Self::normalize_stem(new_file_name)?;
        let committed = Self::normalize_jsonl_name(&new_stem)?;
        if old_stem == new_stem {
            return Ok(committed);
        }
        self.library
            .tx_async(move |tx| {
                let occupied: bool = tx
                    .query_row(
                        "SELECT 1 FROM chats WHERE kind = 'character' AND owner_key = ?1 AND file_name = ?2",
                        params![owner_key, new_stem],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check rename target", e))?
                    .is_some();
                if occupied {
                    return Err(DomainError::InvalidData(format!(
                        "Chat already exists: {new_stem}"
                    )));
                }
                let updated = tx
                    .execute(
                        "UPDATE chats SET file_name = ?1, updated_at_ms = ?2
                         WHERE kind = 'character' AND owner_key = ?3 AND file_name = ?4",
                        params![new_stem, now_epoch_ms(), owner_key, old_stem],
                    )
                    .map_err(|e| map_sqlite_error("Rename character chat", e))?;
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Chat not found: {owner_key}/{old_stem}"
                    )));
                }
                Ok(())
            })
            .await?;
        Ok(committed)
    }

    async fn add_message(
        &self,
        character_name: &str,
        file_name: &str,
        message: ChatMessage,
    ) -> Result<Chat, DomainError> {
        let mut chat = self.get_chat(character_name, file_name).await?;
        chat.add_message(message);
        self.save(&chat).await?;
        Ok(chat)
    }

    async fn search_chats(
        &self,
        query: &str,
        character_filter: Option<&str>,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.search_chats_internal(ChatScope::character(character_filter), query)
            .await
    }

    async fn list_chat_summaries(
        &self,
        character_filter: Option<&str>,
        include_metadata: bool,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.list_summaries_internal(ChatScope::character(character_filter), include_metadata)
            .await
    }

    async fn list_recent_chat_summaries(
        &self,
        character_filter: Option<&str>,
        include_metadata: bool,
        max_entries: usize,
        pinned: &[PinnedCharacterChat],
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.list_recent_character_internal(character_filter, include_metadata, max_entries, pinned)
            .await
    }

    async fn backup_chat(&self, character_name: &str, file_name: &str) -> Result<(), DomainError> {
        self.create_chat_backup_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            false,
        )
        .await
    }

    async fn backup_chat_automatic(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<(), DomainError> {
        self.create_chat_backup_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            true,
        )
        .await
    }

    async fn list_chat_backups(&self) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.list_chat_backups_internal().await
    }

    async fn list_chat_backup_catalog(&self) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
        self.list_chat_backup_catalog_internal().await
    }

    async fn open_chat_backup_download(
        &self,
        backup_file_name: &str,
    ) -> Result<Box<dyn ByteReader>, DomainError> {
        self.open_chat_backup_download_internal(backup_file_name)
            .await
    }

    async fn restore_character_chat_backup(
        &self,
        backup_file_name: &str,
        character_name: &str,
        character_display_name: &str,
    ) -> Result<Vec<String>, DomainError> {
        self.restore_character_backup_internal(
            backup_file_name,
            character_name,
            character_display_name,
        )
        .await
    }

    async fn delete_chat_backup(&self, backup_file_name: &str) -> Result<(), DomainError> {
        self.delete_chat_backup_internal(backup_file_name).await
    }

    async fn get_chat_payload(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Vec<Value>, DomainError> {
        let bytes = self
            .get_chat_payload_bytes(character_name, file_name)
            .await?;
        let parsed = parse_chat_jsonl_records(&bytes)?;
        let mut out = Vec::with_capacity(parsed.messages.len() + 1);
        out.push(
            serde_json::from_str(&parsed.header_raw)
                .map_err(|e| DomainError::InvalidData(format!("Invalid header JSON: {e}")))?,
        );
        for row in parsed.messages {
            out.push(
                serde_json::from_str(&row.raw_json)
                    .map_err(|e| DomainError::InvalidData(format!("Invalid message JSON: {e}")))?,
            );
        }
        Ok(out)
    }

    async fn get_chat_payload_bytes(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Vec<u8>, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let stem = Self::normalize_stem(file_name)?;
        self.library
            .read_async(move |conn| {
                Self::build_jsonl_bytes_from_db(conn, "character", &owner_key, &stem)
            })
            .await
    }

    async fn get_chat_payload_tail_lines(
        &self,
        character_name: &str,
        file_name: &str,
        max_lines: usize,
    ) -> Result<ChatPayloadTail, DomainError> {
        self.tail_lines_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            max_lines,
        )
        .await
    }

    async fn get_chat_payload_before_lines(
        &self,
        character_name: &str,
        file_name: &str,
        cursor: ChatPayloadCursor,
        max_lines: usize,
    ) -> Result<ChatPayloadChunk, DomainError> {
        self.before_lines_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            cursor,
            max_lines,
        )
        .await
    }

    async fn import_chat_payload(
        &self,
        character_name: &str,
        character_display_name: &str,
        user_name: &str,
        file_path: &Path,
        format: &str,
    ) -> Result<Vec<String>, DomainError> {
        self.import_character_chat_file(
            character_name,
            character_display_name,
            user_name,
            file_path,
            format,
        )
        .await
    }

    async fn get_character_chat_summary(
        &self,
        character_name: &str,
        file_name: &str,
        include_metadata: bool,
    ) -> Result<ChatSearchResult, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let stem = Self::normalize_stem(file_name)?;
        self.get_chat_summary_internal("character", owner_key, stem, include_metadata)
            .await
    }

    async fn get_character_chat_metadata(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Box<RawValue>, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let stem = Self::normalize_stem(file_name)?;
        self.get_chat_metadata_internal("character", owner_key, stem)
            .await
    }

    async fn get_character_chat_integrity(
        &self,
        character_name: &str,
        file_name: &str,
    ) -> Result<Option<String>, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let stem = Self::normalize_stem(file_name)?;
        self.library
            .read_async(move |conn| {
                let row: Option<Option<String>> = conn
                    .query_row(
                        "SELECT integrity FROM chats
                         WHERE kind = 'character' AND owner_key = ?1 AND file_name = ?2",
                        params![owner_key, stem],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Query character chat integrity", e))?;
                row.ok_or_else(|| {
                    DomainError::NotFound(format!("Chat not found: {owner_key}/{stem}"))
                })
            })
            .await
    }

    async fn list_character_chat_identities(
        &self,
        character_name: &str,
    ) -> Result<Vec<CharacterChatIdentity>, DomainError> {
        self.list_character_identities_internal(character_name)
            .await
    }

    async fn has_character_chat_with_integrity(
        &self,
        character_name: &str,
        integrity: &str,
    ) -> Result<bool, DomainError> {
        let owner_key = Self::owner_key_for_character(character_name);
        let integrity = integrity.to_owned();
        self.library
            .read_async(move |conn| {
                let exists: bool = conn
                    .query_row(
                        "SELECT 1 FROM chats
                         WHERE kind = 'character' AND owner_key = ?1 AND integrity = ?2 LIMIT 1",
                        params![owner_key, integrity],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check chat integrity existence", e))?
                    .is_some();
                Ok(exists)
            })
            .await
    }

    async fn get_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
    ) -> Result<Box<RawValue>, DomainError> {
        self.chat_store_get(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            namespace,
            key,
        )
        .await
    }

    async fn set_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_set(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            namespace,
            key,
            value_json,
        )
        .await
    }

    async fn update_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_update(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            namespace,
            key,
            value_json,
        )
        .await
    }

    async fn rename_character_chat_store_key(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
        new_key: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_rename(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            namespace,
            key,
            new_key,
        )
        .await
    }

    async fn delete_character_chat_store_json(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
        key: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_delete(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            namespace,
            key,
        )
        .await
    }

    async fn list_character_chat_store_keys(
        &self,
        character_name: &str,
        file_name: &str,
        namespace: &str,
    ) -> Result<Vec<String>, DomainError> {
        self.chat_store_list(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            namespace,
        )
        .await
    }

    async fn find_last_character_chat_message(
        &self,
        character_name: &str,
        file_name: &str,
        query: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, DomainError> {
        self.find_last_message_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            query,
        )
        .await
    }

    async fn read_character_chat_messages(
        &self,
        character_name: &str,
        file_name: &str,
        indices: &[usize],
    ) -> Result<ChatMessagesReadResult, DomainError> {
        self.read_messages_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            indices,
        )
        .await
    }

    async fn get_character_chat_raw_message(
        &self,
        character_name: &str,
        file_name: &str,
        index: usize,
    ) -> Result<Option<Value>, DomainError> {
        self.get_raw_message_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            index,
        )
        .await
    }

    async fn search_character_chat_messages(
        &self,
        character_name: &str,
        file_name: &str,
        query: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
        self.search_messages_internal(
            "character",
            Self::owner_key_for_character(character_name),
            Self::normalize_stem(file_name)?,
            query,
        )
        .await
    }
}

#[async_trait]
impl GroupChatRepository for SqliteChatRepository {
    async fn list_group_chat_summaries(
        &self,
        chat_ids: Option<&[String]>,
        include_metadata: bool,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.list_summaries_internal(ChatScope::group(chat_ids), include_metadata)
            .await
    }

    async fn list_recent_group_chat_summaries(
        &self,
        chat_ids: Option<&[String]>,
        include_metadata: bool,
        max_entries: usize,
        pinned: &[PinnedGroupChat],
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.list_recent_group_internal(chat_ids, include_metadata, max_entries, pinned)
            .await
    }

    async fn search_group_chats(
        &self,
        query: &str,
        chat_ids: Option<&[String]>,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.search_chats_internal(ChatScope::group(chat_ids), query)
            .await
    }

    async fn get_group_chat_payload_tail_lines(
        &self,
        chat_id: &str,
        max_lines: usize,
    ) -> Result<ChatPayloadTail, DomainError> {
        self.tail_lines_internal(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            max_lines,
        )
        .await
    }

    async fn get_group_chat_payload_before_lines(
        &self,
        chat_id: &str,
        cursor: ChatPayloadCursor,
        max_lines: usize,
    ) -> Result<ChatPayloadChunk, DomainError> {
        self.before_lines_internal(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            cursor,
            max_lines,
        )
        .await
    }

    async fn backup_group_chat_automatic(&self, chat_id: &str) -> Result<(), DomainError> {
        self.create_chat_backup_internal(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            true,
        )
        .await
    }

    async fn delete_group_chat_payload(&self, chat_id: &str) -> Result<(), DomainError> {
        let stem = Self::normalize_stem(chat_id)?;
        self.library
            .tx_async(move |tx| {
                let deleted = tx
                    .execute(
                        "DELETE FROM chats WHERE kind = 'group' AND owner_key = '' AND file_name = ?1",
                        [&stem],
                    )
                    .map_err(|e| map_sqlite_error("Delete group chat", e))?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Group chat not found: {stem}"
                    )));
                }
                tx.execute(
                    "DELETE FROM chat_store_kv
                     WHERE scope_kind = 'group' AND owner_key = '' AND owner_identity = ?1",
                    [&stem],
                )
                .map_err(|e| map_sqlite_error("Delete group chat_store_kv", e))?;
                Ok(())
            })
            .await
    }

    async fn rename_group_chat_payload(
        &self,
        old_file_name: &str,
        new_file_name: &str,
    ) -> Result<String, DomainError> {
        let old_stem = Self::normalize_stem(old_file_name)?;
        let new_stem = Self::normalize_stem(new_file_name)?;
        if old_stem == new_stem {
            return Ok(new_stem);
        }
        let ret = new_stem.clone();
        self.library
            .tx_async(move |tx| {
                let occupied: bool = tx
                    .query_row(
                        "SELECT 1 FROM chats WHERE kind = 'group' AND owner_key = '' AND file_name = ?1",
                        [&new_stem],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check group rename target", e))?
                    .is_some();
                if occupied {
                    return Err(DomainError::InvalidData(format!(
                        "Group chat already exists: {new_stem}"
                    )));
                }
                let store_conflict: bool = tx
                    .query_row(
                        "SELECT 1 FROM chat_store_kv
                         WHERE scope_kind = 'group' AND owner_key = '' AND owner_identity = ?1
                         LIMIT 1",
                        [&new_stem],
                        |_| Ok(()),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Check group store rename target", e))?
                    .is_some();
                if store_conflict {
                    return Err(DomainError::InvalidData(format!(
                        "Group chat store already exists for target: {new_stem}"
                    )));
                }
                let updated = tx
                    .execute(
                        "UPDATE chats SET file_name = ?1, updated_at_ms = ?2
                         WHERE kind = 'group' AND owner_key = '' AND file_name = ?3",
                        params![new_stem, now_epoch_ms(), old_stem],
                    )
                    .map_err(|e| map_sqlite_error("Rename group chat", e))?;
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Group chat not found: {old_stem}"
                    )));
                }
                tx.execute(
                    "UPDATE chat_store_kv SET owner_identity = ?1, updated_at_ms = ?2
                     WHERE scope_kind = 'group' AND owner_key = '' AND owner_identity = ?3",
                    params![new_stem, now_epoch_ms(), old_stem],
                )
                .map_err(|e| map_sqlite_error("Rename group chat_store_kv", e))?;
                Ok(())
            })
            .await?;
        Ok(ret)
    }

    async fn import_group_chat_payload(&self, file_path: &Path) -> Result<String, DomainError> {
        let bytes = tokio::fs::read(file_path).await.map_err(|e| {
            DomainError::InternalError(format!("Failed to read group chat import file: {e}"))
        })?;
        let base_stem = uuid::Uuid::new_v4().to_string();
        self.library
            .tx_async(move |tx| {
                let stem = next_unique_chat_stem(tx, "group", "", &base_stem)?;
                Self::upsert_chat_bytes_in_tx(tx, "group", "", &stem, &bytes, true)?;
                Ok(stem)
            })
            .await
    }

    async fn restore_group_chat_backup(
        &self,
        backup_file_name: &str,
    ) -> Result<String, DomainError> {
        self.restore_group_backup_internal(backup_file_name).await
    }

    async fn get_group_chat_summary(
        &self,
        chat_id: &str,
        include_metadata: bool,
    ) -> Result<ChatSearchResult, DomainError> {
        let stem = Self::normalize_stem(chat_id)?;
        self.get_chat_summary_internal("group", String::new(), stem, include_metadata)
            .await
    }

    async fn get_group_chat_metadata(&self, chat_id: &str) -> Result<Box<RawValue>, DomainError> {
        let stem = Self::normalize_stem(chat_id)?;
        self.get_chat_metadata_internal("group", String::new(), stem)
            .await
    }

    async fn get_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
    ) -> Result<Box<RawValue>, DomainError> {
        self.chat_store_get(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            namespace,
            key,
        )
        .await
    }

    async fn set_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_set(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            namespace,
            key,
            value_json,
        )
        .await
    }

    async fn update_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
        value_json: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_update(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            namespace,
            key,
            value_json,
        )
        .await
    }

    async fn rename_group_chat_store_key(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
        new_key: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_rename(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            namespace,
            key,
            new_key,
        )
        .await
    }

    async fn delete_group_chat_store_json(
        &self,
        chat_id: &str,
        namespace: &str,
        key: &str,
    ) -> Result<(), DomainError> {
        self.chat_store_delete(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            namespace,
            key,
        )
        .await
    }

    async fn list_group_chat_store_keys(
        &self,
        chat_id: &str,
        namespace: &str,
    ) -> Result<Vec<String>, DomainError> {
        self.chat_store_list(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            namespace,
        )
        .await
    }

    async fn find_last_group_chat_message(
        &self,
        chat_id: &str,
        query: FindLastMessageQuery,
    ) -> Result<Option<LocatedChatMessage>, DomainError> {
        self.find_last_message_internal(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            query,
        )
        .await
    }

    async fn read_group_chat_messages(
        &self,
        chat_id: &str,
        indices: &[usize],
    ) -> Result<ChatMessagesReadResult, DomainError> {
        self.read_messages_internal(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            indices,
        )
        .await
    }

    async fn get_group_chat_raw_message(
        &self,
        chat_id: &str,
        index: usize,
    ) -> Result<Option<Value>, DomainError> {
        self.get_raw_message_internal(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            index,
        )
        .await
    }

    async fn search_group_chat_messages(
        &self,
        chat_id: &str,
        query: ChatMessageSearchQuery,
    ) -> Result<Vec<ChatMessageSearchHit>, DomainError> {
        self.search_messages_internal(
            "group",
            String::new(),
            Self::normalize_stem(chat_id)?,
            query,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use super::super::{
        ActiveChatIds, FTS_GLOBAL_PROBE_LIMIT, SNIPPET_CONTEXT_BEFORE, SNIPPET_MAX_CHARS,
        ScopedFtsCache, ScopedFtsEntry, char_index_for_lowercased_byte_offset,
        query_fts_chat_ids_scoped, snippet_from_text,
    };
    use super::*;
    use crate::sqlite::SqliteLibrary;
    use tt_contracts::chat::ChatTarget;
    use tt_domain::models::settings::ChatBackupSettings;
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository, ColdSwipeCommitSource,
    };

    async fn commit_bytes(
        repo: &SqliteChatRepository,
        target: ChatTarget,
        op: ChatCommitOperation,
        bytes: &[u8],
    ) -> Result<ChatTarget, DomainError> {
        let begin = repo.begin(target, op).await?;
        repo.append(&begin.session_id, 0, bytes).await?;
        repo.finish(&begin.session_id, bytes.len() as u64)
            .await
            .map(|(target, _)| target)
    }

    #[tokio::test]
    async fn sqlite_chat_supports_integrity_o1_metadata_pagination_fts_store_and_backups() {
        let temp = tempfile::tempdir().unwrap();
        let library = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&library),
            ChatBackupSettings {
                automatic_enabled: true,
                zstd_compression_enabled: true,
                max_files_per_prefix: 2,
                max_total_files: 10,
                max_total_bytes: 10 * 1024 * 1024,
            },
            Arc::default(),
            4 * 1024 * 1024,
        );

        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "session1".to_string(),
        };
        let payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"id-1","z_k":1,"a_k":2}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"First hello","send_date":"2026-01-01"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"星辰大海中的量子星门","send_date":"2026-01-02","swipes":["星辰大海中的量子星门","备用回复二"],"swipe_id":0,"swipe_info":[{},{"gen":2}]}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"Last tail message","send_date":"2026-01-03"}"#,
            "\n"
        );
        commit_bytes(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            payload.as_bytes(),
        )
        .await
        .unwrap();

        // Integrity mismatch fails with exact "integrity" error.
        let conflicting = r#"{"chat_metadata":{"integrity":"different-id"}}"#;
        let err = commit_bytes(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            conflicting.as_bytes(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::InvalidData(ref m) if m == "integrity"));

        // O(1) Metadata update preserves exact message rows and updates metadata.
        commit_bytes(
            &repo,
            target.clone(),
            ChatCommitOperation::Metadata,
            br#"{"integrity":"id-1","note":"updated"}"#,
        )
        .await
        .unwrap();
        let meta = repo
            .get_character_chat_metadata("Alice", "session1")
            .await
            .unwrap();
        assert!(meta.get().contains("\"note\":\"updated\""));

        // Indexed tail & before pagination + stale cursor detection.
        let tail = repo
            .get_chat_payload_tail_lines("Alice", "session1", 2)
            .await
            .unwrap();
        assert_eq!(tail.lines.len(), 2);
        assert!(tail.has_more_before);
        let prev = repo
            .get_chat_payload_before_lines("Alice", "session1", tail.cursor, 2)
            .await
            .unwrap();
        assert_eq!(prev.lines.len(), 1);
        assert!(!prev.has_more_before);

        // FTS5 Chinese search hits chat.
        let hits = repo.search_chats("量子星门", Some("Alice")).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_name, "session1.jsonl");

        // Chat store KV is tied to integrity, so renaming chat preserves store entries!
        repo.set_character_chat_store_json("Alice", "session1", "ext", "k1", r#"{"x":1}"#)
            .await
            .unwrap();
        let renamed = repo
            .rename_chat("Alice", "session1", "session_renamed")
            .await
            .unwrap();
        assert_eq!(renamed, "session_renamed.jsonl");
        let val = repo
            .get_character_chat_store_json("Alice", "session_renamed", "ext", "k1")
            .await
            .unwrap();
        assert_eq!(val.get(), r#"{"x":1}"#);

        // Cold swipes projection & lossless restore on save.
        let renamed_target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "session_renamed".to_string(),
        };
        let swipe_src = repo
            .open_swipe_source(renamed_target.clone())
            .await
            .unwrap();
        let mut proj_reader = Arc::clone(&swipe_src).projection(7);
        let mut projected = Vec::new();
        loop {
            let chunk = proj_reader.read_chunk(4096).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            projected.extend_from_slice(&chunk);
        }
        let proj_str = String::from_utf8(projected.clone()).unwrap();
        assert!(proj_str.contains("\"tt_swipe_cold\""));
        assert!(proj_str.contains("null"));

        commit_bytes(
            &repo,
            renamed_target,
            ChatCommitOperation::Payload {
                force: false,
                cold_source: Some(ColdSwipeCommitSource {
                    id: 7,
                    source: swipe_src,
                }),
            },
            &projected,
        )
        .await
        .unwrap();
        let restored_bytes = repo
            .get_chat_payload_bytes("Alice", "session_renamed")
            .await
            .unwrap();
        let restored_str = String::from_utf8(restored_bytes).unwrap();
        assert!(restored_str.contains("备用回复二"));
        assert!(!restored_str.contains("tt_swipe_cold"));

        // Automatic backup deduplicates identical content and supports download + restore.
        repo.backup_chat_automatic("Alice", "session_renamed")
            .await
            .unwrap();
        repo.backup_chat_automatic("Alice", "session_renamed")
            .await
            .unwrap();
        let backups = repo.list_chat_backup_catalog().await.unwrap();
        assert_eq!(backups.len(), 1);
    }

    #[tokio::test]
    async fn pagination_staleness_and_cold_swipe_snapshot_stay_consistent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteChatRepository::new(
            lib,
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "snap-pagination".to_string(),
        };

        let rev1 = concat!(
            r#"{"user_name":"User","character_name":"Alice","chat_metadata":{"integrity":"snap-1"}}"#,
            "\n",
            r#"{"name":"User","is_user":true,"mes":"m0","send_date":"2026-01-01"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"m1-a","swipe_id":0,"swipes":["m1-a","m1-cold-secret"],"send_date":"2026-01-01"}"#,
            "\n",
            r#"{"name":"User","is_user":true,"mes":"m2","send_date":"2026-01-01"}"#,
            "\n"
        );
        commit_bytes(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            rev1.as_bytes(),
        )
        .await
        .unwrap();

        let tail = repo
            .get_chat_payload_tail_lines("Alice", "snap-pagination", 1)
            .await
            .unwrap();
        let swipe_src = repo.open_swipe_source(target.clone()).await.unwrap();

        // Concurrent save updates the chat to rev 2.
        let rev2 = concat!(
            r#"{"user_name":"User","character_name":"Alice","chat_metadata":{"integrity":"snap-1"}}"#,
            "\n",
            r#"{"name":"User","is_user":true,"mes":"m0-changed","send_date":"2026-01-02"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"m1-new","swipe_id":0,"swipes":["m1-new","m1-other"],"send_date":"2026-01-02"}"#,
            "\n",
            r#"{"name":"User","is_user":true,"mes":"m2-new","send_date":"2026-01-02"}"#,
            "\n"
        );
        commit_bytes(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            rev2.as_bytes(),
        )
        .await
        .unwrap();

        // Stale cursor from rev 1 MUST be rejected instead of mixing rev 2 rows.
        let stale_err = repo
            .get_chat_payload_before_lines("Alice", "snap-pagination", tail.cursor, 2)
            .await
            .unwrap_err();
        assert!(matches!(stale_err, DomainError::InvalidData(_)));

        // Meanwhile the cold swipe source opened at rev 1 still holds rev 1's exact swipe payload.
        let mut proj_reader = Arc::clone(&swipe_src).projection(9);
        let mut projected = Vec::new();
        loop {
            let chunk = proj_reader.read_chunk(4096).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            projected.extend_from_slice(&chunk);
        }
        commit_bytes(
            &repo,
            target,
            ChatCommitOperation::Payload {
                force: false,
                cold_source: Some(ColdSwipeCommitSource {
                    id: 9,
                    source: swipe_src,
                }),
            },
            &projected,
        )
        .await
        .unwrap();
        let restored = String::from_utf8(
            repo.get_chat_payload_bytes("Alice", "snap-pagination")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(restored.contains("m1-cold-secret"));
        assert!(!restored.contains("m1-other"));
    }

    #[tokio::test]
    async fn chat_store_isolates_same_integrity_across_characters_and_tracks_group_renames() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        let shared_payload = concat!(
            r#"{"user_name":"User","character_name":"Shared","chat_metadata":{"integrity":"shared-uuid-1"}}"#,
            "\n",
            r#"{"name":"User","is_user":true,"mes":"hi","send_date":"2026-01-01"}"#,
            "\n"
        );
        commit_bytes(
            &repo,
            ChatTarget::Character {
                character_id: "Alice".to_string(),
                file_name: "c1".to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            shared_payload.as_bytes(),
        )
        .await
        .unwrap();
        commit_bytes(
            &repo,
            ChatTarget::Character {
                character_id: "Bob".to_string(),
                file_name: "c1".to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            shared_payload.as_bytes(),
        )
        .await
        .unwrap();

        // Both Alice and Bob store the same namespace/key under the same integrity UUID.
        repo.set_character_chat_store_json("Alice", "c1", "ext", "state", r#"{"owner":"alice"}"#)
            .await
            .unwrap();
        repo.set_character_chat_store_json("Bob", "c1", "ext", "state", r#"{"owner":"bob"}"#)
            .await
            .unwrap();

        assert_eq!(
            repo.get_character_chat_store_json("Alice", "c1", "ext", "state")
                .await
                .unwrap()
                .get(),
            r#"{"owner":"alice"}"#
        );
        assert_eq!(
            repo.get_character_chat_store_json("Bob", "c1", "ext", "state")
                .await
                .unwrap()
                .get(),
            r#"{"owner":"bob"}"#
        );

        // Deleting Alice's chat leaves Bob's store completely intact.
        repo.delete_chat("Alice", "c1").await.unwrap();
        assert_eq!(
            repo.get_character_chat_store_json("Bob", "c1", "ext", "state")
                .await
                .unwrap()
                .get(),
            r#"{"owner":"bob"}"#
        );

        // Group chat rename moves its chat_store_kv and frees the old name cleanly.
        let group_payload = concat!(
            r#"{"chat_metadata":{"integrity":"grp-1"}}"#,
            "\n",
            r#"{"name":"User","is_user":true,"mes":"hello group","send_date":"2026-01-01"}"#,
            "\n"
        );
        commit_bytes(
            &repo,
            ChatTarget::Group {
                chat_id: "grp-old".to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            group_payload.as_bytes(),
        )
        .await
        .unwrap();
        repo.set_group_chat_store_json("grp-old", "ext", "memo", r#"{"v":1}"#)
            .await
            .unwrap();
        repo.rename_group_chat_payload("grp-old", "grp-new")
            .await
            .unwrap();
        assert_eq!(
            repo.get_group_chat_store_json("grp-new", "ext", "memo")
                .await
                .unwrap()
                .get(),
            r#"{"v":1}"#
        );

        // Reusing the old group chat name MUST NOT inherit orphaned store entries.
        commit_bytes(
            &repo,
            ChatTarget::Group {
                chat_id: "grp-old".to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            group_payload.as_bytes(),
        )
        .await
        .unwrap();
        let old_lookup = repo
            .get_group_chat_store_json("grp-old", "ext", "memo")
            .await;
        assert!(matches!(old_lookup, Err(DomainError::NotFound(_))));

        // Deleting grp-new also clears its store so reusing grp-new starts clean.
        repo.delete_group_chat_payload("grp-new").await.unwrap();
        commit_bytes(
            &repo,
            ChatTarget::Group {
                chat_id: "grp-new".to_string(),
            },
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            group_payload.as_bytes(),
        )
        .await
        .unwrap();
        assert!(matches!(
            repo.get_group_chat_store_json("grp-new", "ext", "memo")
                .await,
            Err(DomainError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn sqlite_chat_optimistic_locking_increments_and_rejects_stale_revisions() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            lib,
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );
        let target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "occ-chat".to_string(),
        };

        async fn commit_occ(
            repo: &SqliteChatRepository,
            target: ChatTarget,
            op: ChatCommitOperation,
            bytes: &[u8],
            expected_revision: Option<i64>,
        ) -> Result<i64, DomainError> {
            let begin = repo
                .begin_with_expected_revision(target, op, expected_revision)
                .await?;
            repo.append(&begin.session_id, 0, bytes).await?;
            let (_, _, rev) = repo
                .finish_with_revision(&begin.session_id, bytes.len() as u64)
                .await?;
            Ok(rev)
        }

        let v1 = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"occ-1"}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"v1 message"}"#,
            "\n"
        );
        let v2 = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"occ-1"}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"v2 message"}"#,
            "\n"
        );
        let stale_payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"occ-1"}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"STALE CLOBBER"}"#,
            "\n"
        );

        // Creating with wrong non-zero expected_revision fails without inserting a row.
        let err = commit_occ(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            v1.as_bytes(),
            Some(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Conflict(_)));
        assert_eq!(
            repo.get_chat_revision("Alice", "occ-chat").await.unwrap(),
            None
        );

        // Creating with expected_revision = Some(0) succeeds and returns revision = 1.
        let rev1 = commit_occ(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            v1.as_bytes(),
            Some(0),
        )
        .await
        .unwrap();
        assert_eq!(rev1, 1);

        // Read paths surface authoritative revision = 1.
        let (_, opened_rev) = repo
            .open_payload_jsonl_with_revision(target.clone())
            .await
            .unwrap();
        assert_eq!(opened_rev, 1);
        let (mut plugin_reader, plugin_rev) = repo.open_payload_json(target.clone()).await.unwrap();
        let swipe_src = repo.open_swipe_source(target.clone()).await.unwrap();
        assert_eq!(swipe_src.revision(), Some(1));
        let summary = repo
            .get_character_chat_summary("Alice", "occ-chat", false)
            .await
            .unwrap();
        assert_eq!(summary.revision, Some(1));

        // Matching payload update bumps revision 1 -> 2.
        let rev2 = commit_occ(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            v2.as_bytes(),
            Some(1),
        )
        .await
        .unwrap();
        assert_eq!(rev2, 2);

        // A plugin may finish consuming its response after the next editor save.
        let bytes = plugin_reader.read_chunk(4096).await.unwrap();
        let plugin_chat: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(plugin_chat[1]["mes"], "v1 message");
        assert_eq!(plugin_rev, rev1);

        // Stale payload commit (expected=1, actual=2) fails with Conflict and preserves v2.
        let conflict = commit_occ(
            &repo,
            target.clone(),
            ChatCommitOperation::Payload {
                force: false,
                cold_source: None,
            },
            stale_payload.as_bytes(),
            Some(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(conflict, DomainError::Conflict(_)));
        let stored_after_conflict = String::from_utf8(
            repo.get_chat_payload_bytes("Alice", "occ-chat")
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(stored_after_conflict.contains("v2 message"));
        assert!(!stored_after_conflict.contains("STALE CLOBBER"));

        // Stale metadata commit (expected=1, actual=2) fails with Conflict and preserves metadata.
        let meta_conflict = commit_occ(
            &repo,
            target.clone(),
            ChatCommitOperation::Metadata,
            br#"{"integrity":"occ-1","note":"stale"}"#,
            Some(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(meta_conflict, DomainError::Conflict(_)));

        // Matching metadata commit (expected=2) succeeds and advances revision to 3.
        let rev3 = commit_occ(
            &repo,
            target.clone(),
            ChatCommitOperation::Metadata,
            br#"{"integrity":"occ-1","note":"fresh"}"#,
            Some(2),
        )
        .await
        .unwrap();
        assert_eq!(rev3, 3);
        let meta = repo
            .get_character_chat_metadata("Alice", "occ-chat")
            .await
            .unwrap();
        assert!(meta.get().contains("\"note\":\"fresh\""));

        // Legacy callers omitting expected_revision (None) stay backward compatible.
        let rev4 = commit_occ(
            &repo,
            target,
            ChatCommitOperation::MetadataExtension {
                namespace: "ext".to_string(),
            },
            br#"{"ok":true}"#,
            None,
        )
        .await
        .unwrap();
        assert_eq!(rev4, 4);
    }

    #[tokio::test]
    async fn chat_store_update_rename_delete_list_and_shared_integrity_isolation() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        let shared_chat = concat!(
            r#"{"user_name":"You","character_name":"Shared","chat_metadata":{"integrity":"iso-shared"}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"hello","send_date":"2026-01-01"}"#,
            "\n"
        );
        for char_name in ["Alice", "Bob"] {
            commit_bytes(
                &repo,
                ChatTarget::Character {
                    character_id: char_name.to_string(),
                    file_name: "c1".to_string(),
                },
                ChatCommitOperation::Payload {
                    force: false,
                    cold_source: None,
                },
                shared_chat.as_bytes(),
            )
            .await
            .unwrap();
        }

        // Object + object update merges keys; non-object patch replaces; existing non-object replaced by object.
        repo.set_character_chat_store_json("Alice", "c1", "ns", "cfg", r#"{"a":1,"keep":"yes"}"#)
            .await
            .unwrap();
        repo.set_character_chat_store_json("Bob", "c1", "ns", "cfg", r#"{"a":99,"bob":true}"#)
            .await
            .unwrap();

        repo.update_character_chat_store_json("Alice", "c1", "ns", "cfg", r#"{"a":2,"b":3}"#)
            .await
            .unwrap();
        let merged: Value = serde_json::from_str(
            repo.get_character_chat_store_json("Alice", "c1", "ns", "cfg")
                .await
                .unwrap()
                .get(),
        )
        .unwrap();
        assert_eq!(merged, serde_json::json!({"a": 2, "keep": "yes", "b": 3}));
        // Bob sharing identical integrity is completely unaffected.
        assert_eq!(
            repo.get_character_chat_store_json("Bob", "c1", "ns", "cfg")
                .await
                .unwrap()
                .get(),
            r#"{"a":99,"bob":true}"#
        );

        // Non-object patch replaces object cleanly, and object patch replaces non-object cleanly.
        repo.update_character_chat_store_json("Alice", "c1", "ns", "cfg", r#"[10,20]"#)
            .await
            .unwrap();
        assert_eq!(
            repo.get_character_chat_store_json("Alice", "c1", "ns", "cfg")
                .await
                .unwrap()
                .get(),
            "[10,20]"
        );
        repo.update_character_chat_store_json("Alice", "c1", "ns", "cfg", r#"{"reset":true}"#)
            .await
            .unwrap();
        assert_eq!(
            repo.get_character_chat_store_json("Alice", "c1", "ns", "cfg")
                .await
                .unwrap()
                .get(),
            r#"{"reset":true}"#
        );

        // Invalid JSON rejected without mutating existing value.
        let bad_json = repo
            .update_character_chat_store_json("Alice", "c1", "ns", "cfg", "{invalid")
            .await
            .expect_err("invalid patch JSON must fail");
        assert!(matches!(bad_json, DomainError::InvalidData(_)));
        assert_eq!(
            repo.get_character_chat_store_json("Alice", "c1", "ns", "cfg")
                .await
                .unwrap()
                .get(),
            r#"{"reset":true}"#
        );

        // Rename: conflict, missing source, self-rename no-op, happy path.
        repo.set_character_chat_store_json("Alice", "c1", "ns", "other", r#"{"x":1}"#)
            .await
            .unwrap();
        assert!(matches!(
            repo.rename_character_chat_store_key("Alice", "c1", "ns", "cfg", "other")
                .await,
            Err(DomainError::InvalidData(_))
        ));
        assert!(matches!(
            repo.rename_character_chat_store_key("Alice", "c1", "ns", "missing", "fresh")
                .await,
            Err(DomainError::NotFound(_))
        ));
        repo.rename_character_chat_store_key("Alice", "c1", "ns", "cfg", "cfg")
            .await
            .expect("self-rename is no-op");
        repo.rename_character_chat_store_key("Alice", "c1", "ns", "cfg", "alpha")
            .await
            .unwrap();

        // List returns sorted keys isolated per character.
        assert_eq!(
            repo.list_character_chat_store_keys("Alice", "c1", "ns")
                .await
                .unwrap(),
            vec!["alpha", "other"]
        );
        assert_eq!(
            repo.list_character_chat_store_keys("Bob", "c1", "ns")
                .await
                .unwrap(),
            vec!["cfg"]
        );

        // Delete removes Alice's key only and returns NotFound when absent.
        repo.delete_character_chat_store_json("Alice", "c1", "ns", "alpha")
            .await
            .unwrap();
        assert!(matches!(
            repo.delete_character_chat_store_json("Alice", "c1", "ns", "alpha")
                .await,
            Err(DomainError::NotFound(_))
        ));
        assert_eq!(
            repo.list_character_chat_store_keys("Bob", "c1", "ns")
                .await
                .unwrap(),
            vec!["cfg"]
        );
    }

    #[tokio::test]
    async fn import_character_chat_file_handles_multi_chat_json_bom_jsonl_collisions_and_rollback()
    {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        // 1. Multi-chat Character.AI JSON imports 2 chats atomically.
        let cai_path = temp.path().join("cai.json");
        let cai_json = serde_json::json!({
            "histories": {
                "histories": [
                    { "msgs": [{ "src": { "is_human": true }, "text": "History one" }] },
                    { "msgs": [{ "src": { "is_human": false }, "text": "History two" }] }
                ]
            }
        });
        std::fs::write(&cai_path, cai_json.to_string()).unwrap();

        let created_cai = repo
            .import_chat_payload("Alice", "Alice", "You", &cai_path, "json")
            .await
            .expect("multi-chat CAI import succeeds");
        assert_eq!(created_cai.len(), 2);
        assert_ne!(created_cai[0], created_cai[1]);
        let r0 = repo
            .read_character_chat_messages("Alice", &created_cai[0], &[0])
            .await
            .unwrap();
        let r1 = repo
            .read_character_chat_messages("Alice", &created_cai[1], &[0])
            .await
            .unwrap();
        assert_eq!(r0.messages[0].text, "History one");
        assert_eq!(r1.messages[0].text, "History two");

        // 2. JSONL with leading UTF-8 BOM imports cleanly.
        let bom_path = temp.path().join("bom.jsonl");
        let bom_content = "\u{feff}{\"user_name\":\"You\",\"character_name\":\"Bob\",\"chat_metadata\":{\"integrity\":\"bom-1\"}}\n{\"name\":\"Bob\",\"is_user\":false,\"mes\":\"BOM greeting\"}\n";
        std::fs::write(&bom_path, bom_content).unwrap();
        let created_bom = repo
            .import_chat_payload("Bob", "Bob", "You", &bom_path, "jsonl")
            .await
            .expect("BOM JSONL import succeeds");
        assert_eq!(created_bom.len(), 1);
        assert_eq!(
            repo.read_character_chat_messages("Bob", &created_bom[0], &[0])
                .await
                .unwrap()
                .messages[0]
                .text,
            "BOM greeting"
        );

        // 3. Non-string chat_metadata.integrity is rejected with 0 chats inserted for Carol.
        let bad_integ_path = temp.path().join("bad_integ.jsonl");
        std::fs::write(
            &bad_integ_path,
            "{\"user_name\":\"You\",\"chat_metadata\":{\"integrity\":12345}}\n{\"name\":\"Carol\",\"mes\":\"nope\"}\n",
        )
        .unwrap();
        let err_integ = repo
            .import_chat_payload("Carol", "Carol", "You", &bad_integ_path, "jsonl")
            .await
            .expect_err("non-string integrity must fail");
        assert!(matches!(err_integ, DomainError::InvalidData(_)));
        assert!(
            repo.list_chat_summaries(Some("Carol"), false)
                .await
                .unwrap()
                .is_empty()
        );

        // 4. Valid header + corrupt message line rolls back transaction completely (0 rows inserted).
        let bad_body_path = temp.path().join("bad_body.jsonl");
        std::fs::write(
            &bad_body_path,
            "{\"user_name\":\"You\",\"chat_metadata\":{\"integrity\":\"rb-1\"}}\n{\"name\":\"Carol\",\"mes\":\"ok line\"}\n{corrupt message\n",
        )
        .unwrap();
        let err_body = repo
            .import_chat_payload("Carol", "Carol", "You", &bad_body_path, "jsonl")
            .await
            .expect_err("corrupt message body must fail and roll back");
        assert!(matches!(err_body, DomainError::InvalidData(_)));
        assert!(
            repo.list_chat_summaries(Some("Carol"), false)
                .await
                .unwrap()
                .is_empty()
        );

        // 5. Collision avoidance via next_unique_chat_stem.
        let (s0, s1, s2) = lib
            .with_tx(|tx| {
                let valid_bytes = b"{\"chat_metadata\":{}}\n{\"name\":\"Dave\",\"mes\":\"m\"}\n";
                let first = next_unique_chat_stem(tx, "character", "Dave", "session")?;
                SqliteChatRepository::upsert_chat_bytes_in_tx(
                    tx,
                    "character",
                    "Dave",
                    &first,
                    valid_bytes,
                    true,
                )?;
                let second = next_unique_chat_stem(tx, "character", "Dave", "session")?;
                SqliteChatRepository::upsert_chat_bytes_in_tx(
                    tx,
                    "character",
                    "Dave",
                    &second,
                    valid_bytes,
                    true,
                )?;
                let third = next_unique_chat_stem(tx, "character", "Dave", "session")?;
                Ok((first, second, third))
            })
            .unwrap();
        assert_eq!(s0, "session");
        assert_eq!(s1, "session (1)");
        assert_eq!(s2, "session (2)");
    }

    #[tokio::test]
    async fn recent_summaries_pinned_quota_search_instr_and_role_filters() {
        use tt_contracts::chat::{
            ChatMessageRole, ChatMessageSearchFilters, ChatMessageSearchQuery,
            FindLastMessageQuery, PinnedCharacterChat, PinnedGroupChat,
        };

        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        // Seed 4 character chats with deterministic timestamps (oldest = 1000 .. newest = 4000)
        // and distinct content to test pinned quota + 1-2 char INSTR search + multi-term AND.
        let char_chats: [(&str, i64, &str); 4] = [
            (
                "c_oldest",
                1000,
                concat!(
                    r#"{"user_name":"You","character_name":"Alice","chat_metadata":{}}"#,
                    "\n",
                    r#"{"name":"You","is_user":true,"mes":"dragon only message"}"#,
                    "\n"
                ),
            ),
            (
                "c_second",
                2000,
                concat!(
                    r#"{"user_name":"You","character_name":"Alice","chat_metadata":{}}"#,
                    "\n",
                    r#"{"name":"Alice","is_user":false,"mes":"emerald only message"}"#,
                    "\n"
                ),
            ),
            (
                "c_third",
                3000,
                concat!(
                    r#"{"user_name":"You","character_name":"Alice","chat_metadata":{}}"#,
                    "\n",
                    r#"{"name":"AI","is_user":false,"mes":"dragon meets emerald star"}"#,
                    "\n"
                ),
            ),
            (
                "c_newest",
                4000,
                concat!(
                    r#"{"user_name":"You","character_name":"Alice","chat_metadata":{}}"#,
                    "\n",
                    r#"{"name":"You","is_user":true,"mes":"simple latest entry"}"#,
                    "\n",
                    r#"{"name":"Alice","is_user":false,"mes":"assistant alpha reply","extra":{"tag":1}}"#,
                    "\n",
                    r#"{"name":"System","is_user":false,"is_system":true,"mes":"system alpha notice"}"#,
                    "\n",
                    r#"{"name":"Tool","is_user":false,"role":"tool","mes":"tool alpha output","custom_flag":true}"#,
                    "\n",
                    r#"{"name":"You","is_user":true,"mes":"user alpha question"}"#,
                    "\n"
                ),
            ),
        ];

        for (stem, ts, body) in char_chats {
            commit_bytes(
                &repo,
                ChatTarget::Character {
                    character_id: "Alice".to_string(),
                    file_name: stem.to_string(),
                },
                ChatCommitOperation::Payload {
                    force: true,
                    cold_source: None,
                },
                body.as_bytes(),
            )
            .await
            .unwrap();
            let stem_owned = stem.to_string();
            lib.with_write(move |conn| {
                conn.execute(
                    "UPDATE chats SET updated_at_ms = ?1 WHERE kind = 'character' AND owner_key = 'Alice' AND file_name = ?2",
                    params![ts, stem_owned],
                )
                .map_err(|e| map_sqlite_error("set updated_at_ms", e))?;
                Ok(())
            })
            .unwrap();
        }

        // 1. Pinned character chats are always returned without consuming max_entries quota:
        //    both when pinned is older than the quota window AND when pinned is the newest chat.
        let pinned_oldest = [PinnedCharacterChat {
            character_name: "Alice".to_string(),
            file_name: "c_oldest.jsonl".to_string(),
        }];
        let recent_with_oldest = repo
            .list_recent_chat_summaries(Some("Alice"), false, 2, &pinned_oldest)
            .await
            .unwrap();
        let oldest_names: Vec<&str> = recent_with_oldest
            .iter()
            .map(|r| r.file_name.as_str())
            .collect();
        assert_eq!(
            oldest_names,
            vec!["c_newest.jsonl", "c_third.jsonl", "c_oldest.jsonl"]
        );

        let pinned_newest = [PinnedCharacterChat {
            character_name: "Alice".to_string(),
            file_name: "c_newest.jsonl".to_string(),
        }];
        let recent_with_newest = repo
            .list_recent_chat_summaries(Some("Alice"), false, 2, &pinned_newest)
            .await
            .unwrap();
        let newest_names: Vec<&str> = recent_with_newest
            .iter()
            .map(|r| r.file_name.as_str())
            .collect();
        assert_eq!(
            newest_names,
            vec!["c_newest.jsonl", "c_third.jsonl", "c_second.jsonl"]
        );

        // Even with max_entries = 0, pinned chat is still returned.
        let recent_zero = repo
            .list_recent_chat_summaries(Some("Alice"), false, 0, &pinned_oldest)
            .await
            .unwrap();
        assert_eq!(recent_zero.len(), 1);
        assert_eq!(recent_zero[0].file_name, "c_oldest.jsonl");

        // Group recent summaries with pinned chat not consuming quota.
        for (gid, ts) in [("g1", 1000i64), ("g2", 2000), ("g3", 3000)] {
            commit_bytes(
                &repo,
                ChatTarget::Group {
                    chat_id: gid.to_string(),
                },
                ChatCommitOperation::Payload {
                    force: true,
                    cold_source: None,
                },
                b"{\"chat_metadata\":{}}\n{\"name\":\"Bob\",\"mes\":\"hi\"}\n",
            )
            .await
            .unwrap();
            let gid_owned = gid.to_string();
            lib.with_write(move |conn| {
                conn.execute(
                    "UPDATE chats SET updated_at_ms = ?1 WHERE kind = 'group' AND file_name = ?2",
                    params![ts, gid_owned],
                )
                .map_err(|e| map_sqlite_error("set group updated_at_ms", e))?;
                Ok(())
            })
            .unwrap();
        }
        let recent_groups = repo
            .list_recent_group_chat_summaries(
                None,
                false,
                1,
                &[PinnedGroupChat {
                    chat_id: "g1".to_string(),
                }],
            )
            .await
            .unwrap();
        let group_names: Vec<&str> = recent_groups.iter().map(|r| r.file_name.as_str()).collect();
        assert_eq!(group_names, vec!["g3.jsonl", "g1.jsonl"]);

        // 2. search_chats: 1-2 char INSTR path (matches name="AI" case-insensitively) & multi-term AND.
        let short_hits = repo.search_chats("ai", Some("Alice")).await.unwrap();
        assert_eq!(short_hits.len(), 1);
        assert_eq!(short_hits[0].file_name, "c_third.jsonl");

        let and_hits = repo
            .search_chats("dragon emerald", Some("Alice"))
            .await
            .unwrap();
        assert_eq!(and_hits.len(), 1);
        assert_eq!(and_hits[0].file_name, "c_third.jsonl");

        let mixed_and_hits = repo.search_chats("ai dragon", Some("Alice")).await.unwrap();
        assert_eq!(mixed_and_hits.len(), 1);
        assert_eq!(mixed_and_hits[0].file_name, "c_third.jsonl");

        let disjoint_hits = repo
            .search_chats("dragon simple", Some("Alice"))
            .await
            .unwrap();
        assert!(disjoint_hits.is_empty());

        // 3. find_last_message role filter (plus top-level/extra key filters & invalid scan_limit=0).
        let last_assistant = repo
            .find_last_character_chat_message(
                "Alice",
                "c_newest",
                FindLastMessageQuery {
                    role: Some(ChatMessageRole::Assistant),
                    has_top_level_keys: None,
                    has_extra_keys: Some(vec!["tag".to_string()]),
                    scan_limit: None,
                },
            )
            .await
            .unwrap()
            .expect("assistant message found");
        assert_eq!(last_assistant.index, 1);

        let last_system = repo
            .find_last_character_chat_message(
                "Alice",
                "c_newest",
                FindLastMessageQuery {
                    role: Some(ChatMessageRole::System),
                    has_top_level_keys: None,
                    has_extra_keys: None,
                    scan_limit: None,
                },
            )
            .await
            .unwrap()
            .expect("system message found");
        assert_eq!(last_system.index, 2);

        let last_tool = repo
            .find_last_character_chat_message(
                "Alice",
                "c_newest",
                FindLastMessageQuery {
                    role: Some(ChatMessageRole::Tool),
                    has_top_level_keys: Some(vec!["custom_flag".to_string()]),
                    has_extra_keys: None,
                    scan_limit: None,
                },
            )
            .await
            .unwrap()
            .expect("tool message found");
        assert_eq!(last_tool.index, 3);

        assert!(matches!(
            repo.find_last_character_chat_message(
                "Alice",
                "c_newest",
                FindLastMessageQuery {
                    role: None,
                    has_top_level_keys: None,
                    has_extra_keys: None,
                    scan_limit: Some(0),
                },
            )
            .await,
            Err(DomainError::InvalidData(_))
        ));

        // 4. search_messages role filter isolates hits to the requested role only.
        let system_search = repo
            .search_character_chat_messages(
                "Alice",
                "c_newest",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "alpha".to_string(),
                    limit: 10,
                    filters: Some(ChatMessageSearchFilters {
                        role: Some(ChatMessageRole::System),
                        start_index: None,
                        end_index: None,
                        scan_limit: None,
                    }),
                },
            )
            .await
            .unwrap();
        assert_eq!(system_search.len(), 1);
        assert_eq!(system_search[0].index, 2);
        assert_eq!(system_search[0].role, ChatMessageRole::System);

        let user_search = repo
            .search_character_chat_messages(
                "Alice",
                "c_newest",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "alpha".to_string(),
                    limit: 10,
                    filters: Some(ChatMessageSearchFilters {
                        role: Some(ChatMessageRole::User),
                        start_index: None,
                        end_index: None,
                        scan_limit: None,
                    }),
                },
            )
            .await
            .unwrap();
        assert_eq!(user_search.len(), 1);
        assert_eq!(user_search[0].index, 4);
        assert_eq!(user_search[0].role, ChatMessageRole::User);
    }

    #[tokio::test]
    async fn scoped_chat_search_preserves_cross_message_and_interleaved_fts_bounds_header_only_and_group_scopes()
     {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        let seed_char = |owner: &str, stem: &str, payload: &str, ts: i64| {
            let repo = &repo;
            let lib = Arc::clone(&lib);
            let owner_owned = owner.to_string();
            let stem_owned = stem.to_string();
            let body = payload.as_bytes().to_vec();
            async move {
                commit_bytes(
                    repo,
                    ChatTarget::Character {
                        character_id: owner_owned.clone(),
                        file_name: stem_owned.clone(),
                    },
                    ChatCommitOperation::Payload {
                        force: true,
                        cold_source: None,
                    },
                    &body,
                )
                .await
                .unwrap();
                let normalized_owner = SqliteChatRepository::owner_key_for_character(&owner_owned);
                lib.with_write(move |conn| {
                    conn.execute(
                        "UPDATE chats SET updated_at_ms = ?1 WHERE kind = 'character' AND owner_key = ?2 AND file_name = ?3",
                        params![ts, normalized_owner, stem_owned],
                    )
                    .map_err(|e| map_sqlite_error("set character updated_at_ms", e))?;
                    Ok(())
                })
                .unwrap();
            }
        };

        // Interleave Alice and Bob messages so Bob's message rowid falls strictly between Alice's
        // first and last message rowids.
        seed_char(
            "Alice / One",
            "alice_first",
            concat!(
                r#"{"user_name":"You","character_name":"Alice / One","chat_metadata":{"tag":"a1"}}"#,
                "\n",
                r#"{"name":"You","is_user":true,"mes":"commonword alpha_only"}"#,
                "\n"
            ),
            1000,
        )
        .await;
        seed_char(
            "Bob",
            "bob_interleaved",
            concat!(
                r#"{"user_name":"You","character_name":"Bob","chat_metadata":{"tag":"b1"}}"#,
                "\n",
                r#"{"name":"Bob","is_user":false,"mes":"commonword bobsecret qz"}"#,
                "\n"
            ),
            2000,
        )
        .await;
        seed_char(
            "Alice / One",
            "alice_cross_msg",
            concat!(
                r#"{"user_name":"You","character_name":"Alice / One","chat_metadata":{"tag":"a2"}}"#,
                "\n",
                r#"{"name":"You","is_user":true,"mes":"dragon_first commonword"}"#,
                "\n",
                r#"{"name":"Alice","is_user":false,"mes":"emerald_second"}"#,
                "\n"
            ),
            3000,
        )
        .await;
        seed_char(
            "Alice / One",
            "alice_header_mix",
            concat!(
                r#"{"user_name":"You","character_name":"Alice / One","chat_metadata":{"note":"header_token"}}"#,
                "\n",
                r#"{"name":"AI","is_user":false,"mes":"short_body"}"#,
                "\n"
            ),
            4000,
        )
        .await;
        // Zero-message character scope (MIN/MAX message rowid is NULL): header/filename search must still work.
        seed_char(
            "Carol",
            "zero_msg_prologue",
            r#"{"user_name":"You","character_name":"Carol","chat_metadata":{"chapter":"prologue_only"}}"#,
            5000,
        )
        .await;

        // Verify EXPLAIN QUERY PLAN for bounded FTS keeps chat_messages_fts as the driving loop.
        lib.with_read(|conn| {
            let mut stmt = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT DISTINCT m.chat_id
                     FROM chat_messages_fts f
                     CROSS JOIN chat_messages m ON m.id = f.rowid
                     WHERE chat_messages_fts MATCH ?1
                       AND f.rowid BETWEEN ?2 AND ?3",
                )
                .map_err(|e| map_sqlite_error("prepare bounded FTS explain", e))?;
            let plans: Vec<String> = stmt
                .query_map(params!["\"commonword\"", 1i64, 100i64], |r| {
                    r.get::<_, String>(3)
                })
                .map_err(|e| map_sqlite_error("query bounded FTS explain", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("read bounded FTS explain", e))?;
            assert!(
                plans.first().is_some_and(|detail| {
                    detail.contains("VIRTUAL TABLE INDEX") && detail.contains("M2><")
                }),
                "bounded FTS query must drive from chat_messages_fts virtual table index with M2>< rowid bounds, got {plans:?}"
            );
            Ok(())
        })
        .unwrap();

        // Interleaved Bob message falls inside Alice's [min_id, max_id] but MUST NOT leak into Alice's scope.
        assert!(
            repo.search_chats("bobsecret", Some("Alice / One"))
                .await
                .unwrap()
                .is_empty()
        );
        let bob_only = repo.search_chats("bobsecret", Some("Bob")).await.unwrap();
        assert_eq!(bob_only.len(), 1);
        assert_eq!(bob_only[0].file_name, "bob_interleaved.jsonl");

        // Common term inside Alice's scope returns ONLY Alice's chats in updated_at_ms DESC order.
        let alice_common = repo
            .search_chats("commonword", Some("Alice / One"))
            .await
            .unwrap();
        let alice_common_files: Vec<&str> =
            alice_common.iter().map(|r| r.file_name.as_str()).collect();
        assert_eq!(
            alice_common_files,
            vec!["alice_cross_msg.jsonl", "alice_first.jsonl"]
        );

        // Cross-message AND: term 1 matches msg 0, term 2 matches msg 1.
        let cross_msg = repo
            .search_chats("dragon_first emerald_second", Some("Alice / One"))
            .await
            .unwrap();
        assert_eq!(cross_msg.len(), 1);
        assert_eq!(cross_msg[0].file_name, "alice_cross_msg.jsonl");

        // Cross-source AND (header + 2-char short term in either order) and scoped short-term isolation.
        let hdr_and_short_a = repo
            .search_chats("header_token ai", Some("Alice / One"))
            .await
            .unwrap();
        let hdr_and_short_b = repo
            .search_chats("ai header_token", Some("Alice / One"))
            .await
            .unwrap();
        assert_eq!(hdr_and_short_a.len(), 1);
        assert_eq!(hdr_and_short_a[0].file_name, "alice_header_mix.jsonl");
        assert_eq!(hdr_and_short_b.len(), 1);
        assert_eq!(hdr_and_short_b[0].file_name, "alice_header_mix.jsonl");
        assert!(
            repo.search_chats("qz", Some("Alice / One"))
                .await
                .unwrap()
                .is_empty()
        );
        let bob_short = repo.search_chats("qz", Some("Bob")).await.unwrap();
        assert_eq!(bob_short.len(), 1);
        assert_eq!(bob_short[0].file_name, "bob_interleaved.jsonl");

        // Zero-message character scope: FTS skipped cleanly while header & filename still match.
        let carol_hdr = repo
            .search_chats("prologue_only", Some("Carol"))
            .await
            .unwrap();
        assert_eq!(carol_hdr.len(), 1);
        assert_eq!(carol_hdr[0].file_name, "zero_msg_prologue.jsonl");
        let carol_file = repo.search_chats("zero_msg", Some("Carol")).await.unwrap();
        assert_eq!(carol_file.len(), 1);
        assert!(
            repo.search_chats("commonword", Some("Carol"))
                .await
                .unwrap()
                .is_empty()
        );

        // include_metadata = false projects NULL (None), while true returns parsed metadata JSON.
        let no_meta = repo
            .list_chat_summaries(Some("Alice / One"), false)
            .await
            .unwrap();
        assert!(no_meta.iter().all(|item| item.chat_metadata.is_none()));
        let with_meta = repo
            .list_chat_summaries(Some("Alice / One"), true)
            .await
            .unwrap();
        assert!(with_meta.iter().all(|item| item.chat_metadata.is_some()));
        let single_no_meta = repo
            .get_character_chat_summary("Alice / One", "alice_first", false)
            .await
            .unwrap();
        assert!(single_no_meta.chat_metadata.is_none());
        let single_with_meta = repo
            .get_character_chat_summary("Alice / One", "alice_first", true)
            .await
            .unwrap();
        assert_eq!(
            single_with_meta.chat_metadata.as_ref().unwrap().get(),
            r#"{"tag":"a1"}"#
        );

        // Group scopes: None (all groups), Some(&[]) (empty allowlist), Some(subset with .jsonl normalization).
        for (gid, ts, mes, meta_val) in [
            ("g_one", 1000i64, "commonword group_shared", r#"{"g":1}"#),
            ("g_two", 2000, "commonword group_shared", r#"{"g":2}"#),
            ("g_three", 3000, "commonword group_shared", r#"{"g":3}"#),
        ] {
            let body = format!(
                "{{\"chat_metadata\":{meta_val}}}\n{{\"name\":\"Member\",\"mes\":\"{mes}\"}}\n"
            );
            commit_bytes(
                &repo,
                ChatTarget::Group {
                    chat_id: gid.to_string(),
                },
                ChatCommitOperation::Payload {
                    force: true,
                    cold_source: None,
                },
                body.as_bytes(),
            )
            .await
            .unwrap();
            let gid_owned = gid.to_string();
            lib.with_write(move |conn| {
                conn.execute(
                    "UPDATE chats SET updated_at_ms = ?1 WHERE kind = 'group' AND owner_key = '' AND file_name = ?2",
                    params![ts, gid_owned],
                )
                .map_err(|e| map_sqlite_error("set group updated_at_ms", e))?;
                Ok(())
            })
            .unwrap();
        }

        // Empty allow-list returns empty immediately for list, empty-query search, and term search.
        let empty: Vec<String> = Vec::new();
        assert!(
            repo.list_group_chat_summaries(Some(&empty), true)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.search_group_chats("", Some(&empty))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            repo.search_group_chats("group_shared", Some(&empty))
                .await
                .unwrap()
                .is_empty()
        );

        // None searches all group chats and NEVER leaks character chats that also contain "commonword".
        let all_groups = repo.search_group_chats("commonword", None).await.unwrap();
        let all_group_names: Vec<&str> = all_groups.iter().map(|r| r.file_name.as_str()).collect();
        assert_eq!(
            all_group_names,
            vec!["g_three.jsonl", "g_two.jsonl", "g_one.jsonl"]
        );

        // Subset allow-list handles mixed `.jsonl` and bare stems, and respects include_metadata flag.
        let subset = vec!["g_one.jsonl".to_string(), "g_three".to_string()];
        let subset_search = repo
            .search_group_chats("group_shared", Some(&subset))
            .await
            .unwrap();
        let subset_names: Vec<&str> = subset_search.iter().map(|r| r.file_name.as_str()).collect();
        assert_eq!(subset_names, vec!["g_three.jsonl", "g_one.jsonl"]);
        assert!(subset_search.iter().all(|r| r.chat_metadata.is_none()));

        let subset_with_meta = repo
            .list_group_chat_summaries(Some(&subset), true)
            .await
            .unwrap();
        assert_eq!(subset_with_meta.len(), 2);
        assert_eq!(subset_with_meta[0].file_name, "g_three.jsonl");
        assert_eq!(
            subset_with_meta[0].chat_metadata.as_ref().unwrap().get(),
            r#"{"g":3}"#
        );
    }

    #[tokio::test]
    async fn batched_chat_summaries_and_search_handle_over_500_chats_in_descending_date_order() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        const BULK_COUNT: usize = 520;
        let group_allowlist: Vec<String> = (0..BULK_COUNT)
            .map(|i| {
                if i % 2 == 0 {
                    format!("grp_{i:04}.jsonl")
                } else {
                    format!("grp_{i:04}")
                }
            })
            .collect();

        lib.with_tx(|tx| {
            let mut chat_stmt = tx
                .prepare(
                    "INSERT INTO chats (
                        kind, owner_key, file_name, header_raw, chat_metadata_raw,
                        message_count, byte_size, revision, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 1, 64, 1, ?6, ?6)",
                )
                .map_err(|e| map_sqlite_error("prepare bulk chat insert", e))?;
            let mut msg_stmt = tx
                .prepare(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                     VALUES (?1, 0, 'assistant', 'Bot', '2026-01-01', ?2, ?3)",
                )
                .map_err(|e| map_sqlite_error("prepare bulk msg insert", e))?;

            for i in 0..BULK_COUNT {
                let ts = 10_000 + i as i64;
                let stem = format!("chat_{i:04}");
                chat_stmt
                    .execute(params![
                        "character",
                        "BulkOwner",
                        stem,
                        r#"{"chat_metadata":{"idx":1}}"#,
                        r#"{"idx":1}"#,
                        ts
                    ])
                    .map_err(|e| map_sqlite_error("insert bulk char chat", e))?;
                let cid = tx.last_insert_rowid();
                msg_stmt
                    .execute(params![
                        cid,
                        "bulkmatch common payload",
                        r#"{"name":"Bot","mes":"bulkmatch common payload"}"#
                    ])
                    .map_err(|e| map_sqlite_error("insert bulk char msg", e))?;

                let gstem = format!("grp_{i:04}");
                chat_stmt
                    .execute(params![
                        "group",
                        "",
                        gstem,
                        r#"{"chat_metadata":{"grp":1}}"#,
                        r#"{"grp":1}"#,
                        ts
                    ])
                    .map_err(|e| map_sqlite_error("insert bulk group chat", e))?;
                let gid = tx.last_insert_rowid();
                msg_stmt
                    .execute(params![
                        gid,
                        "bulkgroup shared payload",
                        r#"{"name":"Bot","mes":"bulkgroup shared payload"}"#
                    ])
                    .map_err(|e| map_sqlite_error("insert bulk group msg", e))?;
            }

            // Extra chat outside BulkOwner to verify unscoped vs scoped counts.
            chat_stmt
                .execute(params![
                    "character",
                    "OtherOwner",
                    "other_chat",
                    r#"{"chat_metadata":{}}"#,
                    "{}",
                    99_999i64
                ])
                .map_err(|e| map_sqlite_error("insert other owner chat", e))?;
            let other_id = tx.last_insert_rowid();
            msg_stmt
                .execute(params![
                    other_id,
                    "bulkmatch other payload",
                    r#"{"name":"Bot","mes":"bulkmatch other payload"}"#
                ])
                .map_err(|e| map_sqlite_error("insert other owner msg", e))?;
            Ok(())
        })
        .unwrap();

        let scoped = repo
            .search_chats("bulkmatch", Some("BulkOwner"))
            .await
            .unwrap();
        assert_eq!(scoped.len(), BULK_COUNT);
        assert_eq!(
            scoped[0].file_name,
            format!("chat_{:04}.jsonl", BULK_COUNT - 1)
        );
        assert_eq!(scoped[BULK_COUNT - 1].file_name, "chat_0000.jsonl");
        assert!(scoped.windows(2).all(|w| w[0].date >= w[1].date));
        assert!(scoped.iter().all(|r| r.chat_metadata.is_none()));

        let unscoped = repo.search_chats("bulkmatch", None).await.unwrap();
        assert_eq!(unscoped.len(), BULK_COUNT + 1);
        assert_eq!(unscoped[0].file_name, "other_chat.jsonl");
        assert!(unscoped.windows(2).all(|w| w[0].date >= w[1].date));

        let group_listed = repo
            .list_group_chat_summaries(Some(&group_allowlist), false)
            .await
            .unwrap();
        assert_eq!(group_listed.len(), BULK_COUNT);
        assert_eq!(
            group_listed[0].file_name,
            format!("grp_{:04}.jsonl", BULK_COUNT - 1)
        );
        assert!(group_listed.windows(2).all(|w| w[0].date >= w[1].date));

        let group_searched = repo
            .search_group_chats("bulkgroup", Some(&group_allowlist))
            .await
            .unwrap();
        assert_eq!(group_searched.len(), BULK_COUNT);
        assert_eq!(
            group_searched[0].file_name,
            format!("grp_{:04}.jsonl", BULK_COUNT - 1)
        );
        assert!(group_searched.windows(2).all(|w| w[0].date >= w[1].date));
    }

    #[tokio::test]
    async fn search_messages_defers_snippets_with_exact_tie_breaking_unicode_macros_and_filters() {
        use tt_contracts::chat::{
            ChatMessageRole, ChatMessageSearchFilters, ChatMessageSearchQuery,
        };
        use tt_domain::macro_engine::{MacroCompileInputs, MacroEngine};

        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        // Build a 30-message chat covering equal-score tie-breaking, higher-score override,
        // macro expansion, and Unicode case-length-changing characters ('İ' -> "i\u{0307}", 'ß', CJK).
        let mut lines = vec![
            r#"{"user_name":"You","character_name":"Starlight","chat_metadata":{}}"#.to_string(),
        ];
        // Index 0: higher score (matches both "needle" and "bonus") despite oldest index.
        lines.push(
            serde_json::json!({
                "name": "Starlight",
                "is_user": false,
                "mes": "needle bonus best match at index zero"
            })
            .to_string(),
        );
        // Index 1: macro-rendered text with long padding so snippet truncation runs on rendered text.
        let macro_prefix = "prefix ".repeat(15);
        let macro_suffix = " suffix".repeat(40);
        lines.push(
            serde_json::json!({
                "name": "Starlight",
                "is_user": false,
                "mes": format!("{macro_prefix}{{{{char}}}} macro_hit{macro_suffix}")
            })
            .to_string(),
        );
        // Index 2: Unicode case-folding length expansion ('İ' is 2 bytes, lowercased is 3 bytes)
        // followed by CJK multibyte characters so lowered byte offset falls mid-CJK in original text.
        let unicode_body = format!(
            "{}汉字内容ß测试 TARGET_UNICODE {}",
            "İ".repeat(55),
            "星辰大海".repeat(70)
        );
        lines.push(
            serde_json::json!({
                "name": "You",
                "is_user": true,
                "mes": unicode_body
            })
            .to_string(),
        );
        // Index 3: CJK multibyte text without length-changing prefix so snippet window centers on match.
        let cjk_body = format!(
            "{}TARGET_CJK{}",
            "星辰大海".repeat(20),
            "山川湖海".repeat(60)
        );
        lines.push(
            serde_json::json!({
                "name": "You",
                "is_user": true,
                "mes": cjk_body
            })
            .to_string(),
        );
        // Indices 4..30: 26 messages with identical "needle" match to verify DESC tie-breaking & scan_limit.
        for i in 4..30 {
            lines.push(
                serde_json::json!({
                    "name": "You",
                    "is_user": true,
                    "mes": format!("entry {i} contains needle {}", "padding ".repeat(40))
                })
                .to_string(),
            );
        }
        let payload = format!("{}\n", lines.join("\n"));

        commit_bytes(
            &repo,
            ChatTarget::Character {
                character_id: "Starlight".to_string(),
                file_name: "msg-search".to_string(),
            },
            ChatCommitOperation::Payload {
                force: true,
                cold_source: None,
            },
            payload.as_bytes(),
        )
        .await
        .unwrap();

        // 1. limit == 0 returns empty immediately.
        let zero_limit = repo
            .search_character_chat_messages(
                "Starlight",
                "msg-search",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "needle".to_string(),
                    limit: 0,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert!(zero_limit.is_empty());

        // 2. Equal-score tie-breaking keeps highest indices in descending order, while higher score wins first.
        let top5 = repo
            .search_character_chat_messages(
                "Starlight",
                "msg-search",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "needle bonus".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        let top5_indices: Vec<usize> = top5.iter().map(|h| h.index).collect();
        assert_eq!(top5_indices, vec![0, 29, 28, 27, 26]);
        assert!(top5[0].score > top5[1].score);
        assert!(top5[1].snippet.contains("needle"));
        assert!(top5[1].snippet.ends_with("..."));

        // 3. scan_limit + start_index/end_index windowing unchanged.
        let windowed = repo
            .search_character_chat_messages(
                "Starlight",
                "msg-search",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "needle".to_string(),
                    limit: 3,
                    filters: Some(ChatMessageSearchFilters {
                        role: Some(ChatMessageRole::User),
                        start_index: Some(5),
                        end_index: Some(25),
                        scan_limit: Some(10), // total=30 -> scan_start=20 -> effective range 20..=25
                    }),
                },
            )
            .await
            .unwrap();
        let windowed_indices: Vec<usize> = windowed.iter().map(|h| h.index).collect();
        assert_eq!(windowed_indices, vec![25, 24, 23]);

        // 4. Macro rendering expands `{{char}}` before scoring and snippet generation.
        let macros = Arc::new(MacroEngine::from_compile_inputs(MacroCompileInputs {
            char_name: "Starlight".to_string(),
            ..Default::default()
        }));
        let macro_hits = repo
            .search_character_chat_messages(
                "Starlight",
                "msg-search",
                ChatMessageSearchQuery {
                    macro_engine: Some(macros),
                    query: "Starlight macro_hit".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(macro_hits.len(), 1);
        assert_eq!(macro_hits[0].index, 1);
        assert!(macro_hits[0].text.contains("Starlight macro_hit"));
        assert!(macro_hits[0].snippet.contains("Starlight macro_hit"));
        assert!(macro_hits[0].snippet.starts_with("..."));
        assert!(macro_hits[0].snippet.ends_with("..."));

        // 5. Unicode case-length-changing characters ('İ', 'ß', CJK) map the lowered byte offset
        //    back to the exact original character index and center the snippet on the match.
        let unicode_hits = repo
            .search_character_chat_messages(
                "Starlight",
                "msg-search",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "target_unicode".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert!(!unicode_hits.is_empty());
        assert_eq!(unicode_hits[0].index, 2);
        assert!((unicode_hits[0].score - 1.0).abs() < 1e-6);
        assert!(unicode_hits[0].snippet.starts_with("..."));
        assert!(unicode_hits[0].snippet.contains("TARGET_UNICODE"));
        assert!(unicode_hits[0].snippet.ends_with("..."));
        assert_eq!(
            unicode_hits[0].snippet.chars().count(),
            SNIPPET_MAX_CHARS + 6
        );

        let cjk_hits = repo
            .search_character_chat_messages(
                "Starlight",
                "msg-search",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "target_cjk".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert!(!cjk_hits.is_empty());
        assert_eq!(cjk_hits[0].index, 3);
        assert!((cjk_hits[0].score - 1.0).abs() < 1e-6);
        assert!(cjk_hits[0].snippet.starts_with("..."));
        assert!(cjk_hits[0].snippet.contains("TARGET_CJK"));
        assert!(cjk_hits[0].snippet.ends_with("..."));
        assert_eq!(cjk_hits[0].snippet.chars().count(), SNIPPET_MAX_CHARS + 6);
    }

    #[tokio::test]
    async fn search_messages_maps_lowercased_byte_offsets_accurately_for_unicode_snippets() {
        use tt_contracts::chat::ChatMessageSearchQuery;

        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        // Index 0: 300 × 'İ' (2 -> 3 bytes when lowercased) + "needle" + 400 × 'z'.
        // In `text`, "needle" is at byte 600 (char 300), whereas in `text.to_lowercase()` it is at
        // byte 900 — which is still a valid UTF-8 boundary inside the trailing 'z's!
        let expanding_body = format!("{}needle{}", "İ".repeat(300), "z".repeat(400));
        // Index 1: 600 × 'ẞ' (3 -> 2 bytes when lowercased) + "cobalt" + 400 × 'z'.
        let shrinking_body = format!("{}cobalt{}", "ẞ".repeat(600), "z".repeat(400));
        // Index 2: short 'İ' prefix + CJK so match char index <= SNIPPET_CONTEXT_BEFORE (start == 0).
        let short_prefix_body = format!("{}汉字内容PRISM{}", "İ".repeat(10), "星辰大海".repeat(70));
        // Index 3: long 'İ' prefix + pure CJK query (needs_lower == false, raw byte offset).
        let raw_cjk_body = format!("{}量子星门{}", "İ".repeat(600), "z".repeat(400));

        let payload = format!(
            "{}\n{}\n{}\n{}\n{}\n",
            r#"{"user_name":"You","character_name":"UnicodeChar","chat_metadata":{}}"#,
            serde_json::json!({"name": "You", "is_user": true, "mes": expanding_body}),
            serde_json::json!({"name": "You", "is_user": true, "mes": shrinking_body}),
            serde_json::json!({"name": "You", "is_user": true, "mes": short_prefix_body}),
            serde_json::json!({"name": "You", "is_user": true, "mes": raw_cjk_body}),
        );

        commit_bytes(
            &repo,
            ChatTarget::Character {
                character_id: "UnicodeChar".to_string(),
                file_name: "unicode-snippets".to_string(),
            },
            ChatCommitOperation::Payload {
                force: true,
                cold_source: None,
            },
            payload.as_bytes(),
        )
        .await
        .unwrap();

        // 1. Expanding case-fold ('İ' × 300) centers directly on "needle".
        let expanding_hits = repo
            .search_character_chat_messages(
                "UnicodeChar",
                "unicode-snippets",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "needle".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(expanding_hits.len(), 1);
        assert_eq!(expanding_hits[0].index, 0);
        assert!(expanding_hits[0].snippet.contains("needle"));
        assert!(
            expanding_hits[0]
                .snippet
                .starts_with(&format!("...{}needle", "İ".repeat(SNIPPET_CONTEXT_BEFORE)))
        );
        assert!(expanding_hits[0].snippet.ends_with("..."));
        assert_eq!(
            expanding_hits[0].snippet.chars().count(),
            SNIPPET_MAX_CHARS + 6
        );

        // 2. Shrinking case-fold ('ẞ' × 600) centers directly on "cobalt".
        let shrinking_hits = repo
            .search_character_chat_messages(
                "UnicodeChar",
                "unicode-snippets",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "cobalt".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(shrinking_hits.len(), 1);
        assert_eq!(shrinking_hits[0].index, 1);
        assert!(shrinking_hits[0].snippet.contains("cobalt"));
        assert!(
            shrinking_hits[0]
                .snippet
                .starts_with(&format!("...{}cobalt", "ẞ".repeat(SNIPPET_CONTEXT_BEFORE)))
        );
        assert!(shrinking_hits[0].snippet.ends_with("..."));
        assert_eq!(
            shrinking_hits[0].snippet.chars().count(),
            SNIPPET_MAX_CHARS + 6
        );

        // 3. Short 'İ' prefix + CJK keeps start == 0 (no leading ellipsis) and contains the match.
        let short_hits = repo
            .search_character_chat_messages(
                "UnicodeChar",
                "unicode-snippets",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "prism".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(short_hits.len(), 1);
        assert_eq!(short_hits[0].index, 2);
        assert!(short_hits[0].snippet.starts_with(&"İ".repeat(10)));
        assert!(short_hits[0].snippet.contains("汉字内容PRISM"));
        assert!(short_hits[0].snippet.ends_with("..."));
        assert_eq!(short_hits[0].snippet.chars().count(), SNIPPET_MAX_CHARS + 3);

        // 4. Non-lowercased CJK query after 600 × 'İ' preserves exact raw byte offset mapping.
        let raw_cjk_hits = repo
            .search_character_chat_messages(
                "UnicodeChar",
                "unicode-snippets",
                ChatMessageSearchQuery {
                    macro_engine: None,
                    query: "量子星门".to_string(),
                    limit: 5,
                    filters: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(raw_cjk_hits.len(), 1);
        assert_eq!(raw_cjk_hits[0].index, 3);
        assert!(raw_cjk_hits[0].snippet.contains("量子星门"));
        assert!(raw_cjk_hits[0].snippet.starts_with(&format!(
            "...{}量子星门",
            "İ".repeat(SNIPPET_CONTEXT_BEFORE)
        )));
        assert!(raw_cjk_hits[0].snippet.ends_with("..."));
        assert_eq!(
            raw_cjk_hits[0].snippet.chars().count(),
            SNIPPET_MAX_CHARS + 6
        );

        // 5. Direct helper edge cases: None offset, out-of-bounds offset, Greek sigma,
        //    mid-expansion offset inside 'İ' -> "i\u{307}", ASCII fast path, and short text.
        let none_snippet = snippet_from_text(&expanding_body, None, true);
        assert_eq!(
            none_snippet,
            format!("{}...", "İ".repeat(SNIPPET_MAX_CHARS))
        );
        assert_eq!(none_snippet.chars().count(), SNIPPET_MAX_CHARS + 3);

        let oob_snippet = snippet_from_text(&expanding_body, Some(usize::MAX), true);
        assert_eq!(oob_snippet, format!("{}...", "İ".repeat(SNIPPET_MAX_CHARS)));

        let short_text = "İ短文本needle";
        assert_eq!(snippet_from_text(short_text, Some(12), true), short_text);
        assert_eq!(snippet_from_text(short_text, None, true), short_text);

        // Greek final vs non-final Sigma ('Σ' -> 'ς'/'σ', both 2 UTF-8 bytes) stays aligned.
        let sigma_text = "Σ Σneedle";
        let sigma_lowered = sigma_text.to_lowercase();
        let sigma_needle_byte = sigma_lowered.find("needle").unwrap();
        assert_eq!(
            char_index_for_lowercased_byte_offset(sigma_text, sigma_needle_byte),
            3
        );

        // Offset landing on combining dot '\u{307}' inside 'İ'.to_lowercase() maps to 'İ' (char 0).
        assert_eq!(char_index_for_lowercased_byte_offset("İabc", 1), 0);
        assert_eq!(char_index_for_lowercased_byte_offset("İabc", 3), 1);
        assert_eq!(char_index_for_lowercased_byte_offset("İabc", 6), 4);
        assert_eq!(char_index_for_lowercased_byte_offset("İabc", 7), 0);

        // ASCII fast path matches exact indices, end-of-string, and out-of-bounds fallback.
        assert_eq!(char_index_for_lowercased_byte_offset("abcdef", 3), 3);
        assert_eq!(char_index_for_lowercased_byte_offset("abcdef", 6), 6);
        assert_eq!(char_index_for_lowercased_byte_offset("abcdef", 7), 0);
    }

    #[tokio::test]
    async fn scoped_fts_two_stage_single_large_chat_handles_absent_rare_header_and_frequent() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        const MSG_COUNT: usize = 200;
        let single_chat_id = lib
            .with_tx(|tx| {
                tx.execute(
                    "INSERT INTO chats (
                        kind, owner_key, file_name, header_raw, chat_metadata_raw,
                        message_count, byte_size, revision, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 4096, 1, 5000, 5000)",
                    params![
                        "character",
                        "SoloGiant",
                        "giant_filename_marker",
                        r#"{"user_name":"You","character_name":"SoloGiant","chat_metadata":{"note":"header_only_absent_needle"}}"#,
                        r#"{"note":"header_only_absent_needle"}"#,
                        MSG_COUNT as i64
                    ],
                )
                .map_err(|e| map_sqlite_error("insert giant chat", e))?;
                let cid = tx.last_insert_rowid();

                let mut msg_stmt = tx
                    .prepare(
                        "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                         VALUES (?1, ?2, 'assistant', 'SoloGiant', '2026-01-01', ?3, ?4)",
                    )
                    .map_err(|e| map_sqlite_error("prepare giant msg insert", e))?;
                for idx in 0..MSG_COUNT {
                    let mut parts = vec![format!("filler message number {idx}")];
                    if idx < 5 {
                        parts.push("rare_five_token".to_string());
                    }
                    if idx < FTS_GLOBAL_PROBE_LIMIT - 1 {
                        parts.push("rare_sixtythree_token".to_string());
                    }
                    if idx < FTS_GLOBAL_PROBE_LIMIT {
                        parts.push("exact_sixtyfour_token".to_string());
                    }
                    if idx < 150 {
                        parts.push("highfreq_lighthouse".to_string());
                    }
                    let mes = parts.join(" ");
                    let raw = serde_json::json!({"name": "SoloGiant", "mes": mes}).to_string();
                    msg_stmt
                        .execute(params![cid, idx as i64, mes, raw])
                        .map_err(|e| map_sqlite_error("insert giant msg", e))?;
                }
                Ok(cid)
            })
            .unwrap();

        // Verify Stage 1 query plans: direct FTS5 probe and INTEGER PRIMARY KEY lookup.
        lib.with_read(|conn| {
            let mut probe_plan = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT rowid FROM chat_messages_fts
                     WHERE chat_messages_fts MATCH ?1 LIMIT ?2",
                )
                .map_err(|e| map_sqlite_error("prepare probe plan", e))?;
            let probe_details: Vec<String> = probe_plan
                .query_map(
                    params!["\"absentword\"", FTS_GLOBAL_PROBE_LIMIT as i64],
                    |r| r.get::<_, String>(3),
                )
                .map_err(|e| map_sqlite_error("query probe plan", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("read probe plan", e))?;
            assert!(
                probe_details
                    .iter()
                    .any(|d| d.contains("VIRTUAL TABLE INDEX") && d.contains("chat_messages_fts")),
                "Stage 1 probe must drive directly from chat_messages_fts, got {probe_details:?}"
            );

            let mut pk_plan = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT DISTINCT chat_id FROM chat_messages WHERE id IN (?, ?)",
                )
                .map_err(|e| map_sqlite_error("prepare pk plan", e))?;
            let pk_details: Vec<String> = pk_plan
                .query_map(params![1i64, 2i64], |r| r.get::<_, String>(3))
                .map_err(|e| map_sqlite_error("query pk plan", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| map_sqlite_error("read pk plan", e))?;
            assert!(
                pk_details.iter().any(|d| d.contains("INTEGER PRIMARY KEY")),
                "Stage 1 rare-term lookup must use INTEGER PRIMARY KEY, got {pk_details:?}"
            );

            // Verify strategy selection via ScopedFtsCache state on a 100%-of-DB single chat.
            let scope = ActiveChatIds::from_vec(vec![single_chat_id]);

            let mut absent_cache = ScopedFtsCache::new();
            let mut absent_out = HashSet::new();
            query_fts_chat_ids_scoped(
                conn,
                "\"absentword\"",
                &scope,
                &mut absent_cache,
                &mut absent_out,
            )?;
            assert!(absent_out.is_empty());
            assert!(
                absent_cache.total_msg_count.is_none() && absent_cache.scope_entry.is_none(),
                "absent term must exit in Stage 1 without querying counts or MIN/MAX bounds"
            );

            let mut rare_cache = ScopedFtsCache::new();
            let mut rare_out = HashSet::new();
            query_fts_chat_ids_scoped(
                conn,
                "\"rare_sixtythree_token\"",
                &scope,
                &mut rare_cache,
                &mut rare_out,
            )?;
            assert_eq!(rare_out, HashSet::from([single_chat_id]));
            assert!(
                rare_cache.total_msg_count.is_none() && rare_cache.scope_entry.is_none(),
                "rare term (< 64 hits) must resolve in Stage 1 without querying counts or MIN/MAX"
            );

            let mut huge_freq_cache = ScopedFtsCache::new();
            let mut huge_freq_out = HashSet::new();
            query_fts_chat_ids_scoped(
                conn,
                "\"highfreq_lighthouse\"",
                &scope,
                &mut huge_freq_cache,
                &mut huge_freq_out,
            )?;
            assert_eq!(huge_freq_out, HashSet::from([single_chat_id]));
            assert_eq!(huge_freq_cache.total_msg_count, Some(MSG_COUNT as i64));
            assert_eq!(
                huge_freq_cache.scope_entry,
                Some(ScopedFtsEntry {
                    active_len: 1,
                    scope_msg_count: MSG_COUNT as i64,
                    rowid_bounds: None,
                }),
                "100%-of-DB frequent term must skip MIN/MAX bounds and use Stage 2 unbounded path"
            );
            Ok(())
        })
        .unwrap();

        // End-to-end repository parity checks.
        assert!(
            repo.search_chats("absentword", Some("SoloGiant"))
                .await
                .unwrap()
                .is_empty()
        );
        // Header-only & file_name matches MUST still work even when Stage 1 FTS returns 0 hits!
        let hdr_hit = repo
            .search_chats("header_only_absent_needle", Some("SoloGiant"))
            .await
            .unwrap();
        assert_eq!(hdr_hit.len(), 1);
        assert_eq!(hdr_hit[0].file_name, "giant_filename_marker.jsonl");

        let file_hit = repo
            .search_chats("giant_filename_marker", Some("SoloGiant"))
            .await
            .unwrap();
        assert_eq!(file_hit.len(), 1);
        assert_eq!(file_hit[0].file_name, "giant_filename_marker.jsonl");

        // Cross-source AND: header-only absent-in-messages token + frequent message token.
        let cross_hdr_msg = repo
            .search_chats(
                "header_only_absent_needle highfreq_lighthouse",
                Some("SoloGiant"),
            )
            .await
            .unwrap();
        assert_eq!(cross_hdr_msg.len(), 1);
        assert_eq!(cross_hdr_msg[0].file_name, "giant_filename_marker.jsonl");

        for term in [
            "rare_five_token",
            "rare_sixtythree_token",
            "exact_sixtyfour_token",
            "highfreq_lighthouse",
        ] {
            let hits = repo.search_chats(term, Some("SoloGiant")).await.unwrap();
            assert_eq!(hits.len(), 1, "expected match for {term}");
            assert_eq!(hits[0].file_name, "giant_filename_marker.jsonl");
        }
    }

    #[tokio::test]
    async fn scoped_fts_two_stage_interleaved_characters_never_leak_across_scopes() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        // Create two chats for C0 and two chats for C1, then insert 160 strictly interleaved
        // messages (`C0, C1, C0, C1, ...`) so C0's `[min_id, max_id]` spans every C1 row!
        let (c0_ids, c1_ids) = lib
            .with_tx(|tx| {
                let mut chat_stmt = tx
                    .prepare(
                        "INSERT INTO chats (
                            kind, owner_key, file_name, header_raw, chat_metadata_raw,
                            message_count, byte_size, revision, created_at_ms, updated_at_ms
                         ) VALUES ('character', ?1, ?2, ?3, '{}', ?4, 1024, 1, ?5, ?5)",
                    )
                    .map_err(|e| map_sqlite_error("prepare interleaved chat insert", e))?;

                chat_stmt
                    .execute(params![
                        "C0",
                        "c0_older",
                        r#"{"character_name":"C0","chat_metadata":{"hdr":"c0_header_only"}}"#,
                        40i64,
                        1000i64
                    ])
                    .map_err(|e| map_sqlite_error("insert c0_older", e))?;
                let c0_old = tx.last_insert_rowid();

                chat_stmt
                    .execute(params![
                        "C0",
                        "c0_newer",
                        r#"{"character_name":"C0","chat_metadata":{}}"#,
                        40i64,
                        3000i64
                    ])
                    .map_err(|e| map_sqlite_error("insert c0_newer", e))?;
                let c0_new = tx.last_insert_rowid();

                chat_stmt
                    .execute(params![
                        "C1",
                        "c1_older",
                        r#"{"character_name":"C1","chat_metadata":{"hdr":"c1_header_only"}}"#,
                        40i64,
                        2000i64
                    ])
                    .map_err(|e| map_sqlite_error("insert c1_older", e))?;
                let c1_old = tx.last_insert_rowid();

                chat_stmt
                    .execute(params![
                        "C1",
                        "c1_newer",
                        r#"{"character_name":"C1","chat_metadata":{}}"#,
                        40i64,
                        4000i64
                    ])
                    .map_err(|e| map_sqlite_error("insert c1_newer", e))?;
                let c1_new = tx.last_insert_rowid();

                let mut msg_stmt = tx
                    .prepare(
                        "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                         VALUES (?1, ?2, 'assistant', ?3, '2026-01-01', ?4, ?5)",
                    )
                    .map_err(|e| map_sqlite_error("prepare interleaved msg insert", e))?;

                // 80 rounds × 2 messages = 160 strictly interleaved rows.
                for round in 0..80usize {
                    let c0_cid = if round % 2 == 0 { c0_old } else { c0_new };
                    let c1_cid = if round % 2 == 0 { c1_old } else { c1_new };
                    let per_chat_idx = (round / 2) as i64;

                    let mut c0_terms = vec![format!("interleaved_common round_{round}")];
                    if round == 3 {
                        c0_terms.push("rare_c0_only".to_string());
                    }
                    if round == 10 || round == 11 {
                        c0_terms.push("rare_shared_both".to_string());
                    }
                    // Hit #65 globally: hits 0..64 live in C1, ONLY hit 65 lives in C0!
                    if round == 79 {
                        c0_terms.push("boundary_65th_in_c0".to_string());
                    }
                    let c0_mes = c0_terms.join(" ");
                    let c0_raw = serde_json::json!({"name": "C0", "mes": c0_mes}).to_string();
                    msg_stmt
                        .execute(params![c0_cid, per_chat_idx, "C0", c0_mes, c0_raw])
                        .map_err(|e| map_sqlite_error("insert c0 interleaved msg", e))?;

                    let mut c1_terms = vec![format!("interleaved_common round_{round}")];
                    if round < 10 {
                        c1_terms.push("rare_c1_only".to_string());
                    }
                    if round == 10 || round == 11 {
                        c1_terms.push("rare_shared_both".to_string());
                    }
                    if round < FTS_GLOBAL_PROBE_LIMIT {
                        c1_terms.push("boundary_65th_in_c0".to_string());
                    }
                    if round < 70 {
                        c1_terms.push("freq_c1_only".to_string());
                    }
                    let c1_mes = c1_terms.join(" ");
                    let c1_raw = serde_json::json!({"name": "C1", "mes": c1_mes}).to_string();
                    msg_stmt
                        .execute(params![c1_cid, per_chat_idx, "C1", c1_mes, c1_raw])
                        .map_err(|e| map_sqlite_error("insert c1 interleaved msg", e))?;
                }
                Ok((vec![c0_old, c0_new], vec![c1_old, c1_new]))
            })
            .unwrap();

        async fn assert_interleaved_parity(repo: &SqliteChatRepository) {
            // Absent word returns empty; header-only matches strictly its own character.
            assert!(
                repo.search_chats("absentword", Some("C0"))
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                repo.search_chats("c1_header_only", Some("C0"))
                    .await
                    .unwrap()
                    .is_empty()
            );
            let c0_hdr = repo
                .search_chats("c0_header_only", Some("C0"))
                .await
                .unwrap();
            assert_eq!(
                c0_hdr
                    .iter()
                    .map(|r| r.file_name.as_str())
                    .collect::<Vec<_>>(),
                vec!["c0_older.jsonl"]
            );

            // Rare term only in C1 never leaks into C0; rare term only in C0 matches only C0.
            assert!(
                repo.search_chats("rare_c1_only", Some("C0"))
                    .await
                    .unwrap()
                    .is_empty()
            );
            let c0_rare = repo.search_chats("rare_c0_only", Some("C0")).await.unwrap();
            assert_eq!(
                c0_rare
                    .iter()
                    .map(|r| r.file_name.as_str())
                    .collect::<Vec<_>>(),
                vec!["c0_newer.jsonl"]
            );

            // Rare term in both C0 and C1 returns ONLY C0's chats in descending date order.
            let c0_shared_rare = repo
                .search_chats("rare_shared_both", Some("C0"))
                .await
                .unwrap();
            assert_eq!(
                c0_shared_rare
                    .iter()
                    .map(|r| r.file_name.as_str())
                    .collect::<Vec<_>>(),
                vec!["c0_newer.jsonl", "c0_older.jsonl"]
            );

            // Boundary 65th hit: first 64 FTS hits are in C1, 65th hit is in C0 -> Stage 2 MUST find C0!
            let boundary = repo
                .search_chats("boundary_65th_in_c0", Some("C0"))
                .await
                .unwrap();
            assert_eq!(
                boundary
                    .iter()
                    .map(|r| r.file_name.as_str())
                    .collect::<Vec<_>>(),
                vec!["c0_newer.jsonl"]
            );

            // High-frequency term only in C1 (>= 64 hits) never leaks into C0 even inside C0's bounds.
            assert!(
                repo.search_chats("freq_c1_only", Some("C0"))
                    .await
                    .unwrap()
                    .is_empty()
            );

            // High-frequency term in both C0 and C1 returns ONLY C0's chats in descending date order,
            // matching unscoped search filtered by character_name == "C0".
            let c0_common = repo
                .search_chats("interleaved_common", Some("C0"))
                .await
                .unwrap();
            let c0_files: Vec<String> = c0_common.iter().map(|r| r.file_name.clone()).collect();
            assert_eq!(c0_files, vec!["c0_newer.jsonl", "c0_older.jsonl"]);

            let unscoped_c0_files: Vec<String> = repo
                .search_chats("interleaved_common", None)
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.character_name == "C0")
                .map(|r| r.file_name)
                .collect();
            assert_eq!(c0_files, unscoped_c0_files);
        }

        // Phase A: C0 is exactly 50% of DB (80 / 160) -> Stage 2 takes unbounded path (skips MIN/MAX).
        lib.with_read(|conn| {
            let scope = ActiveChatIds::from_vec(c0_ids.clone());
            let mut cache = ScopedFtsCache::new();
            let mut out = HashSet::new();
            query_fts_chat_ids_scoped(
                conn,
                "\"interleaved_common\"",
                &scope,
                &mut cache,
                &mut out,
            )?;
            assert_eq!(out, c0_ids.iter().copied().collect());
            assert_eq!(cache.total_msg_count, Some(160));
            assert_eq!(
                cache.scope_entry,
                Some(ScopedFtsEntry {
                    active_len: 2,
                    scope_msg_count: 80,
                    rowid_bounds: None,
                })
            );
            Ok(())
        })
        .unwrap();
        assert_interleaved_parity(&repo).await;

        // Phase B: Add background characters (240 extra msgs) so C0 drops to 80 / 400 (20% < 50%) ->
        // Stage 2 now selects bounded `[min_id, max_id]` spanning all of C1's interleaved rows!
        lib.with_tx(|tx| {
            tx.execute(
                "INSERT INTO chats (
                    kind, owner_key, file_name, header_raw, chat_metadata_raw,
                    message_count, byte_size, revision, created_at_ms, updated_at_ms
                 ) VALUES ('character', 'Background', 'bg_chat', '{}', '{}', 240, 4096, 1, 500, 500)",
                [],
            )
            .map_err(|e| map_sqlite_error("insert bg chat", e))?;
            let bg_cid = tx.last_insert_rowid();
            let mut msg_stmt = tx
                .prepare(
                    "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                     VALUES (?1, ?2, 'assistant', 'Background', '2026-01-01', 'interleaved_common bg filler', '{\"mes\":\"interleaved_common bg filler\"}')",
                )
                .map_err(|e| map_sqlite_error("prepare bg msg", e))?;
            for idx in 0..240i64 {
                msg_stmt
                    .execute(params![bg_cid, idx])
                    .map_err(|e| map_sqlite_error("insert bg msg", e))?;
            }
            Ok(())
        })
        .unwrap();

        lib.with_read(|conn| {
            let scope = ActiveChatIds::from_vec(c0_ids.clone());
            let mut cache = ScopedFtsCache::new();
            let mut out = HashSet::new();
            query_fts_chat_ids_scoped(
                conn,
                "\"interleaved_common\"",
                &scope,
                &mut cache,
                &mut out,
            )?;
            assert_eq!(out, c0_ids.iter().copied().collect());
            assert_eq!(cache.total_msg_count, Some(400));
            let Some(ScopedFtsEntry {
                active_len: len,
                scope_msg_count: count,
                rowid_bounds: Some(Some((min_id, max_id))),
            }) = cache.scope_entry
            else {
                panic!(
                    "expected Stage 2 bounded path with cached bounds, got {:?}",
                    cache.scope_entry
                );
            };
            assert_eq!((len, count), (2, 80));
            // Verify C1 rows genuinely fall strictly inside C0's [min_id, max_id] bounds.
            let c1_in_bounds: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM chat_messages WHERE chat_id IN (?1, ?2) AND id BETWEEN ?3 AND ?4",
                    params![c1_ids[0], c1_ids[1], min_id, max_id],
                    |r| r.get(0),
                )
                .map_err(|e| map_sqlite_error("count c1 inside c0 bounds", e))?;
            assert!(c1_in_bounds >= 79);
            Ok(())
        })
        .unwrap();
        assert_interleaved_parity(&repo).await;
    }

    #[tokio::test]
    async fn scoped_fts_two_stage_narrow_multi_term_group_and_stale_message_count_safety() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = SqliteChatRepository::new(
            Arc::clone(&lib),
            ChatBackupSettings::default(),
            Arc::default(),
            4 * 1024 * 1024,
        );

        // Seed 10 characters: C0 has 2 chats (old + new, 20 msgs total), C1..C9 have 20 msgs each
        // (180 msgs), plus 2 group chats (10 msgs total) => 210 total msgs; C0 is ~9.5% (< 50%).
        let c0_chat_ids = lib
            .with_tx(|tx| {
                let mut chat_stmt = tx
                    .prepare(
                        "INSERT INTO chats (
                            kind, owner_key, file_name, header_raw, chat_metadata_raw,
                            message_count, byte_size, revision, created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, '{}', ?5, 1024, 1, ?6, ?6)",
                    )
                    .map_err(|e| map_sqlite_error("prepare narrow chat", e))?;
                let mut msg_stmt = tx
                    .prepare(
                        "INSERT INTO chat_messages (chat_id, msg_idx, role, name, send_date, mes, raw_json)
                         VALUES (?1, ?2, 'assistant', ?3, '2026-01-01', ?4, ?5)",
                    )
                    .map_err(|e| map_sqlite_error("prepare narrow msg", e))?;

                // C0 old chat (10 msgs): has lighthouse + lantern + cross-msg rare_beacon + short "zx".
                chat_stmt
                    .execute(params![
                        "character",
                        "C0",
                        "c0_old",
                        r#"{"character_name":"C0","chat_metadata":{"note":"c0_old_hdr"}}"#,
                        10i64,
                        1000i64
                    ])
                    .map_err(|e| map_sqlite_error("insert c0_old", e))?;
                let c0_old = tx.last_insert_rowid();
                for idx in 0..10i64 {
                    let mes = match idx {
                        0 => "lighthouse_freq alpha_msg",
                        1 => "lantern_freq beta_msg",
                        2 => "rare_beacon gamma_msg",
                        3 => "short marker zx here",
                        _ => "lighthouse_freq filler",
                    };
                    let raw = serde_json::json!({"name": "C0", "mes": mes}).to_string();
                    msg_stmt
                        .execute(params![c0_old, idx, "C0", mes, raw])
                        .map_err(|e| map_sqlite_error("insert c0_old msg", e))?;
                }

                // Background characters C1..C9 (9 × 20 = 180 msgs) inserted between C0 old & C0 new.
                for ch in 1..=9usize {
                    let owner = format!("C{ch}");
                    let stem = format!("c{ch}_main");
                    chat_stmt
                        .execute(params![
                            "character",
                            owner,
                            stem,
                            format!(r#"{{"character_name":"{owner}"}}"#),
                            20i64,
                            2000 + ch as i64
                        ])
                        .map_err(|e| map_sqlite_error("insert other char", e))?;
                    let cid = tx.last_insert_rowid();
                    for idx in 0..20i64 {
                        let mes = if idx % 2 == 0 {
                            "lighthouse_freq lantern_freq background"
                        } else {
                            "lighthouse_freq background"
                        };
                        let raw = serde_json::json!({"name": owner, "mes": mes}).to_string();
                        msg_stmt
                            .execute(params![cid, idx, owner, mes, raw])
                            .map_err(|e| map_sqlite_error("insert other msg", e))?;
                    }
                }

                // C0 new chat (10 msgs): has lighthouse_freq + global_unique_anchor, NOT lantern_freq/rare_beacon.
                chat_stmt
                    .execute(params![
                        "character",
                        "C0",
                        "c0_new",
                        r#"{"character_name":"C0","chat_metadata":{"note":"c0_new_hdr"}}"#,
                        10i64,
                        5000i64
                    ])
                    .map_err(|e| map_sqlite_error("insert c0_new", e))?;
                let c0_new = tx.last_insert_rowid();
                for idx in 0..10i64 {
                    let mes = if idx == 0 {
                        "lighthouse_freq global_unique_anchor"
                    } else {
                        "lighthouse_freq recent_c0"
                    };
                    let raw = serde_json::json!({"name": "C0", "mes": mes}).to_string();
                    msg_stmt
                        .execute(params![c0_new, idx, "C0", mes, raw])
                        .map_err(|e| map_sqlite_error("insert c0_new msg", e))?;
                }

                // Two group chats (5 msgs each = 10 msgs) sharing lighthouse_freq + group-only rare token.
                for (stem, ts, extra) in [
                    ("grp_alpha", 3000i64, "rare_group_only"),
                    ("grp_beta", 4000i64, "group_beta_only"),
                ] {
                    chat_stmt
                        .execute(params!["group", "", stem, r#"{"chat_metadata":{}}"#, 5i64, ts])
                        .map_err(|e| map_sqlite_error("insert group chat", e))?;
                    let gid = tx.last_insert_rowid();
                    for idx in 0..5i64 {
                        let mes = if idx == 0 {
                            format!("lighthouse_freq {extra}")
                        } else {
                            "lighthouse_freq group_common".to_string()
                        };
                        let raw = serde_json::json!({"name": "Member", "mes": mes}).to_string();
                        msg_stmt
                            .execute(params![gid, idx, "Member", mes, raw])
                            .map_err(|e| map_sqlite_error("insert group msg", e))?;
                    }
                }

                Ok(vec![c0_old, c0_new])
            })
            .unwrap();

        // 1. Narrow C0 high-frequency term hits BOTH old & new C0 chats in descending date order
        //    via Stage 2 bounded path, and cache reuses bounds for unchanged cardinality.
        lib.with_read(|conn| {
            let scope = ActiveChatIds::from_vec(c0_chat_ids.clone());
            let mut cache = ScopedFtsCache::new();
            let mut out1 = HashSet::new();
            query_fts_chat_ids_scoped(conn, "\"lighthouse_freq\"", &scope, &mut cache, &mut out1)?;
            assert_eq!(out1, c0_chat_ids.iter().copied().collect());
            assert_eq!(cache.total_msg_count, Some(210));
            assert!(matches!(
                cache.scope_entry,
                Some(ScopedFtsEntry {
                    active_len: 2,
                    scope_msg_count: 20,
                    rowid_bounds: Some(Some(_)),
                })
            ));

            let mut out2 = HashSet::new();
            query_fts_chat_ids_scoped(conn, "\"lantern_freq\"", &scope, &mut cache, &mut out2)?;
            assert_eq!(out2, HashSet::from([c0_chat_ids[0]]));
            assert!(matches!(
                cache.scope_entry,
                Some(ScopedFtsEntry {
                    active_len: 2,
                    scope_msg_count: 20,
                    rowid_bounds: Some(Some(_)),
                })
            ));
            Ok(())
        })
        .unwrap();

        let c0_highfreq = repo
            .search_chats("lighthouse_freq", Some("C0"))
            .await
            .unwrap();
        assert_eq!(
            c0_highfreq
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["c0_new.jsonl", "c0_old.jsonl"]
        );

        // 2. Multi-term AND: rare + high-frequency (both orders), two high-frequency terms,
        //    and short (< 3 char) + FTS term (both rare and frequent).
        for query in [
            "rare_beacon lighthouse_freq",
            "lighthouse_freq rare_beacon",
            "lighthouse_freq lantern_freq",
            "zx lighthouse_freq",
            "lighthouse_freq zx",
            "zx rare_beacon",
        ] {
            let hits = repo.search_chats(query, Some("C0")).await.unwrap();
            assert_eq!(
                hits.iter()
                    .map(|r| r.file_name.as_str())
                    .collect::<Vec<_>>(),
                vec!["c0_old.jsonl"],
                "unexpected result for C0 query `{query}`"
            );
        }

        // 3. Unscoped multi-term AND where term 1 narrows active to <= SQLITE_IN_BATCH_SIZE and
        //    term 2 exercises scoped Stage 1 (absent / rare) and Stage 2 (frequent).
        assert!(
            repo.search_chats("global_unique_anchor absentword", None)
                .await
                .unwrap()
                .is_empty()
        );
        let global_narrow_freq = repo
            .search_chats("global_unique_anchor lighthouse_freq", None)
            .await
            .unwrap();
        assert_eq!(
            global_narrow_freq
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["c0_new.jsonl"]
        );
        let global_narrow_rare = repo
            .search_chats("rare_beacon lantern_freq", None)
            .await
            .unwrap();
        assert_eq!(
            global_narrow_rare
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["c0_old.jsonl"]
        );

        // 4. Group scopes (all groups & subset allowlist) with absent / rare / frequent terms.
        assert!(
            repo.search_group_chats("absentword", None)
                .await
                .unwrap()
                .is_empty()
        );
        let all_groups_freq = repo
            .search_group_chats("lighthouse_freq", None)
            .await
            .unwrap();
        assert_eq!(
            all_groups_freq
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["grp_beta.jsonl", "grp_alpha.jsonl"]
        );
        let subset_group = vec!["grp_alpha.jsonl".to_string()];
        let subset_rare = repo
            .search_group_chats("rare_group_only", Some(&subset_group))
            .await
            .unwrap();
        assert_eq!(
            subset_rare
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["grp_alpha.jsonl"]
        );
        assert!(
            repo.search_group_chats("group_beta_only", Some(&subset_group))
                .await
                .unwrap()
                .is_empty()
        );

        // 5. Stale/zero `chats.message_count` safety: zeroing `message_count` MUST NEVER drop real
        //    matching chats — Stage 2 falls back to unbounded FTS5 and preserves exact parity!
        lib.with_write(|conn| {
            conn.execute(
                "UPDATE chats SET message_count = 0 WHERE owner_key = 'C0'",
                [],
            )
            .map_err(|e| map_sqlite_error("zero c0 message_count", e))?;
            Ok(())
        })
        .unwrap();

        lib.with_read(|conn| {
            let scope = ActiveChatIds::from_vec(c0_chat_ids.clone());
            let mut cache = ScopedFtsCache::new();
            let mut out = HashSet::new();
            query_fts_chat_ids_scoped(conn, "\"lighthouse_freq\"", &scope, &mut cache, &mut out)?;
            assert_eq!(out, c0_chat_ids.iter().copied().collect());
            assert_eq!(
                cache.scope_entry,
                Some(ScopedFtsEntry {
                    active_len: 2,
                    scope_msg_count: 0,
                    rowid_bounds: None,
                }),
                "zero/stale scope message_count must skip MIN/MAX and fall back to unbounded"
            );
            Ok(())
        })
        .unwrap();

        let stale_c0_freq = repo
            .search_chats("lighthouse_freq", Some("C0"))
            .await
            .unwrap();
        assert_eq!(
            stale_c0_freq
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["c0_new.jsonl", "c0_old.jsonl"]
        );
        let stale_c0_and = repo
            .search_chats("rare_beacon lighthouse_freq zx", Some("C0"))
            .await
            .unwrap();
        assert_eq!(
            stale_c0_and
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["c0_old.jsonl"]
        );
        let stale_c0_hdr = repo.search_chats("c0_old_hdr", Some("C0")).await.unwrap();
        assert_eq!(
            stale_c0_hdr
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["c0_old.jsonl"]
        );

        // Even zeroing EVERY chat's `message_count` globally preserves 100% exact results.
        lib.with_write(|conn| {
            conn.execute("UPDATE chats SET message_count = 0", [])
                .map_err(|e| map_sqlite_error("zero all message_count", e))?;
            Ok(())
        })
        .unwrap();
        let all_zero_c0 = repo
            .search_chats("lighthouse_freq", Some("C0"))
            .await
            .unwrap();
        assert_eq!(
            all_zero_c0
                .iter()
                .map(|r| r.file_name.as_str())
                .collect::<Vec<_>>(),
            vec!["c0_new.jsonl", "c0_old.jsonl"]
        );
    }
}
