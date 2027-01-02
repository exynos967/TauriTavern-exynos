use std::io::Read;

use async_trait::async_trait;
use chrono::Utc;
use rusqlite::{OptionalExtension, Transaction, params};

use crate::sqlite::migration::{parse_chat_jsonl_records, sha256_hex};
use crate::sqlite::{map_sqlite_error, now_epoch_ms};
use tt_contracts::chat::{ChatBackupCatalogEntry, ChatBackupStorageStats, ChatSearchResult};
use tt_domain::errors::DomainError;
use tt_domain::models::filename::sanitize_filename;
use tt_domain::models::settings::ChatBackupSettings;
use tt_ports::byte_reader::ByteReader;
use tt_ports::settings::ChatBackupRuntime;

use super::{SqliteChatRepository, next_unique_chat_stem};
use crate::repositories::VecByteReader;

const CHAT_BACKUP_ZSTD_LEVEL: i32 = 3;
const MAX_CHAT_BACKUP_DECOMPRESSED_BYTES: usize = 256 * 1024 * 1024;
const BACKUP_COMPACT_MIN_RECLAIM_BYTES: u64 = 16 * 1024 * 1024;
const BACKUP_COMPACT_MIN_RATIO_PERCENT: u64 = 15;
const BACKUP_COMPACT_ABSOLUTE_BYTES: u64 = 64 * 1024 * 1024;

fn validate_backup_raw_size_with_limit(
    logical: &str,
    raw_len: usize,
    max_bytes: usize,
) -> Result<(), DomainError> {
    if raw_len > max_bytes {
        return Err(DomainError::InvalidData(format!(
            "Chat backup {logical} raw size {raw_len} exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    Ok(())
}

fn decode_backup_bytes_with_limit(
    logical: &str,
    format: &str,
    byte_size: i64,
    payload: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, DomainError> {
    if format == "zstd" {
        if byte_size > max_bytes as i64 {
            return Err(DomainError::InvalidData(format!(
                "Zstd backup {logical} declared size {byte_size} exceeds limit {max_bytes}"
            )));
        }
        let dec = zstd::stream::read::Decoder::new(&payload[..])
            .map_err(|e| DomainError::InvalidData(format!("Decode zstd backup {logical}: {e}")))?;
        let mut out = Vec::new();
        dec.take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut out)
            .map_err(|e| {
                DomainError::InvalidData(format!("Decompress zstd backup {logical}: {e}"))
            })?;
        if out.len() > max_bytes {
            return Err(DomainError::InvalidData(format!(
                "Decompressed zstd backup {logical} exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
        if byte_size > 0 && out.len() as i64 != byte_size {
            return Err(DomainError::InvalidData(format!(
                "Decompressed zstd backup {logical} size mismatch: expected {byte_size} bytes, got {}",
                out.len()
            )));
        }
        Ok(out)
    } else {
        if payload.len() > max_bytes {
            return Err(DomainError::InvalidData(format!(
                "Plain chat backup {logical} size {} exceeds maximum allowed size of {max_bytes} bytes",
                payload.len()
            )));
        }
        if byte_size > 0 && payload.len() as i64 != byte_size {
            return Err(DomainError::InvalidData(format!(
                "Plain chat backup {logical} size mismatch: expected {byte_size} bytes, got {}",
                payload.len()
            )));
        }
        Ok(payload)
    }
}

impl SqliteChatRepository {
    pub(super) async fn create_chat_backup_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        automatic: bool,
    ) -> Result<(), DomainError> {
        self.create_chat_backup_internal_with_limit(
            kind,
            owner_key,
            stem,
            automatic,
            MAX_CHAT_BACKUP_DECOMPRESSED_BYTES,
        )
        .await
    }

    async fn create_chat_backup_internal_with_limit(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        automatic: bool,
        max_raw_bytes: usize,
    ) -> Result<(), DomainError> {
        let policy = *self.backup_policy.read().await;
        if policy.history_disabled() {
            return Ok(());
        }
        if automatic && !policy.automatic_enabled {
            return Ok(());
        }

        let prefix = if kind == "group" {
            format!("chat_group_{}", sanitize_filename(&stem))
        } else {
            format!("chat_{}", sanitize_filename(&owner_key))
        };
        let source_name = if kind == "group" {
            stem.clone()
        } else {
            format!("{owner_key}/{stem}")
        };

        self.library
            .tx_async(move |tx| {
                let bytes = Self::build_jsonl_bytes_from_db(tx, kind, &owner_key, &stem)?;
                validate_backup_raw_size_with_limit(&source_name, bytes.len(), max_raw_bytes)?;
                let content_sig = sha256_hex(&bytes);

                // Deduplicate identical consecutive automatic backups for the same prefix.
                if automatic {
                    let latest_sig: Option<String> = tx
                        .query_row(
                            "SELECT content_sig FROM chat_backups
                             WHERE prefix = ?1
                             ORDER BY created_at_ms DESC LIMIT 1",
                            [&prefix],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| map_sqlite_error("Check latest backup signature", e))?;
                    if latest_sig.as_deref() == Some(content_sig.as_str()) {
                        return Ok(());
                    }
                }

                let parsed = parse_chat_jsonl_records(&bytes)?;
                let compressed = zstd::stream::encode_all(&bytes[..], CHAT_BACKUP_ZSTD_LEVEL)
                    .map_err(|e| {
                        DomainError::InternalError(format!("Compress chat backup failed: {e}"))
                    })?;

                let now = now_epoch_ms();
                let ts = Utc::now().format("%Y%m%d-%H%M%S%3f");
                let file_name = format!("{prefix}_{ts}.jsonl");

                tx.execute(
                    "INSERT OR REPLACE INTO chat_backups (
                        file_name, backup_kind, prefix, source_name, content_sig, format,
                        byte_size, compressed_size, message_count, last_message_preview,
                        last_message_date, created_at_ms, payload
                    ) VALUES (?1, ?2, ?3, ?4, ?5, 'zstd', ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        file_name,
                        kind,
                        prefix,
                        source_name,
                        content_sig,
                        bytes.len() as i64,
                        compressed.len() as i64,
                        parsed.messages.len() as i64,
                        parsed.last_message_preview,
                        parsed.last_message_date,
                        now,
                        compressed,
                    ],
                )
                .map_err(|e| map_sqlite_error("Insert chat_backup", e))?;

                let _ = prune_backups_in_tx(tx, &policy)?;
                Ok(())
            })
            .await
    }

    pub(super) async fn list_chat_backups_internal(
        &self,
    ) -> Result<Vec<ChatSearchResult>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT source_name, file_name, compressed_size, message_count,
                                last_message_preview, created_at_ms
                         FROM chat_backups
                         ORDER BY created_at_ms DESC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list_chat_backups", e))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok(ChatSearchResult {
                            character_name: r.get(0)?,
                            file_name: r.get(1)?,
                            file_size: r.get::<_, i64>(2)?.max(0) as u64,
                            message_count: r.get::<_, i64>(3)?.max(0) as usize,
                            preview: r.get(4)?,
                            date: r.get(5)?,
                            chat_id: None,
                            chat_metadata: None,
                            revision: None,
                        })
                    })
                    .map_err(|e| map_sqlite_error("Query list_chat_backups", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect list_chat_backups", e))
            })
            .await
    }

    pub(super) async fn list_chat_backup_catalog_internal(
        &self,
    ) -> Result<Vec<ChatBackupCatalogEntry>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT file_name, compressed_size, created_at_ms, message_count
                         FROM chat_backups
                         ORDER BY created_at_ms DESC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list_chat_backup_catalog", e))?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok(ChatBackupCatalogEntry {
                            file_name: r.get(0)?,
                            stored_size: r.get::<_, i64>(1)?.max(0) as u64,
                            backup_date: r.get(2)?,
                            message_count: Some(r.get::<_, i64>(3)?.max(0) as usize),
                        })
                    })
                    .map_err(|e| map_sqlite_error("Query list_chat_backup_catalog", e))?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect list_chat_backup_catalog", e))
            })
            .await
    }

    pub(super) async fn read_decoded_backup_bytes(
        &self,
        backup_file_name: &str,
    ) -> Result<Vec<u8>, DomainError> {
        let logical = backup_file_name
            .strip_suffix(".zst")
            .unwrap_or(backup_file_name)
            .to_owned();
        self.library
            .read_async(move |conn| {
                let row: Option<(String, i64, Vec<u8>)> = conn
                    .query_row(
                        "SELECT format, byte_size, payload FROM chat_backups WHERE file_name = ?1",
                        [&logical],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read chat backup payload", e))?;
                let Some((format, byte_size, payload)) = row else {
                    return Err(DomainError::NotFound(format!(
                        "Chat backup not found: {logical}"
                    )));
                };
                decode_backup_bytes_with_limit(
                    &logical,
                    &format,
                    byte_size,
                    payload,
                    MAX_CHAT_BACKUP_DECOMPRESSED_BYTES,
                )
            })
            .await
    }

    pub(super) async fn open_chat_backup_download_internal(
        &self,
        backup_file_name: &str,
    ) -> Result<Box<dyn ByteReader>, DomainError> {
        let decoded = self.read_decoded_backup_bytes(backup_file_name).await?;
        Ok(Box::new(VecByteReader::new(decoded)))
    }

    pub(super) async fn restore_character_backup_internal(
        &self,
        backup_file_name: &str,
        character_name: &str,
        character_display_name: &str,
    ) -> Result<Vec<String>, DomainError> {
        let bytes = self.read_decoded_backup_bytes(backup_file_name).await?;
        let owner_key = Self::owner_key_for_character(character_name);
        let base_stem = sanitize_filename(&format!(
            "{} - Restored {}",
            if character_display_name.trim().is_empty() {
                &owner_key
            } else {
                character_display_name
            },
            Utc::now().format("%Y-%m-%d@%Hh%Mm%Ss")
        ));
        self.library
            .tx_async(move |tx| {
                let stem = next_unique_chat_stem(tx, "character", &owner_key, &base_stem)?;
                Self::upsert_chat_bytes_in_tx(tx, "character", &owner_key, &stem, &bytes, true)?;
                Ok(vec![format!("{stem}.jsonl")])
            })
            .await
    }

    pub(super) async fn restore_group_backup_internal(
        &self,
        backup_file_name: &str,
    ) -> Result<String, DomainError> {
        let bytes = self.read_decoded_backup_bytes(backup_file_name).await?;
        let base_stem = format!("restored-{}", uuid::Uuid::new_v4());
        self.library
            .tx_async(move |tx| {
                let stem = next_unique_chat_stem(tx, "group", "", &base_stem)?;
                Self::upsert_chat_bytes_in_tx(tx, "group", "", &stem, &bytes, true)?;
                Ok(stem)
            })
            .await
    }

    async fn compact_backups_if_reclaimable(&self, reason: &'static str) {
        if let Err(error) = self
            .library
            .compact_if_reclaimable(
                BACKUP_COMPACT_MIN_RECLAIM_BYTES,
                BACKUP_COMPACT_MIN_RATIO_PERCENT,
                BACKUP_COMPACT_ABSOLUTE_BYTES,
            )
            .await
        {
            tracing::warn!(
                reason,
                "Best-effort SQLite compaction after chat backup cleanup failed: {error}"
            );
        }
    }

    pub(super) async fn delete_chat_backup_internal(
        &self,
        backup_file_name: &str,
    ) -> Result<(), DomainError> {
        let logical = backup_file_name
            .strip_suffix(".zst")
            .unwrap_or(backup_file_name)
            .to_owned();
        self.library
            .write_async(move |conn| {
                let deleted = conn
                    .execute("DELETE FROM chat_backups WHERE file_name = ?1", [&logical])
                    .map_err(|e| map_sqlite_error("Delete chat_backup", e))?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "Chat backup not found: {logical}"
                    )));
                }
                Ok(())
            })
            .await?;
        self.compact_backups_if_reclaimable("delete_chat_backup")
            .await;
        Ok(())
    }
}

fn prune_backups_in_tx(
    tx: &Transaction<'_>,
    policy: &ChatBackupSettings,
) -> Result<usize, DomainError> {
    if policy.history_disabled() {
        let deleted = tx
            .execute("DELETE FROM chat_backups", [])
            .map_err(|e| map_sqlite_error("Purge backups when history is disabled", e))?;
        return Ok(deleted);
    }

    let mut total_deleted = 0usize;

    if policy.max_files_per_prefix > 0 {
        let limit = policy.max_files_per_prefix;
        total_deleted += tx
            .execute(
                "DELETE FROM chat_backups WHERE file_name IN (
                    SELECT file_name FROM (
                        SELECT file_name,
                               ROW_NUMBER() OVER (PARTITION BY prefix ORDER BY created_at_ms DESC, file_name DESC) AS rn
                        FROM chat_backups
                    ) WHERE rn > ?1
                )",
                [limit],
            )
            .map_err(|e| map_sqlite_error("Prune backups per prefix", e))?;
    }

    if policy.max_total_files > 0 {
        let limit = policy.max_total_files;
        total_deleted += tx
            .execute(
                "DELETE FROM chat_backups WHERE file_name NOT IN (
                    SELECT file_name FROM chat_backups
                    ORDER BY created_at_ms DESC, file_name DESC
                    LIMIT ?1
                )",
                [limit],
            )
            .map_err(|e| map_sqlite_error("Prune backups max_total_files", e))?;
    }

    if policy.max_total_bytes > 0 {
        let max_bytes = policy.max_total_bytes;
        let mut stmt = tx
            .prepare_cached(
                "SELECT file_name, compressed_size FROM chat_backups
                 ORDER BY created_at_ms DESC, file_name DESC",
            )
            .map_err(|e| map_sqlite_error("Query backups for byte quota", e))?;
        let rows: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| map_sqlite_error("Scan backups for byte quota", e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| map_sqlite_error("Collect backups for byte quota", e))?;
        drop(stmt);

        let mut running = 0i64;
        let mut to_delete = Vec::new();
        for (name, size) in rows {
            running = running.saturating_add(size.max(0));
            if running > max_bytes {
                to_delete.push(name);
            }
        }
        for name in to_delete {
            total_deleted += tx
                .execute("DELETE FROM chat_backups WHERE file_name = ?1", [name])
                .map_err(|e| map_sqlite_error("Evict backup exceeding byte quota", e))?;
        }
    }
    Ok(total_deleted)
}

#[async_trait]
impl ChatBackupRuntime for SqliteChatRepository {
    async fn apply_chat_backup_settings(
        &self,
        settings: ChatBackupSettings,
    ) -> Result<(), DomainError> {
        self.set_chat_backup_settings(settings).await?;
        self.reconcile_chat_backups().await
    }

    async fn set_chat_backup_settings(
        &self,
        settings: ChatBackupSettings,
    ) -> Result<(), DomainError> {
        settings
            .validate()
            .map_err(|e| DomainError::InvalidData(e.message()))?;
        *self.backup_policy.write().await = settings;
        Ok(())
    }

    async fn reconcile_chat_backups(&self) -> Result<(), DomainError> {
        let policy = *self.backup_policy.read().await;
        let deleted = self
            .library
            .tx_async(move |tx| prune_backups_in_tx(tx, &policy))
            .await?;
        if deleted > 0 {
            self.compact_backups_if_reclaimable("reconcile_chat_backups")
                .await;
        }
        Ok(())
    }

    async fn get_chat_backup_storage_stats(
        &self,
    ) -> Result<Option<ChatBackupStorageStats>, DomainError> {
        self.library
            .read_async(|conn| {
                let (orig, stored): (i64, i64) = conn
                    .query_row(
                        "SELECT COALESCE(SUM(byte_size), 0), COALESCE(SUM(compressed_size), 0)
                         FROM chat_backups",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| map_sqlite_error("Query chat_backup storage stats", e))?;
                Ok(Some(ChatBackupStorageStats {
                    original_bytes: orig.max(0) as u64,
                    stored_bytes: stored.max(0) as u64,
                }))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::sqlite::SqliteLibrary;
    use tt_contracts::chat::ChatTarget;
    use tt_ports::repositories::chat_commit_repository::{
        ChatCommitOperation, ChatCommitRepository,
    };
    use tt_ports::repositories::chat_repository::ChatRepository;
    use tt_ports::repositories::group_chat_repository::GroupChatRepository;

    fn make_repo(
        library: Arc<SqliteLibrary>,
        settings: ChatBackupSettings,
    ) -> SqliteChatRepository {
        SqliteChatRepository::new(library, settings, Arc::default(), 4 * 1024 * 1024)
    }

    async fn seed_chat(repo: &SqliteChatRepository, target: ChatTarget, payload: &str) {
        let begin = repo
            .begin(
                target,
                ChatCommitOperation::Payload {
                    force: true,
                    cold_source: None,
                },
            )
            .await
            .expect("begin commit");
        repo.append(&begin.session_id, 0, payload.as_bytes())
            .await
            .expect("append commit");
        repo.finish(&begin.session_id, payload.len() as u64)
            .await
            .expect("finish commit");
    }

    #[tokio::test]
    async fn automatic_backup_respects_enabled_flag_deduplicates_identical_and_inserts_on_change() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(
            Arc::clone(&lib),
            ChatBackupSettings {
                automatic_enabled: false,
                zstd_compression_enabled: true,
                max_files_per_prefix: 10,
                max_total_files: 50,
                max_total_bytes: 10 * 1024 * 1024,
            },
        );

        let v1 = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"bk-1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"version one","send_date":"2026-01-01"}"#,
            "\n"
        );
        let char_target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "session1".to_string(),
        };
        let group_target = ChatTarget::Group {
            chat_id: "grp1".to_string(),
        };
        seed_chat(&repo, char_target.clone(), v1).await;
        seed_chat(&repo, group_target, v1).await;

        // automatic_enabled = false skips automatic backups for both character & group chats.
        repo.backup_chat_automatic("Alice", "session1")
            .await
            .unwrap();
        repo.backup_group_chat_automatic("grp1").await.unwrap();
        assert!(repo.list_chat_backup_catalog().await.unwrap().is_empty());

        // Enable automatic backups and create first backup.
        repo.set_chat_backup_settings(ChatBackupSettings {
            automatic_enabled: true,
            zstd_compression_enabled: true,
            max_files_per_prefix: 10,
            max_total_files: 50,
            max_total_bytes: 10 * 1024 * 1024,
        })
        .await
        .unwrap();

        repo.backup_chat_automatic("Alice", "session1")
            .await
            .unwrap();
        assert_eq!(repo.list_chat_backup_catalog().await.unwrap().len(), 1);

        // Backdate the first backup's file_name and created_at_ms so same-millisecond PK
        // replacement can never mask a broken deduplication check or a second insert.
        lib.with_write(|conn| {
            conn.execute(
                "UPDATE chat_backups SET file_name = 'chat_Alice_20250101-000000001.jsonl', created_at_ms = 1000",
                [],
            )
            .map_err(|e| map_sqlite_error("backdate backup", e))?;
            Ok(())
        })
        .unwrap();

        // Identical content deduplicates without inserting a new row.
        repo.backup_chat_automatic("Alice", "session1")
            .await
            .unwrap();
        let after_dedup = repo.list_chat_backup_catalog().await.unwrap();
        assert_eq!(after_dedup.len(), 1);
        assert_eq!(
            after_dedup[0].file_name,
            "chat_Alice_20250101-000000001.jsonl"
        );

        // Changed content inserts a new row.
        let v2 = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"bk-1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"version two changed","send_date":"2026-01-02"}"#,
            "\n"
        );
        seed_chat(&repo, char_target, v2).await;
        repo.backup_chat_automatic("Alice", "session1")
            .await
            .unwrap();
        let after_change = repo.list_chat_backup_catalog().await.unwrap();
        assert_eq!(after_change.len(), 2);
        assert!(
            after_change
                .iter()
                .any(|e| e.file_name == "chat_Alice_20250101-000000001.jsonl")
        );
    }

    #[tokio::test]
    async fn prune_backups_enforces_prefix_total_and_byte_quotas_and_reports_storage_stats() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(Arc::clone(&lib), ChatBackupSettings::default());

        // Seed deterministic rows across two character prefixes with known timestamps and sizes.
        let seed_rows: [(&str, &str, i64, i64, i64); 5] = [
            ("chat_Alice_01.jsonl", "chat_Alice", 1000, 400, 100),
            ("chat_Alice_02.jsonl", "chat_Alice", 2000, 500, 120),
            ("chat_Alice_03.jsonl", "chat_Alice", 5000, 600, 150),
            ("chat_Bob_01.jsonl", "chat_Bob", 3000, 300, 80),
            ("chat_Bob_02.jsonl", "chat_Bob", 4000, 350, 90),
        ];
        lib.with_tx(|tx| {
            for (name, prefix, ts, raw_sz, comp_sz) in seed_rows {
                tx.execute(
                    "INSERT INTO chat_backups (
                        file_name, backup_kind, prefix, source_name, content_sig, format,
                        byte_size, compressed_size, message_count, last_message_preview,
                        last_message_date, created_at_ms, payload
                    ) VALUES (?1, 'character', ?2, ?2, ?1, 'plain', ?3, ?4, 1, 'hi', '', ?5, X'7B7D')",
                    params![name, prefix, raw_sz, comp_sz, ts],
                )
                .map_err(|e| map_sqlite_error("seed chat_backups", e))?;
            }
            Ok(())
        })
        .unwrap();

        let stats_initial = repo
            .get_chat_backup_storage_stats()
            .await
            .unwrap()
            .expect("stats present");
        assert_eq!(stats_initial.original_bytes, 400 + 500 + 600 + 300 + 350);
        assert_eq!(stats_initial.stored_bytes, 100 + 120 + 150 + 80 + 90);

        // 1. max_files_per_prefix = 2 prunes only Alice's oldest (01) without touching Bob.
        repo.apply_chat_backup_settings(ChatBackupSettings {
            automatic_enabled: true,
            zstd_compression_enabled: true,
            max_files_per_prefix: 2,
            max_total_files: -1,
            max_total_bytes: -1,
        })
        .await
        .unwrap();
        let names_after_prefix: Vec<String> = repo
            .list_chat_backup_catalog()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_name)
            .collect();
        assert_eq!(
            names_after_prefix,
            vec![
                "chat_Alice_03.jsonl",
                "chat_Bob_02.jsonl",
                "chat_Bob_01.jsonl",
                "chat_Alice_02.jsonl",
            ]
        );

        // 2. max_total_files = 3 prunes globally oldest (Alice_02 at ts=2000).
        repo.apply_chat_backup_settings(ChatBackupSettings {
            automatic_enabled: true,
            zstd_compression_enabled: true,
            max_files_per_prefix: -1,
            max_total_files: 3,
            max_total_bytes: -1,
        })
        .await
        .unwrap();
        let names_after_total: Vec<String> = repo
            .list_chat_backup_catalog()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_name)
            .collect();
        assert_eq!(
            names_after_total,
            vec![
                "chat_Alice_03.jsonl",
                "chat_Bob_02.jsonl",
                "chat_Bob_01.jsonl",
            ]
        );

        // 3. max_total_bytes = 250 keeps newest Alice_03 (150) + Bob_02 (90) = 240 <= 250,
        //    and evicts Bob_01 (240 + 80 = 320 > 250).
        repo.apply_chat_backup_settings(ChatBackupSettings {
            automatic_enabled: true,
            zstd_compression_enabled: true,
            max_files_per_prefix: -1,
            max_total_files: -1,
            max_total_bytes: 250,
        })
        .await
        .unwrap();
        let names_after_bytes: Vec<String> = repo
            .list_chat_backup_catalog()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.file_name)
            .collect();
        assert_eq!(
            names_after_bytes,
            vec!["chat_Alice_03.jsonl", "chat_Bob_02.jsonl"]
        );

        let stats_final = repo
            .get_chat_backup_storage_stats()
            .await
            .unwrap()
            .expect("stats present");
        assert_eq!(stats_final.original_bytes, 600 + 350);
        assert_eq!(stats_final.stored_bytes, 150 + 90);
    }

    #[tokio::test]
    async fn download_and_decode_round_trips_zstd_and_plaintext_and_rejects_corrupt_or_missing() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(Arc::clone(&lib), ChatBackupSettings::default());

        let original = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"dl-1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"Compressed zstd payload check","send_date":"2026-01-01"}"#,
            "\n"
        );
        seed_chat(
            &repo,
            ChatTarget::Character {
                character_id: "Alice".to_string(),
                file_name: "dl_chat".to_string(),
            },
            original,
        )
        .await;
        repo.backup_chat("Alice", "dl_chat").await.unwrap();
        let zstd_name = repo.list_chat_backup_catalog().await.unwrap()[0]
            .file_name
            .clone();

        // Round-trip zstd row both without and with `.zst` suffix via ByteReader streaming.
        for query_name in [zstd_name.clone(), format!("{zstd_name}.zst")] {
            let mut reader = repo.open_chat_backup_download(&query_name).await.unwrap();
            let mut collected = Vec::new();
            loop {
                let chunk = reader.read_chunk(13).await.unwrap();
                if chunk.is_empty() {
                    break;
                }
                collected.extend_from_slice(&chunk);
            }
            assert_eq!(collected, original.as_bytes());
        }

        // Seed plaintext row and corrupt zstd row.
        let plain_payload = b"{\"chat_metadata\":{}}\n{\"name\":\"Plain\",\"mes\":\"raw\"}\n";
        lib.with_tx(|tx| {
            tx.execute(
                "INSERT INTO chat_backups (
                    file_name, backup_kind, prefix, source_name, content_sig, format,
                    byte_size, compressed_size, message_count, last_message_preview,
                    last_message_date, created_at_ms, payload
                ) VALUES
                    ('plain_backup.jsonl', 'character', 'chat_Plain', 'Plain/c1', 'sig-p', 'plain', ?1, ?1, 1, 'raw', '', 2000, ?2),
                    ('corrupt_zstd.jsonl', 'character', 'chat_Bad', 'Bad/c1', 'sig-b', 'zstd', 10, 10, 0, '', '', 3000, X'DEADBEEFCAFEBABE')",
                params![plain_payload.len() as i64, plain_payload.as_slice()],
            )
            .map_err(|e| map_sqlite_error("seed plain and corrupt backups", e))?;
            Ok(())
        })
        .unwrap();

        assert_eq!(
            repo.read_decoded_backup_bytes("plain_backup.jsonl")
                .await
                .unwrap(),
            plain_payload
        );
        assert_eq!(
            repo.read_decoded_backup_bytes("plain_backup.jsonl.zst")
                .await
                .unwrap(),
            plain_payload
        );

        let corrupt_err = repo
            .read_decoded_backup_bytes("corrupt_zstd.jsonl")
            .await
            .expect_err("corrupt zstd must return InvalidData");
        assert!(
            matches!(corrupt_err, DomainError::InvalidData(_)),
            "got: {corrupt_err:?}"
        );

        let missing_err = repo
            .open_chat_backup_download("does_not_exist.jsonl")
            .await
            .err()
            .expect("missing backup must return NotFound");
        assert!(
            matches!(missing_err, DomainError::NotFound(_)),
            "got: {missing_err:?}"
        );
    }

    #[tokio::test]
    async fn restore_character_and_group_backups_and_delete_backup_normalize_zst_and_avoid_collisions()
     {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(Arc::clone(&lib), ChatBackupSettings::default());

        let char_payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"rst-char"}}"#,
            "\n",
            r#"{"name":"You","is_user":true,"mes":"Restored char question","send_date":"2026-01-01"}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"Restored char answer","send_date":"2026-01-02"}"#,
            "\n"
        );
        let group_payload = concat!(
            r#"{"chat_metadata":{"integrity":"rst-grp"}}"#,
            "\n",
            r#"{"name":"Bob","is_user":false,"mes":"Restored group hello","send_date":"2026-01-03"}"#,
            "\n"
        );

        seed_chat(
            &repo,
            ChatTarget::Character {
                character_id: "Alice".to_string(),
                file_name: "orig_char".to_string(),
            },
            char_payload,
        )
        .await;
        seed_chat(
            &repo,
            ChatTarget::Group {
                chat_id: "orig_grp".to_string(),
            },
            group_payload,
        )
        .await;

        repo.backup_chat("Alice", "orig_char").await.unwrap();
        repo.backup_group_chat_automatic("orig_grp").await.unwrap();
        let catalog = repo.list_chat_backup_catalog().await.unwrap();
        let char_bk = catalog
            .iter()
            .find(|e| e.file_name.starts_with("chat_Alice_"))
            .expect("character backup")
            .file_name
            .clone();
        let grp_bk = catalog
            .iter()
            .find(|e| e.file_name.starts_with("chat_group_orig_grp_"))
            .expect("group backup")
            .file_name
            .clone();

        // Restore character backup twice (using `.zst` suffix on second call) and verify both
        // produce distinct stems with intact messages.
        let restored_1 = repo
            .restore_character_chat_backup(&char_bk, "Alice", "Alice Display")
            .await
            .unwrap();
        let restored_2 = repo
            .restore_character_chat_backup(&format!("{char_bk}.zst"), "Alice", "Alice Display")
            .await
            .unwrap();
        assert_eq!(restored_1.len(), 1);
        assert_eq!(restored_2.len(), 1);
        assert_ne!(restored_1[0], restored_2[0]);

        for file_name in [&restored_1[0], &restored_2[0]] {
            let read = repo
                .read_character_chat_messages("Alice", file_name, &[0, 1])
                .await
                .unwrap();
            assert_eq!(read.total_messages, 2);
            assert_eq!(read.messages[0].text, "Restored char question");
            assert_eq!(read.messages[1].text, "Restored char answer");
        }

        // Deterministic collision check on next_unique_chat_stem itself.
        let (stem_a, stem_b) = lib
            .with_tx(|tx| {
                let first = next_unique_chat_stem(tx, "character", "Alice", "orig_char")?;
                SqliteChatRepository::upsert_chat_bytes_in_tx(
                    tx,
                    "character",
                    "Alice",
                    &first,
                    char_payload.as_bytes(),
                    true,
                )?;
                let second = next_unique_chat_stem(tx, "character", "Alice", "orig_char")?;
                Ok((first, second))
            })
            .unwrap();
        assert_eq!(stem_a, "orig_char (1)");
        assert_eq!(stem_b, "orig_char (2)");

        // Restore group backup and verify intact message content.
        let restored_grp = repo.restore_group_chat_backup(&grp_bk).await.unwrap();
        let grp_read = repo
            .read_group_chat_messages(&restored_grp, &[0])
            .await
            .unwrap();
        assert_eq!(grp_read.total_messages, 1);
        assert_eq!(grp_read.messages[0].text, "Restored group hello");

        // delete_chat_backup normalizes `.zst` and returns NotFound when absent.
        repo.delete_chat_backup(&format!("{char_bk}.zst"))
            .await
            .unwrap();
        let err_repeat = repo
            .delete_chat_backup(&char_bk)
            .await
            .expect_err("deleting already-removed backup must return NotFound");
        assert!(matches!(err_repeat, DomainError::NotFound(_)));
    }

    #[tokio::test]
    async fn history_disabled_purges_existing_skips_new_backups_and_resumes_zstd_l3_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(Arc::clone(&lib), ChatBackupSettings::default());

        let cjk_payload = concat!(
            r#"{"user_name":"用户","character_name":"爱丽丝","chat_metadata":{"integrity":"zh-l3-1"}}"#,
            "\n",
            r#"{"name":"用户","is_user":true,"mes":"你好，请确认聊天备份的 Zstd 压缩能够完整保留中文、标点符号与表情 😊。","send_date":"2026-01-01"}"#,
            "\n",
            r#"{"name":"爱丽丝","is_user":false,"mes":"收到！这是重复段落用于验证压缩率：备份内容应当无损往返，备份内容应当无损往返，备份内容应当无损往返。","send_date":"2026-01-02"}"#,
            "\n"
        );
        let char_target = ChatTarget::Character {
            character_id: "Alice".to_string(),
            file_name: "zh_session".to_string(),
        };
        let group_target = ChatTarget::Group {
            chat_id: "zh_group".to_string(),
        };
        seed_chat(&repo, char_target, cjk_payload).await;
        seed_chat(&repo, group_target, cjk_payload).await;

        let disabled_policies = [
            ChatBackupSettings {
                max_files_per_prefix: 0,
                ..ChatBackupSettings::default()
            },
            ChatBackupSettings {
                max_total_files: 0,
                ..ChatBackupSettings::default()
            },
            ChatBackupSettings {
                max_total_bytes: 0,
                ..ChatBackupSettings::default()
            },
        ];

        for disabled_policy in disabled_policies {
            // Seed backups under enabled default quotas first.
            repo.apply_chat_backup_settings(ChatBackupSettings::default())
                .await
                .unwrap();
            repo.backup_chat("Alice", "zh_session").await.unwrap();
            repo.backup_group_chat_automatic("zh_group").await.unwrap();
            assert_eq!(repo.list_chat_backup_catalog().await.unwrap().len(), 2);

            // Setting any quota to 0 purges all existing chat_backups rows immediately.
            repo.apply_chat_backup_settings(disabled_policy)
                .await
                .unwrap();
            assert!(repo.list_chat_backup_catalog().await.unwrap().is_empty());

            // While history_disabled() is true, neither automatic nor manual backups create rows.
            repo.backup_chat_automatic("Alice", "zh_session")
                .await
                .unwrap();
            repo.backup_chat("Alice", "zh_session").await.unwrap();
            repo.backup_group_chat_automatic("zh_group").await.unwrap();
            assert!(repo.list_chat_backup_catalog().await.unwrap().is_empty());
        }

        // Re-enabling positive quotas resumes Zstd level 3 backups and round-trips UTF-8/Chinese JSONL losslessly.
        repo.apply_chat_backup_settings(ChatBackupSettings::default())
            .await
            .unwrap();
        repo.backup_chat("Alice", "zh_session").await.unwrap();

        let catalog = repo.list_chat_backup_catalog().await.unwrap();
        assert_eq!(catalog.len(), 1);
        let backup_name = &catalog[0].file_name;

        let (format, byte_size, compressed_size): (String, i64, i64) = lib
            .with_read(|conn| {
                conn.query_row(
                    "SELECT format, byte_size, compressed_size FROM chat_backups WHERE file_name = ?1",
                    [backup_name],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(|e| map_sqlite_error("inspect resumed backup row", e))
            })
            .unwrap();
        assert_eq!(format, "zstd");
        assert_eq!(byte_size as usize, cjk_payload.len());
        assert!(
            compressed_size < byte_size,
            "expected zstd level {CHAT_BACKUP_ZSTD_LEVEL} to shrink payload ({compressed_size} < {byte_size})"
        );

        let decoded = repo.read_decoded_backup_bytes(backup_name).await.unwrap();
        assert_eq!(decoded, cjk_payload.as_bytes());
    }

    #[tokio::test]
    async fn decode_backup_rejects_oversized_zstd_stream_and_byte_size_mismatch() {
        // 1. Highly compressible 64 KiB payload compressed with Zstd must be rejected under a
        //    1024-byte budget without unbounded decompression (even if byte_size lies or is 0).
        let raw_big = vec![b'A'; 65_536];
        let compressed_bomb =
            zstd::stream::encode_all(&raw_big[..], CHAT_BACKUP_ZSTD_LEVEL).unwrap();
        assert!(
            compressed_bomb.len() < 512,
            "expected zstd bomb to compress below 512 bytes"
        );
        for claimed_size in [0, 512, raw_big.len() as i64] {
            let err = decode_backup_bytes_with_limit(
                "bomb.jsonl",
                "zstd",
                claimed_size,
                compressed_bomb.clone(),
                1024,
            )
            .expect_err("oversized zstd stream must be rejected");
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "got unexpected error: {err:?}"
            );
        }

        // 2. Oversized plaintext backup must also be rejected under the cap.
        let plain_err = decode_backup_bytes_with_limit(
            "big_plain.jsonl",
            "plain",
            2048,
            vec![b'B'; 2048],
            1024,
        )
        .expect_err("oversized plain backup must be rejected");
        assert!(matches!(plain_err, DomainError::InvalidData(_)));

        // 3. Valid Zstd stream whose stored byte_size disagrees with decoded length is rejected.
        let raw_small = b"{\"chat_metadata\":{}}\n{\"name\":\"Alice\",\"mes\":\"ok\"}\n";
        let compressed_small =
            zstd::stream::encode_all(&raw_small[..], CHAT_BACKUP_ZSTD_LEVEL).unwrap();
        assert_eq!(
            decode_backup_bytes_with_limit(
                "ok.jsonl",
                "zstd",
                raw_small.len() as i64,
                compressed_small.clone(),
                1024,
            )
            .unwrap(),
            raw_small
        );
        let mismatch_err = decode_backup_bytes_with_limit(
            "tampered.jsonl",
            "zstd",
            (raw_small.len() as i64) + 10,
            compressed_small.clone(),
            1024,
        )
        .expect_err("mismatched byte_size must be rejected");
        assert!(matches!(mismatch_err, DomainError::InvalidData(_)));

        // 4. End-to-end check through SqliteChatRepository::read_decoded_backup_bytes.
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(Arc::clone(&lib), ChatBackupSettings::default());
        lib.with_tx(|tx| {
            tx.execute(
                "INSERT INTO chat_backups (
                    file_name, backup_kind, prefix, source_name, content_sig, format,
                    byte_size, compressed_size, message_count, last_message_preview,
                    last_message_date, created_at_ms, payload
                 ) VALUES (
                    'tampered_zstd.jsonl', 'character', 'chat_Bad', 'Bad/c1', 'sig-t', 'zstd',
                    999, ?1, 1, 'ok', '', 4000, ?2
                 )",
                params![compressed_small.len() as i64, compressed_small.as_slice()],
            )
            .map_err(|e| map_sqlite_error("seed tampered zstd backup", e))?;
            Ok(())
        })
        .unwrap();

        let repo_err = repo
            .read_decoded_backup_bytes("tampered_zstd.jsonl")
            .await
            .expect_err("tampered byte_size row must fail via repository");
        assert!(matches!(repo_err, DomainError::InvalidData(_)));
    }

    #[tokio::test]
    async fn create_backup_rejects_raw_payload_exceeding_size_budget_before_writing() {
        // 1. Direct helper boundary verification (no 256 MiB allocation).
        assert!(validate_backup_raw_size_with_limit("Alice/s1", 64, 64).is_ok());
        let err = validate_backup_raw_size_with_limit("Alice/s1", 65, 64)
            .expect_err("raw size above budget must fail");
        assert!(matches!(err, DomainError::InvalidData(_)));

        // 2. End-to-end backup creation rejects oversized chat without writing to SQLite.
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(Arc::clone(&lib), ChatBackupSettings::default());

        let payload = concat!(
            r#"{"user_name":"You","character_name":"Alice","chat_metadata":{"integrity":"sz-1"}}"#,
            "\n",
            r#"{"name":"Alice","is_user":false,"mes":"Payload comfortably exceeding sixty-four bytes budget","send_date":"2026-01-01"}"#,
            "\n"
        );
        assert!(payload.len() > 64);
        seed_chat(
            &repo,
            ChatTarget::Character {
                character_id: "Alice".to_string(),
                file_name: "oversized_chat".to_string(),
            },
            payload,
        )
        .await;

        let create_err = repo
            .create_chat_backup_internal_with_limit(
                "character",
                "Alice".to_string(),
                "oversized_chat".to_string(),
                false,
                64,
            )
            .await
            .expect_err("oversized backup must be rejected before insert");
        assert!(matches!(create_err, DomainError::InvalidData(_)));
        assert!(
            repo.list_chat_backup_catalog().await.unwrap().is_empty(),
            "oversized backup must never be written to chat_backups"
        );

        // Within budget succeeds and round-trips cleanly.
        repo.create_chat_backup_internal_with_limit(
            "character",
            "Alice".to_string(),
            "oversized_chat".to_string(),
            false,
            payload.len(),
        )
        .await
        .expect("backup within raw size budget must succeed");
        assert_eq!(repo.list_chat_backup_catalog().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reconcile_chat_backups_zero_limit_deletes_all_and_reclaims_space() {
        let temp = tempfile::tempdir().unwrap();
        let lib = SqliteLibrary::open(temp.path()).unwrap();
        let repo = make_repo(Arc::clone(&lib), ChatBackupSettings::default());

        let payload = vec![0x42u8; 64 * 1024];
        lib.with_tx(|tx| {
            for idx in 0..16_i64 {
                tx.execute(
                    "INSERT INTO chat_backups (
                        file_name, backup_kind, prefix, source_name, content_sig, format,
                        byte_size, compressed_size, message_count, last_message_preview,
                        last_message_date, created_at_ms, payload
                     ) VALUES (?1, 'character', 'chat_Reclaim', 'Reclaim/c1', ?1, 'plain', ?2, ?2, 1, 'hi', '', ?3, ?4)",
                    params![
                        format!("reclaim_{idx}.jsonl"),
                        payload.len() as i64,
                        idx,
                        payload.as_slice(),
                    ],
                )
                .map_err(|e| map_sqlite_error("seed reclaim backup", e))?;
            }
            Ok(())
        })
        .unwrap();
        lib.checkpoint_truncate(false).unwrap();
        let size_before = std::fs::metadata(lib.db_path()).unwrap().len();

        // Setting max_total_files = 0 purges all backups and returns cleanly.
        repo.set_chat_backup_settings(ChatBackupSettings {
            max_total_files: 0,
            ..ChatBackupSettings::default()
        })
        .await
        .unwrap();
        repo.reconcile_chat_backups().await.unwrap();
        assert!(repo.list_chat_backup_catalog().await.unwrap().is_empty());

        // Reclaiming the freed backup pages shrinks the physical DB file.
        assert!(
            lib.compact_if_reclaimable(64 * 1024, 15, 0)
                .await
                .expect("compact freed backup pages")
        );
        let size_after = std::fs::metadata(lib.db_path()).unwrap().len();
        assert!(
            size_after < size_before / 2,
            "expected compacted DB to shrink ({size_after} < {} / 2)",
            size_before
        );
    }
}
