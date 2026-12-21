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

impl SqliteChatRepository {
    pub(super) async fn create_chat_backup_internal(
        &self,
        kind: &'static str,
        owner_key: String,
        stem: String,
        automatic: bool,
    ) -> Result<(), DomainError> {
        let policy = *self.backup_policy.read().await;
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
                let compressed = zstd::stream::encode_all(&bytes[..], 1).map_err(|e| {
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

                prune_backups_in_tx(tx, &policy)?;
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
                let row: Option<(String, Vec<u8>)> = conn
                    .query_row(
                        "SELECT format, payload FROM chat_backups WHERE file_name = ?1",
                        [&logical],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read chat backup payload", e))?;
                let Some((format, payload)) = row else {
                    return Err(DomainError::NotFound(format!(
                        "Chat backup not found: {logical}"
                    )));
                };
                if format == "zstd" {
                    let mut dec = zstd::stream::read::Decoder::new(&payload[..]).map_err(|e| {
                        DomainError::InvalidData(format!("Decode zstd backup {logical}: {e}"))
                    })?;
                    let mut out = Vec::new();
                    dec.read_to_end(&mut out).map_err(|e| {
                        DomainError::InvalidData(format!("Decompress zstd backup {logical}: {e}"))
                    })?;
                    Ok(out)
                } else {
                    Ok(payload)
                }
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
            .await
    }
}

fn prune_backups_in_tx(
    tx: &Transaction<'_>,
    policy: &ChatBackupSettings,
) -> Result<(), DomainError> {
    if policy.max_files_per_prefix > 0 {
        let limit = policy.max_files_per_prefix;
        tx.execute(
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
        tx.execute(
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
            tx.execute("DELETE FROM chat_backups WHERE file_name = ?1", [name])
                .map_err(|e| map_sqlite_error("Evict backup exceeding byte quota", e))?;
        }
    }
    Ok(())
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
        self.library
            .tx_async(move |tx| prune_backups_in_tx(tx, &policy))
            .await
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
