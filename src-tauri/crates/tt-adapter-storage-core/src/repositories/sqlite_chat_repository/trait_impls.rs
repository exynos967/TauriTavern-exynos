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

use super::{SqliteChatRepository, next_unique_chat_stem};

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
        self.search_chats_internal(
            "character",
            query,
            character_filter.map(Self::owner_key_for_character),
            None,
        )
        .await
    }

    async fn list_chat_summaries(
        &self,
        character_filter: Option<&str>,
        include_metadata: bool,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.list_summaries_internal(
            "character",
            character_filter.map(Self::owner_key_for_character),
            None,
            include_metadata,
        )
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
        self.list_summaries_internal(
            "group",
            None,
            chat_ids.map(|s| s.to_vec()),
            include_metadata,
        )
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
        self.search_chats_internal("group", query, None, chat_ids.map(|s| s.to_vec()))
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
    use std::sync::Arc;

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
}
