use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64, write::EncoderWriter};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::fs;

use crate::png_card_metadata::read_text_chunks_from_png;
use crate::repositories::world_info_doc::replacement_world_info_document;
use crate::sqlite_migration::{upsert_world_info_in_tx, upsert_world_info_with_revision_in_tx};
use tt_adapter_storage_core::commit_stage::{CommitSessions, PageGeneration};
use tt_adapter_storage_core::png_metadata::{replace_text_chunks, write_text_chunk};
use tt_adapter_storage_core::repositories::list_sorted_world_names;
use tt_adapter_storage_core::sillytavern_sorting::compare_sillytavern_name;
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::sqlite::world_info_sql::{
    WORLD_ENTRY_SELECT_COLUMNS, decode_world_entry_row, delete_entries_with_revision_in_tx,
    get_entries_by_keys_conn, list_entry_headers_for_books_conn, list_world_books_meta_conn,
    read_world_book_meta, read_world_entries_for_book, read_world_entry_by_uid,
    rebuild_book_world_edges_in_tx, reconstruct_world_book_json_from_conn,
    reconstruct_world_book_json_with_revision_from_conn, replace_book_entries_with_revision_in_tx,
    upsert_raw_entries_with_revision_in_tx, upsert_single_entries_with_revision_in_tx,
};
use tt_adapter_storage_core::sqlite::{
    SqliteLibrary, WORLD_BOOKS_REVISION_WATERMARK_KEY, map_sqlite_error, now_epoch_ms, query_vec,
    raise_revision_watermark_in_tx,
};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::codec::extract_extensions_raw;
use tt_domain::models::world_info::{
    WORLD_INFO_EXTENSION, WorldBookMeta, WorldEntry, WorldEntryL1Source,
    sanitize_world_info_file_name, sanitize_world_info_import_name,
};
use tt_domain::text_search::normalize_search_query;
use tt_ports::repositories::world_info_repository::{
    RawWorldEntryInput, WorldBookReplaceMode, WorldEdge, WorldEntryFtsHit, WorldEntryHeader,
    WorldInfoRepository,
};

/// Minimal valid 1x1 transparent PNG used when exporting standalone worldbooks as PNG
/// without a custom cover image.
const MINIMAL_1X1_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
    0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, // IHDR length + type
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
    0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, // RGBA + CRC
    0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, // IDAT length + type
    0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, // zlib 1x1 transparent
    0x0D, 0x0A, 0x2D, 0xB4, // IDAT CRC
    0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, // IEND
    0xAE, 0x42, 0x60, 0x82, // IEND CRC
];

pub struct SqliteWorldInfoRepository {
    library: Arc<SqliteLibrary>,
    commit_sessions: CommitSessions<Option<i64>>,
}

impl SqliteWorldInfoRepository {
    pub fn new(
        library: Arc<SqliteLibrary>,
        page: Arc<PageGeneration>,
        max_frame_bytes: u64,
    ) -> Self {
        let staging_dir = library.data_root().join("_tauritavern/.staging/world-info");
        Self {
            library,
            commit_sessions: CommitSessions::with_memory_buffer(
                staging_dir,
                page,
                max_frame_bytes,
                usize::try_from(max_frame_bytes).unwrap_or(4 * 1024 * 1024),
            ),
        }
    }

    pub async fn cleanup_orphaned_commit_staging(&self) {
        self.commit_sessions.cleanup_orphans().await;
    }

    /// Inserts a bundled default worldbook into SQLite `world_books`/`world_entries`
    /// only if no book with the same normalized name already exists.
    pub async fn seed_world_if_absent_in_library(
        library: &Arc<SqliteLibrary>,
        name: &str,
        raw_bytes: &[u8],
    ) -> Result<bool, DomainError> {
        let normalized_name = Self::normalize_world_db_name(name)?;
        let raw_bytes = raw_bytes.to_vec();
        let now = now_epoch_ms();
        library
            .tx_async(move |tx| {
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM world_books WHERE name = ?1)",
                        params![&normalized_name],
                        |row| row.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Check existing default worldbook", e))?;
                if exists {
                    return Ok(false);
                }
                upsert_world_info_in_tx(tx, &normalized_name, &raw_bytes, now)?;
                Ok(true)
            })
            .await
    }

    fn normalize_world_db_name(name: &str) -> Result<String, DomainError> {
        let file_name = sanitize_world_info_file_name(name);
        if file_name.is_empty()
            || Path::new(&file_name)
                .extension()
                .and_then(OsStr::to_str)
                .is_none_or(|ext| !ext.eq_ignore_ascii_case(WORLD_INFO_EXTENSION))
        {
            return Err(DomainError::InvalidData(
                "World file must have a name".to_string(),
            ));
        }
        let stem = file_name
            .strip_suffix(".json")
            .or_else(|| file_name.strip_suffix(".JSON"))
            .unwrap_or(&file_name);
        Ok(stem.to_owned())
    }

    fn normalize_import_world_name(original_filename: &str) -> Result<String, DomainError> {
        let world_name = sanitize_world_info_import_name(original_filename);
        if world_name.is_empty() {
            return Err(DomainError::InvalidData(
                "World file must have a name".to_string(),
            ));
        }
        Ok(world_name)
    }

    fn parse_world_info_png(image_data: &[u8]) -> Result<Vec<u8>, DomainError> {
        let text_chunks = read_text_chunks_from_png(image_data)?;
        for chunk in text_chunks.iter().rev() {
            if !chunk.keyword.eq_ignore_ascii_case("naidata") {
                continue;
            }
            let decoded = BASE64.decode(chunk.text.trim()).map_err(|e| {
                DomainError::InvalidData(format!("Failed to decode world info PNG data: {}", e))
            })?;
            return Ok(decoded);
        }
        Err(DomainError::InvalidData(
            "PNG Image contains no world info data".to_string(),
        ))
    }

    async fn read_import_payload(
        file_path: &Path,
        original_filename: &str,
        converted_data: Option<&str>,
    ) -> Result<Vec<u8>, DomainError> {
        if let Some(converted) = converted_data {
            return Ok(converted.as_bytes().to_vec());
        }
        let is_png = Path::new(original_filename)
            .extension()
            .and_then(OsStr::to_str)
            .map(|ext| ext.eq_ignore_ascii_case("png"))
            .or_else(|| {
                file_path
                    .extension()
                    .and_then(OsStr::to_str)
                    .map(|ext| ext.eq_ignore_ascii_case("png"))
            })
            .unwrap_or(false);

        let bytes = fs::read(file_path).await.map_err(|e| {
            DomainError::InternalError(format!(
                "Failed to read world info import file {}: {}",
                file_path.display(),
                e
            ))
        })?;

        if is_png {
            Self::parse_world_info_png(&bytes)
        } else {
            Ok(bytes)
        }
    }
}

#[async_trait]
impl WorldInfoRepository for SqliteWorldInfoRepository {
    async fn read_world_info_json(&self, name: &str) -> Result<Option<Vec<u8>>, DomainError> {
        if name.is_empty() {
            return Ok(None);
        }
        let db_name = Self::normalize_world_db_name(name)?;
        self.library
            .read_async(move |conn| reconstruct_world_book_json_from_conn(conn, &db_name))
            .await
    }

    async fn read_world_info_json_with_revision(
        &self,
        name: &str,
    ) -> Result<Option<(Vec<u8>, i64)>, DomainError> {
        if name.is_empty() {
            return Ok(None);
        }
        let db_name = Self::normalize_world_db_name(name)?;
        self.library
            .read_async(move |conn| {
                reconstruct_world_book_json_with_revision_from_conn(conn, &db_name)
            })
            .await
    }

    async fn write_world_info_json(&self, name: &str, json: Vec<u8>) -> Result<(), DomainError> {
        self.write_world_info_json_with_revision(name, json, None)
            .await
            .map(|_| ())
    }

    async fn write_world_info_json_with_revision(
        &self,
        name: &str,
        json: Vec<u8>,
        expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
        let db_name = Self::normalize_world_db_name(name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let (_, revision) = upsert_world_info_with_revision_in_tx(
                    tx,
                    &db_name,
                    &json,
                    now,
                    expected_revision,
                )?;
                Ok(revision)
            })
            .await
    }

    async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
        self.begin_commit_with_expected_revision(None).await
    }

    async fn begin_commit_with_expected_revision(
        &self,
        expected_revision: Option<i64>,
    ) -> Result<CommitBegin, DomainError> {
        self.commit_sessions.begin(expected_revision).await
    }

    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.commit_sessions
            .append(session_id, offset, bytes, |_| {})
            .await
    }

    async fn finish_commit(&self, session_id: &str, expected_size: u64) -> Result<(), DomainError> {
        self.finish_commit_with_revision(session_id, expected_size)
            .await
            .map(|_| ())
    }

    async fn finish_commit_with_revision(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<i64, DomainError> {
        let library = Arc::clone(&self.library);
        self.commit_sessions
            .finish(session_id, expected_size, |session| async move {
                let expected_revision = session.metadata;
                let stage = session.stage;
                let now = now_epoch_ms();
                let bytes = stage
                    .take_bytes_async(|error| {
                        DomainError::InternalError(format!(
                            "World info commit task failed: {error}"
                        ))
                    })
                    .await?;

                library
                    .tx_async(move |tx| {
                        let (name, doc_bytes) = replacement_world_info_document(&bytes)?;
                        let db_name = Self::normalize_world_db_name(&name)?;
                        let (_, revision) = upsert_world_info_with_revision_in_tx(
                            tx,
                            &db_name,
                            doc_bytes,
                            now,
                            expected_revision,
                        )?;
                        Ok(revision)
                    })
                    .await
            })
            .await
    }

    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.commit_sessions.abort(session_id).await
    }

    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
        self.delete_world_info_with_revision(name, None).await
    }

    async fn delete_world_info_with_revision(
        &self,
        name: &str,
        expected_revision: Option<i64>,
    ) -> Result<(), DomainError> {
        let db_name = Self::normalize_world_db_name(name)?;
        let file_name = format!("{db_name}.json");
        let deleted = self
            .library
            .tx_async(move |tx| {
                let existing_revision: Option<i64> = tx
                    .query_row(
                        "SELECT revision FROM world_books WHERE name = ?1",
                        [&db_name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| {
                        map_sqlite_error("Read existing world_book revision for delete", e)
                    })?;

                if let Some(expected) = expected_revision {
                    let current_revision = existing_revision.unwrap_or(0);
                    if expected != current_revision {
                        return Err(DomainError::Conflict(format!(
                            "World book `{db_name}` revision conflict: expected revision {expected}, current revision {current_revision}"
                        )));
                    }
                }

                let Some(existing_revision) = existing_revision else {
                    return Err(DomainError::NotFound(format!(
                        "World info file {file_name} doesn't exist"
                    )));
                };

                raise_revision_watermark_in_tx(
                    tx,
                    WORLD_BOOKS_REVISION_WATERMARK_KEY,
                    existing_revision,
                )?;

                tx.execute(
                    "DELETE FROM world_edges WHERE source_book = ?1 OR target_book = ?1",
                    [&db_name],
                )
                .map_err(|e| map_sqlite_error("Delete world_edges for world_book", e))?;
                let affected = tx
                    .execute("DELETE FROM world_books WHERE name = ?1", [&db_name])
                    .map_err(|e| map_sqlite_error("Delete world_book", e))?;
                if affected == 0 {
                    return Err(DomainError::NotFound(format!(
                        "World info file {file_name} doesn't exist"
                    )));
                }
                Ok(affected)
            })
            .await?;

        if deleted > 0
            && let Err(error) = self
                .library
                .compact_if_reclaimable(16 * 1024 * 1024, 15, 64 * 1024 * 1024)
                .await
        {
            tracing::warn!(
                book = name,
                "Best-effort SQLite compaction after world book deletion failed: {error}"
            );
        }
        Ok(())
    }

    async fn import_world_info(
        &self,
        file_path: &Path,
        original_filename: &str,
        converted_data: Option<&str>,
    ) -> Result<String, DomainError> {
        let world_name = Self::normalize_import_world_name(original_filename)?;
        let data = Self::read_import_payload(file_path, original_filename, converted_data).await?;
        self.write_world_info_json(&world_name, data).await?;
        Ok(world_name)
    }

    async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
        self.library
            .read_async(|conn| {
                list_sorted_world_names(
                    conn,
                    [
                        "Prepare list world_names",
                        "Query list world_names",
                        "Read list world_names row",
                    ],
                )
            })
            .await
    }

    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut rows: Vec<(String, WorldInfoListItem)> = query_vec(
                    conn,
                    "SELECT name, display_name, book_meta_raw, revision FROM world_books",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                        ))
                    },
                    [
                        "Prepare list world_info",
                        "Query list world_info",
                        "Read list world_info row",
                    ],
                )?
                .into_iter()
                .map(|(file_id, display_name, book_meta_raw, revision)| {
                    let name = if display_name.is_empty() {
                        file_id.clone()
                    } else {
                        display_name
                    };
                    let extensions_raw = extract_extensions_raw(&book_meta_raw);
                    let extensions = RawValue::from_string(extensions_raw).unwrap_or_else(|_| {
                        RawValue::from_string("{}".to_owned()).expect("`{}` is JSON")
                    });
                    let sort_key = format!("{file_id}.json");
                    (
                        sort_key,
                        WorldInfoListItem {
                            file_id,
                            name,
                            extensions,
                            revision: Some(revision),
                        },
                    )
                })
                .collect();

                rows.sort_by(|(left_key, _), (right_key, _)| {
                    compare_sillytavern_name(left_key, right_key)
                });
                Ok(rows.into_iter().map(|(_, item)| item).collect())
            })
            .await
    }

    async fn get_world_book_meta(&self, name: &str) -> Result<Option<WorldBookMeta>, DomainError> {
        if name.is_empty() {
            return Ok(None);
        }
        let db_name = Self::normalize_world_db_name(name)?;
        self.library
            .read_async(move |conn| read_world_book_meta(conn, &db_name))
            .await
    }

    async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut books = list_world_books_meta_conn(conn)?;
                books.sort_by(|a, b| {
                    compare_sillytavern_name(
                        &format!("{}.json", a.name),
                        &format!("{}.json", b.name),
                    )
                });
                Ok(books)
            })
            .await
    }

    async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
        if book_name.is_empty() {
            return Ok(Vec::new());
        }
        let db_name = Self::normalize_world_db_name(book_name)?;
        self.library
            .read_async(move |conn| read_world_entries_for_book(conn, &db_name))
            .await
    }

    async fn list_entries_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let normalized: Vec<String> = book_names
            .iter()
            .filter(|n| !n.is_empty())
            .map(|n| Self::normalize_world_db_name(n))
            .collect::<Result<_, _>>()?;
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        self.library
            .read_async(move |conn| {
                let mut all = Vec::new();
                for name in &normalized {
                    all.extend(read_world_entries_for_book(conn, name)?);
                }
                Ok(all)
            })
            .await
    }

    async fn list_entry_headers_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntryHeader>, DomainError> {
        if book_names.is_empty() {
            return Ok(Vec::new());
        }
        let normalized: Vec<String> = book_names
            .iter()
            .filter(|n| !n.is_empty())
            .map(|n| Self::normalize_world_db_name(n))
            .collect::<Result<_, _>>()?;
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        self.library
            .read_async(move |conn| list_entry_headers_for_books_conn(conn, &normalized))
            .await
    }

    async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, DomainError> {
        if book_name.is_empty() {
            return Ok(None);
        }
        let db_name = Self::normalize_world_db_name(book_name)?;
        self.library
            .read_async(move |conn| read_world_entry_by_uid(conn, &db_name, uid))
            .await
    }

    async fn get_entries_by_keys(
        &self,
        keys: &[(String, i64)],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let normalized: Vec<(String, i64)> = keys
            .iter()
            .filter(|(book, _)| !book.is_empty())
            .map(|(book, uid)| Ok((Self::normalize_world_db_name(book)?, *uid)))
            .collect::<Result<_, DomainError>>()?;
        if normalized.is_empty() {
            return Ok(Vec::new());
        }
        self.library
            .read_async(move |conn| get_entries_by_keys_conn(conn, &normalized))
            .await
    }

    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError> {
        self.upsert_entry_with_revision(book_name, entry, None)
            .await
            .map(|(saved, _)| saved)
    }

    async fn upsert_entry_with_revision(
        &self,
        book_name: &str,
        entry: WorldEntry,
        expected_revision: Option<i64>,
    ) -> Result<(WorldEntry, i64), DomainError> {
        let (mut results, revision) = self
            .upsert_entries_batch_with_revision(book_name, vec![entry], expected_revision)
            .await?;
        let saved = results.pop().ok_or_else(|| {
            DomainError::InternalError("Upsert entry returned empty result".to_string())
        })?;
        Ok((saved, revision))
    }

    async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.upsert_entries_batch_with_revision(book_name, entries, None)
            .await
            .map(|(saved, _)| saved)
    }

    async fn upsert_entries_batch_with_revision(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        expected_revision: Option<i64>,
    ) -> Result<(Vec<WorldEntry>, i64), DomainError> {
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                upsert_single_entries_with_revision_in_tx(
                    tx,
                    &db_name,
                    entries,
                    now,
                    expected_revision,
                )
            })
            .await
    }

    async fn upsert_raw_entries_with_revision(
        &self,
        book_name: &str,
        entries: Vec<RawWorldEntryInput>,
        original_data_entries: Option<BTreeMap<String, Value>>,
        expected_revision: Option<i64>,
    ) -> Result<(Vec<WorldEntry>, i64), DomainError> {
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                upsert_raw_entries_with_revision_in_tx(
                    tx,
                    &db_name,
                    entries,
                    original_data_entries,
                    now,
                    expected_revision,
                )
            })
            .await
    }

    async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.replace_book_entries_with_revision(book_name, entries, mode, None)
            .await
            .map(|(saved, _)| saved)
    }

    async fn replace_book_entries_with_revision(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: WorldBookReplaceMode,
        expected_revision: Option<i64>,
    ) -> Result<(Vec<WorldEntry>, i64), DomainError> {
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                replace_book_entries_with_revision_in_tx(
                    tx,
                    &db_name,
                    entries,
                    mode,
                    now,
                    expected_revision,
                )
            })
            .await
    }

    async fn delete_entries(&self, book_name: &str, uids: &[i64]) -> Result<usize, DomainError> {
        self.delete_entries_with_revision(book_name, uids, None)
            .await
            .map(|(removed, _)| removed)
    }

    async fn delete_entries_with_revision(
        &self,
        book_name: &str,
        uids: &[i64],
        expected_revision: Option<i64>,
    ) -> Result<(usize, i64), DomainError> {
        self.delete_entries_with_options(book_name, uids, expected_revision, false)
            .await
    }

    async fn delete_entries_with_options(
        &self,
        book_name: &str,
        uids: &[i64],
        expected_revision: Option<i64>,
        sync_original_data: bool,
    ) -> Result<(usize, i64), DomainError> {
        if uids.is_empty() && expected_revision.is_none() && book_name.is_empty() {
            return Ok((0, 0));
        }
        let db_name = Self::normalize_world_db_name(book_name)?;
        let uids_owned = uids.to_vec();
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                delete_entries_with_revision_in_tx(
                    tx,
                    &db_name,
                    &uids_owned,
                    now,
                    expected_revision,
                    sync_original_data,
                )
            })
            .await
    }

    async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        l1_source: WorldEntryL1Source,
        l1_content_sha256: String,
    ) -> Result<WorldEntry, DomainError> {
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let updated = tx
                    .execute(
                        "UPDATE world_entries
                         SET l1_card = ?1, l1_source = ?2, l1_content_sha256 = ?3, updated_at_ms = ?4
                         WHERE book_name = ?5 AND uid = ?6",
                        params![l1_card, l1_source.as_str(), l1_content_sha256, now, &db_name, uid],
                    )
                    .map_err(|e| map_sqlite_error("Update world_entry L1 summary", e))?;
                if updated == 0 {
                    return Err(DomainError::NotFound(format!(
                        "World entry {db_name}#{uid} not found"
                    )));
                }
                read_world_entry_by_uid(tx, &db_name, uid)?.ok_or_else(|| {
                    DomainError::NotFound(format!("World entry {db_name}#{uid} not found"))
                })
            })
            .await
    }

    async fn search_entries_fts(
        &self,
        query: &str,
        book_names: Option<&[String]>,
        include_disabled: bool,
        limit: usize,
    ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let normalized = normalize_search_query(query);
        let fragments: Vec<String> = normalized
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect();
        if fragments.is_empty() {
            return Ok(Vec::new());
        }
        let book_filter: Option<std::collections::HashSet<String>> = match book_names {
            Some(names) => {
                let mut set = std::collections::HashSet::with_capacity(names.len());
                for name in names {
                    if !name.is_empty() {
                        set.insert(Self::normalize_world_db_name(name)?);
                    }
                }
                Some(set)
            }
            None => None,
        };

        self.library
            .read_async(move |conn| {
                let mut score_by_rowid = std::collections::HashMap::<i64, f32>::new();
                let mut matched_ids: Option<std::collections::HashSet<i64>> = None;

                for frag in &fragments {
                    let mut frag_hits = std::collections::HashMap::<i64, f32>::new();
                    if frag.chars().count() >= 3 {
                        let fts_expr = format!("\"{}\"", frag.replace('"', "\"\""));
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT e.id, bm25(world_entries_fts, 2.0, 2.5, 1.5, 1.0)
                                 FROM world_entries_fts
                                 JOIN world_entries e ON e.id = world_entries_fts.rowid
                                 WHERE world_entries_fts MATCH ?1
                                   AND (?2 = 1 OR e.disabled = 0)",
                            )
                            .map_err(|e| map_sqlite_error("Prepare world_entries_fts search", e))?;
                        let rows = stmt
                            .query_map(params![fts_expr, i64::from(include_disabled)], |r| {
                                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                            })
                            .map_err(|e| map_sqlite_error("Query world_entries_fts search", e))?;
                        for row in rows {
                            let (id, bm25_rank) =
                                row.map_err(|e| map_sqlite_error("Read world_entries_fts row", e))?;
                            // BM25 returns more negative for better matches; invert to positive score.
                            let score = 1.0 / (1.0 + bm25_rank.abs() as f32);
                            frag_hits.insert(id, score);
                        }
                    } else {
                        // 1-2 character short query (below FTS5 trigram minimum): INSTR fallback.
                        let lower = frag.to_lowercase();
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT id FROM world_entries
                                 WHERE (?2 = 1 OR disabled = 0)
                                   AND (INSTR(LOWER(comment), ?1) > 0
                                     OR INSTR(LOWER(keys_text), ?1) > 0
                                     OR INSTR(LOWER(l1_card), ?1) > 0
                                     OR INSTR(LOWER(content), ?1) > 0)",
                            )
                            .map_err(|e| {
                                map_sqlite_error("Prepare short-query world_entries INSTR", e)
                            })?;
                        let rows = stmt
                            .query_map(params![lower, i64::from(include_disabled)], |r| {
                                r.get::<_, i64>(0)
                            })
                            .map_err(|e| {
                                map_sqlite_error("Query short-query world_entries INSTR", e)
                            })?;
                        for row in rows {
                            let id = row.map_err(|e| {
                                map_sqlite_error("Read short-query world_entries row", e)
                            })?;
                            frag_hits.insert(id, 1.0);
                        }
                    }

                    let id_set: std::collections::HashSet<i64> =
                        frag_hits.keys().copied().collect();
                    for (id, s) in frag_hits {
                        *score_by_rowid.entry(id).or_insert(0.0) += s;
                    }
                    matched_ids = Some(match matched_ids {
                        None => id_set,
                        Some(existing) => existing.intersection(&id_set).copied().collect(),
                    });
                    if matched_ids.as_ref().is_some_and(|s| s.is_empty()) {
                        return Ok(Vec::new());
                    }
                }

                let mut ranked: Vec<(i64, f32)> = matched_ids
                    .unwrap_or_default()
                    .into_iter()
                    .map(|id| (id, score_by_rowid.get(&id).copied().unwrap_or(0.0)))
                    .collect();
                ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

                let select_sql =
                    format!("SELECT {WORLD_ENTRY_SELECT_COLUMNS} FROM world_entries WHERE id = ?1");
                let mut stmt = conn
                    .prepare_cached(&select_sql)
                    .map_err(|e| map_sqlite_error("Prepare hydrate world_entry FTS hit", e))?;
                let mut results = Vec::new();
                for (rowid, rank) in ranked {
                    if results.len() >= limit {
                        break;
                    }
                    let entry = stmt
                        .query_row([rowid], decode_world_entry_row)
                        .map_err(|e| map_sqlite_error("Hydrate world_entry FTS hit", e))?;
                    if let Some(allowed) = &book_filter
                        && !allowed.contains(&entry.book_name)
                    {
                        continue;
                    }
                    results.push(WorldEntryFtsHit { entry, rank });
                }
                Ok(results)
            })
            .await
    }

    async fn export_world_info_png(
        &self,
        name: &str,
        base_png: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError> {
        let json_bytes = self
            .read_world_info_json(name)
            .await?
            .ok_or_else(|| DomainError::NotFound(format!("World info '{name}' not found")))?;
        let encoded_len = base64::encoded_len(json_bytes.len(), true)
            .ok_or_else(|| DomainError::InvalidData("World info payload is too large".into()))?;
        let container = base_png.unwrap_or(MINIMAL_1X1_PNG);
        let mut png = Vec::with_capacity(container.len().saturating_add(encoded_len + 24));
        replace_text_chunks(
            std::io::Cursor::new(container),
            &["naidata"],
            &mut png,
            |output| {
                write_text_chunk(output, "naidata", encoded_len, |output| {
                    let mut encoder = EncoderWriter::new(output, &BASE64);
                    std::io::Write::write_all(&mut encoder, &json_bytes)?;
                    encoder.finish()?;
                    Ok(())
                })
            },
        )?;
        Ok(png)
    }

    async fn replace_book_edges(
        &self,
        book_name: &str,
        edges: Vec<WorldEdge>,
    ) -> Result<usize, DomainError> {
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                // 1. Replace outgoing edges owned by `db_name`.
                tx.execute("DELETE FROM world_edges WHERE source_book = ?1", [&db_name])
                    .map_err(|e| map_sqlite_error("Clear outgoing world_edges for book", e))?;

                // 2. Clean up any incoming edges targeting removed or disabled entries in `db_name`.
                tx.execute(
                    "DELETE FROM world_edges
                     WHERE target_book = ?1
                       AND NOT EXISTS (
                           SELECT 1 FROM world_entries e
                           WHERE e.book_name = world_edges.target_book
                             AND e.uid = world_edges.target_uid
                             AND e.disabled = 0
                       )",
                    [&db_name],
                )
                .map_err(|e| map_sqlite_error("Prune stale incoming world_edges for book", e))?;

                let existing_books: HashSet<String> = query_vec(
                    tx,
                    "SELECT name FROM world_books",
                    [],
                    |r| r.get::<_, String>(0),
                    [
                        "Prepare list world_books for edges",
                        "Query world_books for edges",
                        "Read world_book name for edges",
                    ],
                )?
                .into_iter()
                .collect();

                if !existing_books.contains(&db_name) || edges.is_empty() {
                    return Ok(0);
                }

                let mut active_uids_cache = HashMap::<String, HashSet<i64>>::new();
                let mut insert_stmt = tx
                    .prepare_cached(
                        "INSERT INTO world_edges
                            (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(source_book, source_uid, target_book, target_uid, edge_kind) DO UPDATE SET
                            weight = MAX(world_edges.weight, excluded.weight),
                            updated_at_ms = excluded.updated_at_ms",
                    )
                    .map_err(|e| map_sqlite_error("Prepare insert world_edge", e))?;

                for edge in edges {
                    if !edge.weight.is_finite() || edge.weight < 0.0 {
                        return Err(DomainError::InvalidData(format!(
                            "World edge weight must be finite and non-negative, got {}",
                            edge.weight
                        )));
                    }

                    let src_book = if edge.source_book.trim().is_empty() {
                        db_name.clone()
                    } else {
                        Self::normalize_world_db_name(&edge.source_book)?
                    };
                    if src_book != db_name {
                        return Err(DomainError::InvalidData(format!(
                            "Edge source_book `{src_book}` does not match target book `{db_name}`"
                        )));
                    }

                    if edge.target_book.trim().is_empty() {
                        continue;
                    }
                    let Ok(target_book) = Self::normalize_world_db_name(&edge.target_book) else {
                        continue;
                    };

                    // Filter out self-loops and edges pointing to non-existent books safely.
                    if src_book == target_book && edge.source_uid == edge.target_uid {
                        continue;
                    }
                    if !existing_books.contains(&target_book) {
                        continue;
                    }

                    if !is_active_entry_uid(tx, &mut active_uids_cache, &src_book, edge.source_uid)?
                    {
                        continue;
                    }
                    if !is_active_entry_uid(
                        tx,
                        &mut active_uids_cache,
                        &target_book,
                        edge.target_uid,
                    )? {
                        continue;
                    }

                    let edge_kind = {
                        let trimmed = edge.edge_kind.trim();
                        if trimmed.is_empty() {
                            "related"
                        } else {
                            trimmed
                        }
                    };

                    insert_stmt
                        .execute(params![
                            src_book,
                            edge.source_uid,
                            target_book,
                            edge.target_uid,
                            edge_kind,
                            f64::from(edge.weight),
                            now,
                        ])
                        .map_err(|e| map_sqlite_error("Insert world_edge", e))?;
                }
                drop(insert_stmt);

                let stored: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_edges WHERE source_book = ?1",
                        [&db_name],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Count stored world_edges", e))?;
                Ok(stored.max(0) as usize)
            })
            .await
    }

    async fn rebuild_book_edges(&self, book_name: &str) -> Result<usize, DomainError> {
        if book_name.is_empty() {
            return Ok(0);
        }
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| rebuild_book_world_edges_in_tx(tx, &db_name, now))
            .await
    }

    async fn list_book_edges(&self, book_name: &str) -> Result<Vec<WorldEdge>, DomainError> {
        if book_name.is_empty() {
            return Ok(Vec::new());
        }
        let db_name = Self::normalize_world_db_name(book_name)?;
        self.library
            .read_async(move |conn| {
                query_vec(
                    conn,
                    "SELECT source_book, source_uid, target_book, target_uid, edge_kind, weight
                     FROM world_edges
                     WHERE source_book = ?1
                     ORDER BY source_uid ASC, target_book ASC, target_uid ASC, edge_kind ASC",
                    [db_name],
                    decode_world_edge_row,
                    [
                        "Prepare list world_edges",
                        "Query list world_edges",
                        "Read world_edge row",
                    ],
                )
            })
            .await
    }

    async fn list_edges_for_entries(
        &self,
        anchors: &[(String, i64)],
        allowed_books: &[String],
        max_hops: usize,
    ) -> Result<Vec<WorldEdge>, DomainError> {
        if anchors.is_empty() || allowed_books.is_empty() || max_hops == 0 {
            return Ok(Vec::new());
        }

        let mut allowed_set = HashSet::with_capacity(allowed_books.len());
        for book in allowed_books {
            if !book.is_empty() {
                allowed_set.insert(Self::normalize_world_db_name(book)?);
            }
        }
        if allowed_set.is_empty() {
            return Ok(Vec::new());
        }

        let mut initial_frontier = Vec::new();
        let mut visited_nodes = HashSet::<(String, i64)>::new();
        for (book, uid) in anchors {
            if book.is_empty() {
                continue;
            }
            let normalized = Self::normalize_world_db_name(book)?;
            if allowed_set.contains(&normalized) && visited_nodes.insert((normalized.clone(), *uid))
            {
                initial_frontier.push((normalized, *uid));
            }
        }
        if initial_frontier.is_empty() {
            return Ok(Vec::new());
        }

        self.library
            .read_async(move |conn| {
                let mut out_stmt = conn
                    .prepare_cached(
                        "SELECT we.source_book, we.source_uid, we.target_book, we.target_uid, we.edge_kind, we.weight
                         FROM world_edges we
                         WHERE we.source_book = ?1 AND we.source_uid = ?2
                           AND EXISTS (
                               SELECT 1 FROM world_entries src
                               WHERE src.book_name = we.source_book
                                 AND src.uid = we.source_uid
                                 AND src.disabled = 0
                           )
                           AND EXISTS (
                               SELECT 1 FROM world_entries dst
                               WHERE dst.book_name = we.target_book
                                 AND dst.uid = we.target_uid
                                 AND dst.disabled = 0
                           )",
                    )
                    .map_err(|e| map_sqlite_error("Prepare outgoing world_edges BFS", e))?;
                let mut in_stmt = conn
                    .prepare_cached(
                        "SELECT we.source_book, we.source_uid, we.target_book, we.target_uid, we.edge_kind, we.weight
                         FROM world_edges we
                         WHERE we.target_book = ?1 AND we.target_uid = ?2
                           AND EXISTS (
                               SELECT 1 FROM world_entries src
                               WHERE src.book_name = we.source_book
                                 AND src.uid = we.source_uid
                                 AND src.disabled = 0
                           )
                           AND EXISTS (
                               SELECT 1 FROM world_entries dst
                               WHERE dst.book_name = we.target_book
                                 AND dst.uid = we.target_uid
                                 AND dst.disabled = 0
                           )",
                    )
                    .map_err(|e| map_sqlite_error("Prepare incoming world_edges BFS", e))?;

                let mut frontier = initial_frontier;
                let mut seen_edges = HashSet::<(String, i64, String, i64, String)>::new();
                let mut collected = Vec::<WorldEdge>::new();

                for _hop in 0..max_hops {
                    if frontier.is_empty() {
                        break;
                    }
                    let mut next_frontier = Vec::new();
                    for (node_book, node_uid) in frontier {
                        let mut incident = Vec::new();

                        let out_rows = out_stmt
                            .query_map(params![&node_book, node_uid], decode_world_edge_row)
                            .map_err(|e| map_sqlite_error("Query outgoing world_edges BFS", e))?;
                        for row in out_rows {
                            incident.push(row.map_err(|e| {
                                map_sqlite_error("Read outgoing world_edge row", e)
                            })?);
                        }

                        let in_rows = in_stmt
                            .query_map(params![&node_book, node_uid], decode_world_edge_row)
                            .map_err(|e| map_sqlite_error("Query incoming world_edges BFS", e))?;
                        for row in in_rows {
                            incident.push(row.map_err(|e| {
                                map_sqlite_error("Read incoming world_edge row", e)
                            })?);
                        }

                        for edge in incident {
                            if !allowed_set.contains(&edge.source_book)
                                || !allowed_set.contains(&edge.target_book)
                            {
                                continue;
                            }
                            let neighbor =
                                if edge.source_book == node_book && edge.source_uid == node_uid {
                                    (edge.target_book.clone(), edge.target_uid)
                                } else {
                                    (edge.source_book.clone(), edge.source_uid)
                                };
                            let edge_key = (
                                edge.source_book.clone(),
                                edge.source_uid,
                                edge.target_book.clone(),
                                edge.target_uid,
                                edge.edge_kind.clone(),
                            );
                            if seen_edges.insert(edge_key) {
                                collected.push(edge);
                            }
                            if visited_nodes.insert(neighbor.clone()) {
                                next_frontier.push(neighbor);
                            }
                        }
                    }
                    frontier = next_frontier;
                }

                collected.sort_by(|a, b| {
                    b.weight
                        .total_cmp(&a.weight)
                        .then_with(|| a.source_book.cmp(&b.source_book))
                        .then_with(|| a.source_uid.cmp(&b.source_uid))
                        .then_with(|| a.target_book.cmp(&b.target_book))
                        .then_with(|| a.target_uid.cmp(&b.target_uid))
                        .then_with(|| a.edge_kind.cmp(&b.edge_kind))
                });
                Ok(collected)
            })
            .await
    }

    async fn delete_book_edges(&self, book_name: &str) -> Result<usize, DomainError> {
        if book_name.is_empty() {
            return Ok(0);
        }
        let db_name = Self::normalize_world_db_name(book_name)?;
        self.library
            .tx_async(move |tx| {
                tx.execute(
                    "DELETE FROM world_edges WHERE source_book = ?1 OR target_book = ?1",
                    [&db_name],
                )
                .map_err(|e| map_sqlite_error("Delete world_edges for book", e))
            })
            .await
    }
}

fn is_active_entry_uid(
    tx: &tt_adapter_storage_core::sqlite::rusqlite::Transaction<'_>,
    cache: &mut HashMap<String, HashSet<i64>>,
    book: &str,
    uid: i64,
) -> Result<bool, DomainError> {
    if !cache.contains_key(book) {
        let uids: HashSet<i64> = query_vec(
            tx,
            "SELECT uid FROM world_entries WHERE book_name = ?1 AND disabled = 0",
            [book],
            |r| r.get::<_, i64>(0),
            [
                "Prepare active world_entry uids",
                "Query active world_entry uids",
                "Read active world_entry uid",
            ],
        )?
        .into_iter()
        .collect();
        cache.insert(book.to_owned(), uids);
    }
    Ok(cache.get(book).is_some_and(|uids| uids.contains(&uid)))
}

fn decode_world_edge_row(
    row: &tt_adapter_storage_core::sqlite::rusqlite::Row<'_>,
) -> tt_adapter_storage_core::sqlite::rusqlite::Result<WorldEdge> {
    Ok(WorldEdge {
        source_book: row.get(0)?,
        source_uid: row.get(1)?,
        target_book: row.get(2)?,
        target_uid: row.get(3)?,
        edge_kind: row.get(4)?,
        weight: row.get::<_, f64>(5)? as f32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(book: &str, uid: i64, disabled: bool) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, 100);
        entry.comment = format!("Entry {uid}");
        entry.content = format!("Lore content for {book}#{uid}");
        entry.disabled = disabled;
        entry
    }

    fn edge(
        source_book: &str,
        source_uid: i64,
        target_book: &str,
        target_uid: i64,
        edge_kind: &str,
        weight: f32,
    ) -> WorldEdge {
        WorldEdge {
            source_book: source_book.to_string(),
            source_uid,
            target_book: target_book.to_string(),
            target_uid,
            edge_kind: edge_kind.to_string(),
            weight,
        }
    }

    #[tokio::test]
    async fn sqlite_world_info_replace_and_multihop_bfs_edges_respect_allowed_books() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        repo.upsert_entries_batch(
            "BookA",
            vec![
                make_entry("BookA", 1, false),
                make_entry("BookA", 2, false),
                make_entry("BookA", 3, false),
                make_entry("BookA", 4, false),
                make_entry("BookA", 9, true), // disabled entry
            ],
        )
        .await
        .expect("seed BookA");
        repo.upsert_entries_batch("BookB", vec![make_entry("BookB", 10, false)])
            .await
            .expect("seed BookB");

        // Replace BookA edges: includes self-loop, missing book, disabled target, and duplicate edge.
        let stored = repo
            .replace_book_edges(
                "BookA",
                vec![
                    edge("BookA", 1, "BookA", 2, "mentions", 0.6),
                    edge("BookA", 1, "BookA", 2, "mentions", 1.0), // duplicate -> keeps MAX weight
                    edge("BookA", 2, "BookA", 3, "mentions", 0.9),
                    edge("BookA", 4, "BookA", 1, "shared_key", 0.7), // incoming to anchor 1
                    edge("BookA", 3, "BookB", 10, "mentions", 0.8),  // cross-book edge
                    edge("BookA", 1, "BookA", 1, "self_loop", 1.0),  // filtered
                    edge("BookA", 1, "NoSuchBook", 99, "mentions", 1.0), // filtered
                    edge("BookA", 1, "BookA", 9, "mentions", 1.0),   // disabled target -> filtered
                ],
            )
            .await
            .expect("replace BookA edges");
        assert_eq!(stored, 4);

        let listed = repo.list_book_edges("BookA").await.expect("list edges");
        assert_eq!(listed.len(), 4);
        assert_eq!(
            listed
                .iter()
                .find(|e| e.source_uid == 1 && e.target_uid == 2)
                .unwrap()
                .weight,
            1.0
        );

        // 1-hop BFS from BookA#1 within ["BookA"]: finds outgoing 1->2 AND incoming 4->1, NOT 2->3.
        let hop1 = repo
            .list_edges_for_entries(&[("BookA".into(), 1)], &["BookA".into()], 1)
            .await
            .expect("1-hop bfs");
        assert_eq!(hop1.len(), 2);
        assert!(hop1.iter().any(|e| e.source_uid == 1 && e.target_uid == 2));
        assert!(hop1.iter().any(|e| e.source_uid == 4 && e.target_uid == 1));

        // 2-hop BFS within ["BookA"]: adds 2->3, still excludes cross-book 3->BookB#10.
        let hop2_a_only = repo
            .list_edges_for_entries(&[("BookA".into(), 1)], &["BookA".into()], 2)
            .await
            .expect("2-hop bfs BookA only");
        assert_eq!(hop2_a_only.len(), 3);
        assert!(
            hop2_a_only
                .iter()
                .any(|e| e.source_uid == 2 && e.target_uid == 3)
        );
        assert!(hop2_a_only.iter().all(|e| e.target_book == "BookA"));

        // 3-hop BFS with ["BookA", "BookB"]: reaches cross-book edge BookA#3 -> BookB#10.
        let hop3_both = repo
            .list_edges_for_entries(&[("BookA".into(), 1)], &["BookA".into(), "BookB".into()], 3)
            .await
            .expect("3-hop bfs both books");
        assert_eq!(hop3_both.len(), 4);
        assert!(hop3_both.iter().any(|e| e.source_book == "BookA"
            && e.source_uid == 3
            && e.target_book == "BookB"
            && e.target_uid == 10));
    }

    #[tokio::test]
    async fn sqlite_world_info_cascades_edges_atomically_on_delete_replace_and_disable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        let mut a1 = make_entry("Alpha", 1, false);
        a1.keys = vec!["citadel".to_string()];
        a1.content = "Connects to sunstone.".to_string();
        let mut a2 = make_entry("Alpha", 2, false);
        a2.keys = vec!["citadel".to_string()];
        a2.content = "Temporary bridge.".to_string();
        let mut a3 = make_entry("Alpha", 3, false);
        a3.keys = vec!["sunstone".to_string()];
        a3.content = "Ancient relic.".to_string();

        repo.upsert_entries_batch("Alpha", vec![a1, a2, a3.clone()])
            .await
            .expect("seed Alpha");
        repo.upsert_entries_batch(
            "Beta",
            vec![make_entry("Beta", 10, false), make_entry("Beta", 20, false)],
        )
        .await
        .expect("seed Beta");

        repo.replace_book_edges(
            "Beta",
            vec![
                edge("Beta", 10, "Alpha", 2, "related", 0.7), // incoming into Alpha#2
                edge("Beta", 20, "Alpha", 3, "related", 0.6), // incoming into Alpha#3
            ],
        )
        .await
        .expect("seed Beta edges");

        // 1. Deleting Alpha#2 atomically rebuilds Alpha's derived edges (keeping Alpha#1->Alpha#3,
        // removing Alpha#1->Alpha#2) AND prunes incoming Beta#10->Alpha#2 while keeping Beta#20->Alpha#3.
        let deleted = repo
            .delete_entries("Alpha", &[2])
            .await
            .expect("delete Alpha#2");
        assert_eq!(deleted, 1);
        let alpha_edges = repo.list_book_edges("Alpha").await.unwrap();
        assert_eq!(
            alpha_edges,
            vec![edge("Alpha", 1, "Alpha", 3, "mentions", 1.0)]
        );
        let beta_edges = repo.list_book_edges("Beta").await.unwrap();
        assert_eq!(
            beta_edges,
            vec![edge("Beta", 20, "Alpha", 3, "related", 0.6)]
        );

        // 2. Disabling Alpha#3 via upsert_entry IMMEDIATELY purges BOTH Alpha#1->Alpha#3 AND incoming Beta#20->Alpha#3 in the same transaction!
        let mut a3_disabled = a3.clone();
        a3_disabled.disabled = true;
        repo.upsert_entry("Alpha", a3_disabled)
            .await
            .expect("disable Alpha#3");
        assert!(
            repo.list_book_edges("Alpha").await.unwrap().is_empty(),
            "disabling Alpha#3 must purge Alpha#1->Alpha#3 in the same tx"
        );
        assert!(
            repo.list_book_edges("Beta").await.unwrap().is_empty(),
            "dangling incoming edge targeting disabled Alpha#3 must be purged in the same tx"
        );

        // 3. Re-enable Alpha#3 and add Beta->Alpha#3, then replace_book_entries removing Alpha#3.
        repo.upsert_entry("Alpha", a3).await.unwrap();
        repo.replace_book_edges("Beta", vec![edge("Beta", 20, "Alpha", 3, "related", 0.6)])
            .await
            .unwrap();
        assert_eq!(repo.list_book_edges("Beta").await.unwrap().len(), 1);

        repo.replace_book_entries(
            "Alpha",
            vec![make_entry("Alpha", 1, false)],
            WorldBookReplaceMode::ReplaceOnly,
        )
        .await
        .expect("replace Alpha entries removing uid 3");
        assert!(
            repo.list_book_edges("Beta").await.unwrap().is_empty(),
            "replace_book_entries must prune incoming edges referencing removed UIDs in same tx"
        );

        // 4. Add cross-book edge Alpha#1 -> Beta#10 and delete Beta -> cascades edge completely.
        repo.replace_book_edges("Alpha", vec![edge("Alpha", 1, "Beta", 10, "mentions", 1.0)])
            .await
            .unwrap();
        assert_eq!(repo.list_book_edges("Alpha").await.unwrap().len(), 1);
        repo.delete_world_info("Beta").await.expect("delete Beta");
        assert!(
            repo.list_book_edges("Alpha").await.unwrap().is_empty(),
            "deleting target world book must remove all incoming edges atomically"
        );
    }

    #[tokio::test]
    async fn sqlite_world_info_full_book_commit_disabling_bridge_prunes_edges_and_blocks_2hop_bfs()
    {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        let initial_doc = serde_json::json!({
            "entries": {
                "0": {
                    "uid": 1,
                    "key": ["alpha_root"],
                    "comment": "A",
                    "content": "Leads directly to beta_bridge.",
                    "disable": false
                },
                "1": {
                    "uid": 2,
                    "key": ["beta_bridge"],
                    "comment": "B",
                    "content": "Connects onward to gamma_vault.",
                    "disable": false
                },
                "2": {
                    "uid": 3,
                    "key": ["gamma_vault"],
                    "comment": "C",
                    "content": "Hidden terminal vault.",
                    "disable": false
                }
            }
        });
        repo.write_world_info_json("Book", serde_json::to_vec(&initial_doc).unwrap())
            .await
            .expect("write initial full-book json");

        let initial_edges = repo.list_book_edges("Book").await.unwrap();
        assert_eq!(
            initial_edges,
            vec![
                edge("Book", 1, "Book", 2, "mentions", 1.0),
                edge("Book", 2, "Book", 3, "mentions", 1.0),
            ]
        );
        let initial_2hop = repo
            .list_edges_for_entries(&[("Book".into(), 1)], &["Book".into()], 2)
            .await
            .unwrap();
        assert!(
            initial_2hop
                .iter()
                .any(|e| e.source_uid == 2 && e.target_uid == 3),
            "initial 2-hop traversal should reach C via B"
        );

        // Seed an incoming cross-book edge targeting B (uid=2) to verify full-book disable prunes it too.
        repo.upsert_entry("External", make_entry("External", 10, false))
            .await
            .unwrap();
        repo.replace_book_edges(
            "External",
            vec![edge("External", 10, "Book", 2, "related", 0.9)],
        )
        .await
        .unwrap();

        // Full-book commit disables B while keeping exact UID 2.
        let disabled_b_doc = serde_json::json!({
            "entries": {
                "0": {
                    "uid": 1,
                    "key": ["alpha_root"],
                    "comment": "A",
                    "content": "Leads directly to beta_bridge.",
                    "disable": false
                },
                "1": {
                    "uid": 2,
                    "key": ["beta_bridge"],
                    "comment": "B",
                    "content": "Connects onward to gamma_vault.",
                    "disable": true
                },
                "2": {
                    "uid": 3,
                    "key": ["gamma_vault"],
                    "comment": "C",
                    "content": "Hidden terminal vault.",
                    "disable": false
                }
            }
        });
        repo.write_world_info_json("Book", serde_json::to_vec(&disabled_b_doc).unwrap())
            .await
            .expect("commit full-book json disabling B");

        assert!(
            repo.list_book_edges("Book").await.unwrap().is_empty(),
            "disabling B via write_world_info_json must immediately remove A->B and B->C"
        );
        assert!(
            repo.list_book_edges("External").await.unwrap().is_empty(),
            "disabling B via write_world_info_json must immediately prune incoming External->B"
        );
        let after_2hop = repo
            .list_edges_for_entries(&[("Book".into(), 1)], &["Book".into()], 2)
            .await
            .unwrap();
        assert!(
            after_2hop.is_empty(),
            "2-hop BFS from A must NOT reach C after B is disabled: {after_2hop:?}"
        );
    }

    #[tokio::test]
    async fn sqlite_world_info_edit_keys_and_group_preserving_uid_rebuilds_edges_on_upsert_and_json_commit()
     {
        use tt_domain::models::world_info::build_book_graph_edges;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        let mut e1 = make_entry("ShiftBook", 1, false);
        e1.keys = vec!["crimson".to_string()];
        e1.inclusion_group = "OrderA".to_string();
        e1.content = "Seeks obsidian_orb.".to_string();

        let mut e2 = make_entry("ShiftBook", 2, false);
        e2.keys = vec!["crimson".to_string(), "obsidian_orb".to_string()];
        e2.inclusion_group = "OrderA".to_string();
        e2.content = "Vault keeper.".to_string();

        let mut e3 = make_entry("ShiftBook", 3, false);
        e3.keys = vec!["azure".to_string(), "sky_spire".to_string()];
        e3.inclusion_group = "OrderB".to_string();
        e3.content = "Cloud citadel.".to_string();

        repo.upsert_entries_batch("ShiftBook", vec![e1.clone(), e2, e3])
            .await
            .expect("seed ShiftBook");
        assert_eq!(
            repo.list_book_edges("ShiftBook").await.unwrap(),
            vec![
                edge("ShiftBook", 1, "ShiftBook", 2, "mentions", 1.0),
                edge("ShiftBook", 1, "ShiftBook", 2, "same_group", 0.5),
                edge("ShiftBook", 1, "ShiftBook", 2, "shared_key", 0.7),
            ]
        );

        // 1. Keep UID 1, modify keys, group, and content via upsert_entry.
        e1.keys = vec!["azure".to_string()];
        e1.inclusion_group = "OrderB".to_string();
        e1.content = "Climbs toward sky_spire.".to_string();
        repo.upsert_entry("ShiftBook", e1)
            .await
            .expect("upsert modified UID 1");

        let edges_after_upsert = repo.list_book_edges("ShiftBook").await.unwrap();
        let expected_after_upsert =
            build_book_graph_edges(&repo.list_entries("ShiftBook").await.unwrap());
        assert_eq!(edges_after_upsert, expected_after_upsert);
        assert_eq!(
            edges_after_upsert,
            vec![
                edge("ShiftBook", 1, "ShiftBook", 3, "mentions", 1.0),
                edge("ShiftBook", 1, "ShiftBook", 3, "same_group", 0.5),
                edge("ShiftBook", 1, "ShiftBook", 3, "shared_key", 0.7),
            ]
        );

        // 2. Keep exact same UIDs 1, 2, 3, modify keys/group/content via write_world_info_json.
        let json_update = serde_json::json!({
            "entries": {
                "1": {
                    "uid": 1,
                    "key": ["isolated_key"],
                    "group": "",
                    "comment": "Entry 1",
                    "content": "Alone on the ridge.",
                    "disable": false
                },
                "2": {
                    "uid": 2,
                    "key": ["emerald"],
                    "group": "OrderC",
                    "comment": "Entry 2",
                    "content": "Guards emerald_sanctum.",
                    "disable": false
                },
                "3": {
                    "uid": 3,
                    "key": ["emerald", "emerald_sanctum"],
                    "group": "OrderC",
                    "comment": "Entry 3",
                    "content": "Deep forest shrine.",
                    "disable": false
                }
            }
        });
        repo.write_world_info_json("ShiftBook", serde_json::to_vec(&json_update).unwrap())
            .await
            .expect("write_world_info_json editing keys/groups keeping UIDs");

        let edges_after_json = repo.list_book_edges("ShiftBook").await.unwrap();
        let expected_after_json =
            build_book_graph_edges(&repo.list_entries("ShiftBook").await.unwrap());
        assert_eq!(edges_after_json, expected_after_json);
        assert_eq!(
            edges_after_json,
            vec![
                edge("ShiftBook", 2, "ShiftBook", 3, "mentions", 1.0),
                edge("ShiftBook", 2, "ShiftBook", 3, "same_group", 0.5),
                edge("ShiftBook", 2, "ShiftBook", 3, "shared_key", 0.7),
            ]
        );
    }

    #[tokio::test]
    async fn sqlite_world_info_bfs_defensively_blocks_raw_sql_edges_through_disabled_entry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        repo.upsert_entries_batch(
            "GuardBook",
            vec![
                make_entry("GuardBook", 1, false),
                make_entry("GuardBook", 2, true), // disabled bridge
                make_entry("GuardBook", 3, false),
                make_entry("GuardBook", 4, false),
            ],
        )
        .await
        .expect("seed GuardBook");

        // Inject raw stale SQL rows directly into `world_edges` bypassing repository guards.
        lib.with_tx(|tx| {
            let now = now_epoch_ms();
            for (src, dst, weight) in [(1_i64, 2_i64, 1.0_f64), (2, 3, 1.0), (1, 4, 0.9)] {
                tx.execute(
                    "INSERT INTO world_edges
                        (source_book, source_uid, target_book, target_uid, edge_kind, weight, updated_at_ms)
                     VALUES ('GuardBook', ?1, 'GuardBook', ?2, 'mentions', ?3, ?4)",
                    params![src, dst, weight, now],
                )
                .map_err(|e| map_sqlite_error("inject raw world_edge", e))?;
            }
            Ok(())
        })
        .expect("inject raw world_edges");

        let from_active = repo
            .list_edges_for_entries(&[("GuardBook".into(), 1)], &["GuardBook".into()], 2)
            .await
            .expect("2-hop bfs from active anchor");
        assert_eq!(
            from_active,
            vec![edge("GuardBook", 1, "GuardBook", 4, "mentions", 0.9)],
            "BFS must defensively ignore raw SQL edges touching disabled entry 2 and never reach 3"
        );

        let from_disabled = repo
            .list_edges_for_entries(&[("GuardBook".into(), 2)], &["GuardBook".into()], 2)
            .await
            .expect("bfs from disabled anchor");
        assert!(
            from_disabled.is_empty(),
            "BFS from a disabled anchor must return zero edges: {from_disabled:?}"
        );
    }

    #[tokio::test]
    async fn sqlite_world_info_concurrent_writes_keep_world_edges_consistent_with_final_revision() {
        use tt_domain::models::world_info::build_book_graph_edges;

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = Arc::new(SqliteWorldInfoRepository::new(
            Arc::clone(&lib),
            Arc::default(),
            4 * 1024 * 1024,
        ));

        let mut handles = Vec::new();
        for worker in 0..12_i64 {
            let repo = Arc::clone(&repo);
            handles.push(tokio::spawn(async move {
                for iter in 0..4_i64 {
                    if (worker + iter) % 2 == 0 {
                        let mut e1 = make_entry("RaceBook", 1, false);
                        e1.keys = vec![format!("key_{}", (worker + iter) % 3)];
                        e1.inclusion_group = format!("grp_{}", worker % 2);
                        e1.content = format!("Mentions target_{}.", (worker + iter) % 4);

                        let mut e2 = make_entry("RaceBook", 2, (worker + iter) % 3 == 0);
                        e2.keys = vec![
                            format!("key_{}", (worker + iter) % 3),
                            format!("target_{}", (worker + iter) % 4),
                        ];
                        e2.inclusion_group = format!("grp_{}", worker % 2);
                        e2.content = "Secondary entry.".to_string();

                        let mut e3 = make_entry("RaceBook", 3, false);
                        e3.keys = vec![format!("target_{}", (worker + iter + 1) % 4)];
                        e3.inclusion_group = format!("grp_{}", (worker + 1) % 2);
                        e3.content = format!("Mentions key_{}.", (worker + iter) % 3);

                        repo.replace_book_entries(
                            "RaceBook",
                            vec![e1, e2, e3],
                            WorldBookReplaceMode::Upsert,
                        )
                        .await
                        .expect("concurrent replace_book_entries");
                    } else {
                        let uid = 1 + ((worker + iter) % 3);
                        let mut entry = make_entry("RaceBook", uid, iter % 3 == 1);
                        entry.keys = vec![
                            format!("key_{}", iter % 3),
                            format!("target_{}", worker % 4),
                        ];
                        entry.inclusion_group = format!("grp_{}", iter % 2);
                        entry.content = format!(
                            "Updated by worker {worker} referencing key_{}.",
                            (iter + 1) % 3
                        );
                        repo.upsert_entry("RaceBook", entry)
                            .await
                            .expect("concurrent upsert_entry");
                    }
                }
            }));
        }

        for handle in handles {
            handle.await.expect("worker task joined");
        }

        let final_entries = repo
            .list_entries("RaceBook")
            .await
            .expect("list final entries");
        let final_edges = repo
            .list_book_edges("RaceBook")
            .await
            .expect("list final edges");
        let expected_edges = build_book_graph_edges(&final_entries);
        assert_eq!(
            final_edges, expected_edges,
            "final world_edges must match exact derived edges of the final committed revision"
        );
    }

    #[tokio::test]
    async fn sqlite_world_info_optimistic_locking_increments_and_rejects_stale_revisions() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldInfoRepository::new(lib, Arc::default(), 4 * 1024 * 1024);

        async fn staged_commit(
            repo: &SqliteWorldInfoRepository,
            name: &str,
            doc: serde_json::Value,
            expected_revision: Option<i64>,
        ) -> Result<i64, DomainError> {
            let body = serde_json::to_vec(&serde_json::json!({ "name": name, "data": doc }))
                .expect("serialize commit payload");
            let begin = repo
                .begin_commit_with_expected_revision(expected_revision)
                .await?;
            repo.append_commit(&begin.session_id, 0, &body).await?;
            repo.finish_commit_with_revision(&begin.session_id, body.len() as u64)
                .await
        }

        let v1_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["alpha"], "content": "v1 content", "disable": false } }
        });
        let v2_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["alpha"], "content": "v2 content", "disable": false } }
        });
        let stale_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["alpha"], "content": "STALE CLOBBER", "disable": false } }
        });

        // Creating with non-zero expected_revision fails fast without inserting a book.
        let err = staged_commit(&repo, "GuardedLore", v1_doc.clone(), Some(3))
            .await
            .expect_err("non-zero expected_revision on missing book must fail");
        assert!(matches!(err, DomainError::Conflict(_)));
        assert!(
            repo.get_world_book_meta("GuardedLore")
                .await
                .unwrap()
                .is_none()
        );

        // Creating with expected_revision = Some(0) succeeds at revision 1.
        let rev1 = staged_commit(&repo, "GuardedLore", v1_doc, Some(0))
            .await
            .expect("create with expected_revision=0");
        assert_eq!(rev1, 1);

        let (_, read_rev) = repo
            .read_world_info_json_with_revision("GuardedLore")
            .await
            .unwrap()
            .expect("book exists");
        assert_eq!(read_rev, 1);
        let list = repo.list_world_info().await.unwrap();
        assert_eq!(list[0].revision, Some(1));

        // Matching commit increments revision 1 -> 2.
        let rev2 = staged_commit(&repo, "GuardedLore", v2_doc, Some(1))
            .await
            .expect("update with matching expected_revision=1");
        assert_eq!(rev2, 2);

        // Stale staged commit (expected=1, actual=2) fails with Conflict and preserves v2.
        let conflict = staged_commit(&repo, "GuardedLore", stale_doc.clone(), Some(1))
            .await
            .expect_err("stale staged commit must fail with Conflict");
        assert!(matches!(conflict, DomainError::Conflict(_)));
        let (stored_bytes, stored_rev) = repo
            .read_world_info_json_with_revision("GuardedLore")
            .await
            .unwrap()
            .expect("book preserved");
        assert_eq!(stored_rev, 2);
        let stored_text = String::from_utf8(stored_bytes).unwrap();
        assert!(stored_text.contains("v2 content"));
        assert!(!stored_text.contains("STALE CLOBBER"));

        // Single-entry upsert and delete also enforce expected_revision atomically.
        let mut stale_entry = make_entry("GuardedLore", 99, false);
        stale_entry.content = "stale entry".to_string();
        assert!(matches!(
            repo.upsert_entry_with_revision("GuardedLore", stale_entry.clone(), Some(1))
                .await,
            Err(DomainError::Conflict(_))
        ));
        let (_, rev3) = repo
            .upsert_entry_with_revision("GuardedLore", stale_entry, Some(2))
            .await
            .expect("matching entry upsert");
        assert_eq!(rev3, 3);

        assert!(matches!(
            repo.delete_entries_with_revision("GuardedLore", &[99], Some(2))
                .await,
            Err(DomainError::Conflict(_))
        ));
        let (deleted, rev4) = repo
            .delete_entries_with_revision("GuardedLore", &[99], Some(3))
            .await
            .expect("matching entry delete");
        assert_eq!(deleted, 1);
        assert_eq!(rev4, 4);

        // Legacy callers omitting expected_revision (None) stay backward compatible.
        let rev5 = repo
            .write_world_info_json_with_revision(
                "GuardedLore",
                serde_json::to_vec(&stale_doc).unwrap(),
                None,
            )
            .await
            .expect("unconditional write");
        assert_eq!(rev5, 5);
    }

    #[tokio::test]
    async fn sqlite_world_info_snapshot_read_and_concurrent_interleaved_commit_rejects_stale_revision()
     {
        // A-01: Single SQLite Deferred read snapshot guarantees document bytes and revision match,
        // and an external concurrent write between read and commit forces 409 Conflict.
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = Arc::new(SqliteWorldInfoRepository::new(
            lib,
            Arc::default(),
            4 * 1024 * 1024,
        ));

        let v1_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["k"], "content": "snapshot-v1", "disable": false } }
        });
        let rev1 = repo
            .write_world_info_json_with_revision(
                "InterleavedBook",
                serde_json::to_vec(&v1_doc).unwrap(),
                Some(0),
            )
            .await
            .expect("seed v1");
        assert_eq!(rev1, 1);

        // Writer A reads atomic snapshot (bytes + revision).
        let (snap_bytes, snap_rev) = repo
            .read_world_info_json_with_revision("InterleavedBook")
            .await
            .unwrap()
            .expect("snapshot exists");
        assert_eq!(snap_rev, 1);
        assert!(
            String::from_utf8(snap_bytes)
                .unwrap()
                .contains("snapshot-v1")
        );

        // Writer B concurrently updates the book before Writer A commits (revision 1 -> 2).
        let v2_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["k"], "content": "external-v2", "disable": false } }
        });
        let rev2 = repo
            .write_world_info_json_with_revision(
                "InterleavedBook",
                serde_json::to_vec(&v2_doc).unwrap(),
                Some(1),
            )
            .await
            .expect("external v2 commit");
        assert_eq!(rev2, 2);

        // Writer A commits its stale edit carrying snapshot revision 1 -> must fail with Conflict.
        let stale_payload = serde_json::to_vec(&serde_json::json!({
            "name": "InterleavedBook",
            "data": { "entries": { "0": { "uid": 0, "key": ["k"], "content": "stale-a", "disable": false } } }
        }))
        .unwrap();
        let begin = repo
            .begin_commit_with_expected_revision(Some(snap_rev))
            .await
            .unwrap();
        repo.append_commit(&begin.session_id, 0, &stale_payload)
            .await
            .unwrap();
        let err = repo
            .finish_commit_with_revision(&begin.session_id, stale_payload.len() as u64)
            .await
            .expect_err("stale revision commit after external write must return Conflict");
        assert!(matches!(err, DomainError::Conflict(_)));

        // Stress single-snapshot consistency under parallel reads & writes:
        // observed body version tag must always equal observed revision.
        let writer_repo = Arc::clone(&repo);
        let writer = tokio::spawn(async move {
            for step in 3..=22_i64 {
                let doc = serde_json::json!({
                    "entries": {
                        "0": {
                            "uid": 0,
                            "key": ["k"],
                            "content": format!("rev-marker-{step}"),
                            "disable": false
                        }
                    }
                });
                let new_rev = writer_repo
                    .write_world_info_json_with_revision(
                        "InterleavedBook",
                        serde_json::to_vec(&doc).unwrap(),
                        Some(step - 1),
                    )
                    .await
                    .expect("sequential revision write");
                assert_eq!(new_rev, step);
            }
        });
        let reader_repo = Arc::clone(&repo);
        let reader = tokio::spawn(async move {
            for _ in 0..40 {
                let (bytes, rev) = reader_repo
                    .read_world_info_json_with_revision("InterleavedBook")
                    .await
                    .unwrap()
                    .expect("book always exists");
                let text = String::from_utf8(bytes).unwrap();
                if rev >= 3 {
                    assert!(
                        text.contains(&format!("rev-marker-{rev}")),
                        "snapshot mismatch: revision={rev}, body={text}"
                    );
                } else {
                    assert_eq!(rev, 2);
                    assert!(text.contains("external-v2"));
                }
            }
        });
        writer.await.unwrap();
        reader.await.unwrap();
    }

    #[tokio::test]
    async fn sqlite_world_info_concurrent_create_with_expected_revision_zero_allows_single_winner()
    {
        // A-04: Two concurrent creators with expected_revision = Some(0) race on the same name;
        // strictly one succeeds at revision 1, the loser gets Conflict.
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = Arc::new(SqliteWorldInfoRepository::new(
            lib,
            Arc::default(),
            4 * 1024 * 1024,
        ));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let spawn_creator = |tag: &'static str| {
            let repo = Arc::clone(&repo);
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                let payload = serde_json::to_vec(&serde_json::json!({
                    "name": "RaceCreateBook",
                    "data": {
                        "entries": {
                            "0": { "uid": 0, "key": [tag], "content": tag, "disable": false }
                        }
                    }
                }))
                .unwrap();
                let begin = repo
                    .begin_commit_with_expected_revision(Some(0))
                    .await
                    .unwrap();
                repo.append_commit(&begin.session_id, 0, &payload)
                    .await
                    .unwrap();
                barrier.wait().await;
                let res = repo
                    .finish_commit_with_revision(&begin.session_id, payload.len() as u64)
                    .await;
                (tag, res)
            })
        };

        let (r1, r2) = tokio::join!(spawn_creator("creator-a"), spawn_creator("creator-b"));
        let results = [r1.unwrap(), r2.unwrap()];
        let winners: Vec<_> = results
            .iter()
            .filter_map(|(tag, res)| res.as_ref().ok().map(|rev| (*tag, *rev)))
            .collect();
        let conflicts: Vec<_> = results
            .iter()
            .filter(|(_, res)| matches!(res, Err(DomainError::Conflict(_))))
            .collect();

        assert_eq!(winners.len(), 1, "exactly one concurrent creator must win");
        assert_eq!(winners[0].1, 1, "winning creator must land at revision 1");
        assert_eq!(
            conflicts.len(),
            1,
            "losing concurrent creator must fail with Conflict"
        );

        let (stored_bytes, stored_rev) = repo
            .read_world_info_json_with_revision("RaceCreateBook")
            .await
            .unwrap()
            .expect("created book exists");
        assert_eq!(stored_rev, 1);
        assert!(
            String::from_utf8(stored_bytes)
                .unwrap()
                .contains(winners[0].0),
            "persisted book must belong to the winning creator"
        );
    }

    #[tokio::test]
    async fn sqlite_world_info_delete_with_stale_revision_returns_conflict_and_preserves_all_tables()
     {
        // A-05: Deleting with a stale expected_revision fails with Conflict inside the IMMEDIATE
        // transaction and leaves world_books, world_entries, and world_edges completely untouched.
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo = SqliteWorldInfoRepository::new(lib, Arc::default(), 4 * 1024 * 1024);

        let initial_doc = serde_json::json!({
            "entries": {
                "0": {
                    "uid": 0,
                    "key": ["castle"],
                    "content": "The citadel guards the northern river.",
                    "disable": false
                },
                "1": {
                    "uid": 1,
                    "key": ["river"],
                    "content": "Flows past castle walls.",
                    "disable": false
                }
            }
        });
        let rev1 = repo
            .write_world_info_json_with_revision(
                "DeleteGuarded",
                serde_json::to_vec(&initial_doc).unwrap(),
                Some(0),
            )
            .await
            .expect("seed book");
        assert_eq!(rev1, 1);

        let seeded_edges = vec![WorldEdge {
            source_book: "DeleteGuarded".to_string(),
            source_uid: 0,
            target_book: "DeleteGuarded".to_string(),
            target_uid: 1,
            edge_kind: "related".to_string(),
            weight: 1.0,
        }];
        let stored_edge_count = repo
            .replace_book_edges("DeleteGuarded", seeded_edges.clone())
            .await
            .expect("seed world_edges");
        assert_eq!(stored_edge_count, 1);

        // External writer mutates the book, advancing revision 1 -> 2 and rebuilding derived edges.
        let mut updated_entry = make_entry("DeleteGuarded", 2, false);
        updated_entry.content = "Added by concurrent writer".to_string();
        let (_, rev2) = repo
            .upsert_entry_with_revision("DeleteGuarded", updated_entry, Some(1))
            .await
            .expect("external upsert");
        assert_eq!(rev2, 2);

        let edges_before_stale_delete = repo.list_book_edges("DeleteGuarded").await.unwrap();
        assert!(
            !edges_before_stale_delete.is_empty(),
            "world_edges must be populated before stale delete"
        );

        // Stale delete with expected_revision = Some(1) must fail with Conflict and keep all rows intact.
        let err = repo
            .delete_world_info_with_revision("DeleteGuarded", Some(1))
            .await
            .expect_err("stale delete must fail with Conflict");
        assert!(matches!(err, DomainError::Conflict(_)));

        let meta = repo
            .get_world_book_meta("DeleteGuarded")
            .await
            .unwrap()
            .expect("world_books row must remain intact");
        assert_eq!(meta.revision, 2);
        let entries = repo.list_entries("DeleteGuarded").await.unwrap();
        assert_eq!(
            entries.len(),
            3,
            "all world_entries rows must remain intact"
        );
        let edges_after_stale_delete = repo.list_book_edges("DeleteGuarded").await.unwrap();
        assert_eq!(
            edges_after_stale_delete, edges_before_stale_delete,
            "all world_edges rows must remain intact on stale delete"
        );

        // Deleting with the current revision (2) succeeds and cleans all three tables.
        repo.delete_world_info_with_revision("DeleteGuarded", Some(2))
            .await
            .expect("matching revision delete succeeds");
        assert!(
            repo.get_world_book_meta("DeleteGuarded")
                .await
                .unwrap()
                .is_none()
        );
        assert!(repo.list_entries("DeleteGuarded").await.unwrap().is_empty());
        assert!(
            repo.list_book_edges("DeleteGuarded")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn sqlite_world_info_delete_and_recreate_monotonic_revision_blocks_stale_aba_writes_and_deletes()
     {
        // R3-04: Deleting a world book and recreating it with the same name must receive a
        // strictly higher revision (> deleted revision) so a stale window holding the pre-delete
        // expected_revision can NEVER overwrite or delete the recreated book (no ABA).
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        let v1_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["k"], "content": "original-v1", "disable": false } }
        });
        let recreated_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["k"], "content": "recreated-v2", "disable": false } }
        });
        let stale_clobber_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["k"], "content": "STALE-ABA-CLOBBER", "disable": false } }
        });

        let rev1 = repo
            .write_world_info_json_with_revision(
                "AbaBook",
                serde_json::to_vec(&v1_doc).unwrap(),
                Some(0),
            )
            .await
            .expect("create original AbaBook");
        assert_eq!(rev1, 1);

        // Delete Book@rev1, then recreate under the same name with expected_revision = Some(0).
        repo.delete_world_info_with_revision("AbaBook", Some(rev1))
            .await
            .expect("delete AbaBook@rev1");
        let rev_recreated = repo
            .write_world_info_json_with_revision(
                "AbaBook",
                serde_json::to_vec(&recreated_doc).unwrap(),
                Some(0),
            )
            .await
            .expect("recreate AbaBook with expected_revision=0");
        assert!(
            rev_recreated > rev1,
            "recreated book must get strictly higher revision than deleted rev {rev1}, got {rev_recreated}"
        );

        // Stale window holding expected_revision = Some(1) must be rejected on ALL write/delete paths.
        assert!(matches!(
            repo.write_world_info_json_with_revision(
                "AbaBook",
                serde_json::to_vec(&stale_clobber_doc).unwrap(),
                Some(rev1),
            )
            .await,
            Err(DomainError::Conflict(_))
        ));

        let stale_commit_payload = serde_json::to_vec(
            &serde_json::json!({ "name": "AbaBook", "data": stale_clobber_doc }),
        )
        .unwrap();
        let begin = repo
            .begin_commit_with_expected_revision(Some(rev1))
            .await
            .unwrap();
        repo.append_commit(&begin.session_id, 0, &stale_commit_payload)
            .await
            .unwrap();
        assert!(matches!(
            repo.finish_commit_with_revision(&begin.session_id, stale_commit_payload.len() as u64)
                .await,
            Err(DomainError::Conflict(_))
        ));

        let mut stale_entry = make_entry("AbaBook", 0, false);
        stale_entry.content = "STALE-ENTRY".to_string();
        assert!(matches!(
            repo.upsert_entry_with_revision("AbaBook", stale_entry.clone(), Some(rev1))
                .await,
            Err(DomainError::Conflict(_))
        ));
        assert!(matches!(
            repo.replace_book_entries_with_revision(
                "AbaBook",
                vec![stale_entry],
                WorldBookReplaceMode::Upsert,
                Some(rev1),
            )
            .await,
            Err(DomainError::Conflict(_))
        ));
        assert!(matches!(
            repo.delete_entries_with_revision("AbaBook", &[0], Some(rev1))
                .await,
            Err(DomainError::Conflict(_))
        ));
        assert!(matches!(
            repo.delete_world_info_with_revision("AbaBook", Some(rev1))
                .await,
            Err(DomainError::Conflict(_))
        ));

        // Recreated book data and revision remain completely untouched.
        let (stored_bytes, stored_rev) = repo
            .read_world_info_json_with_revision("AbaBook")
            .await
            .unwrap()
            .expect("recreated AbaBook must remain intact");
        assert_eq!(stored_rev, rev_recreated);
        let stored_text = String::from_utf8(stored_bytes).unwrap();
        assert!(stored_text.contains("recreated-v2"));
        assert!(!stored_text.contains("STALE"));

        // Upgraded-DB edge case: pre-watermark row at revision 5 deleted without prior watermark
        // must still raise watermark so same-name recreate lands strictly > 5.
        lib.with_tx(|tx| {
            tx.execute(
                "DELETE FROM schema_meta WHERE key = ?1",
                [WORLD_BOOKS_REVISION_WATERMARK_KEY],
            )
            .map_err(|e| map_sqlite_error("clear watermark", e))?;
            tx.execute(
                "INSERT INTO world_books (name, display_name, book_meta_raw, entry_key_order_json, entry_count, revision, updated_at_ms)
                 VALUES ('LegacyRev5', 'LegacyRev5', '{}', '[]', 0, 5, 100)",
                [],
            )
            .map_err(|e| map_sqlite_error("seed pre-watermark book", e))?;
            Ok(())
        })
        .unwrap();
        repo.delete_world_info_with_revision("LegacyRev5", Some(5))
            .await
            .expect("delete pre-watermark rev5 book");
        let rev_after_legacy = repo
            .write_world_info_json_with_revision(
                "LegacyRev5",
                serde_json::to_vec(&recreated_doc).unwrap(),
                Some(0),
            )
            .await
            .expect("recreate LegacyRev5");
        assert!(
            rev_after_legacy > 5,
            "recreated pre-watermark book must exceed deleted rev 5, got {rev_after_legacy}"
        );
        assert!(matches!(
            repo.delete_world_info_with_revision("LegacyRev5", Some(5))
                .await,
            Err(DomainError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn sqlite_world_info_export_png_embeds_and_replaces_naidata_chunk() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        let v1_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["alpha"], "content": "world-v1", "disable": false } }
        });
        let v2_doc = serde_json::json!({
            "entries": { "0": { "uid": 0, "key": ["beta"], "content": "world-v2", "disable": false } }
        });

        repo.write_world_info_json("LorePng", serde_json::to_vec(&v1_doc).unwrap())
            .await
            .expect("write v1");
        let png_v1 = repo
            .export_world_info_png("LorePng", None)
            .await
            .expect("export v1 png");
        let decoded_v1 =
            SqliteWorldInfoRepository::parse_world_info_png(&png_v1).expect("parse v1 png");
        assert!(String::from_utf8(decoded_v1).unwrap().contains("world-v1"));

        repo.write_world_info_json("LorePng", serde_json::to_vec(&v2_doc).unwrap())
            .await
            .expect("write v2");
        let png_v2 = repo
            .export_world_info_png("LorePng", Some(&png_v1))
            .await
            .expect("export v2 png replacing existing naidata");
        let naidata_chunks = read_text_chunks_from_png(&png_v2)
            .expect("read text chunks")
            .into_iter()
            .filter(|chunk| chunk.keyword.eq_ignore_ascii_case("naidata"))
            .count();
        assert_eq!(naidata_chunks, 1);
        let decoded_v2 =
            SqliteWorldInfoRepository::parse_world_info_png(&png_v2).expect("parse v2 png");
        let decoded_v2_str = String::from_utf8(decoded_v2).unwrap();
        assert!(decoded_v2_str.contains("world-v2"));
        assert!(!decoded_v2_str.contains("world-v1"));
    }

    #[tokio::test]
    async fn sqlite_world_info_entry_headers_and_get_entries_by_keys_return_exact_subsets() {
        use tt_domain::models::world_info::{SelectiveLogic, WorldEntryCharacterFilter};

        let temp = tempfile::tempdir().expect("tempdir");
        let lib = SqliteLibrary::open(temp.path()).expect("open sqlite");
        let repo =
            SqliteWorldInfoRepository::new(Arc::clone(&lib), Arc::default(), 4 * 1024 * 1024);

        let mut a1 = make_entry("BookA", 1, false);
        a1.display_order = 250;
        a1.constant = true;
        a1.selective = true;
        a1.selective_logic = SelectiveLogic::AndAll;
        a1.keys = vec!["alpha".to_string(), "star".to_string()];
        a1.secondary_keys = vec!["nebula".to_string()];
        a1.position = 4;
        a1.depth = 2;
        a1.role = 1;
        a1.outlet_name = "out_a".to_string();
        a1.probability = 85;
        a1.use_probability = false;
        a1.ignore_budget = true;
        a1.scan_depth = Some(6);
        a1.case_sensitive = Some(true);
        a1.match_whole_words = Some(false);
        a1.exclude_recursion = true;
        a1.prevent_recursion = true;
        a1.delay_until_recursion = 2;
        a1.sticky = Some(3);
        a1.cooldown = Some(4);
        a1.delay = Some(1);
        a1.inclusion_group = "grpA".to_string();
        a1.group_override = true;
        a1.group_weight = 50;
        a1.use_group_scoring = Some(true);
        a1.triggers = vec!["normal".to_string()];
        a1.character_filter = Some(WorldEntryCharacterFilter {
            is_exclude: false,
            names: vec!["Alice".to_string()],
            tags: vec!["hero".to_string()],
        });
        a1.decorators = vec!["@@activate".to_string()];
        a1.match_sources_mask = 7;
        a1.content = "Heavy prose body for BookA#1 that headers must not fetch.".to_string();

        let mut a2 = make_entry("BookA", 2, true);
        a2.content = "Disabled entry body.".to_string();

        let mut b10 = make_entry("BookB", 10, false);
        b10.keys = vec!["beta".to_string()];
        b10.content = "Heavy prose body for BookB#10.".to_string();

        repo.upsert_entries_batch("BookA", vec![a1, a2])
            .await
            .expect("seed BookA");
        repo.upsert_entries_batch("BookB", vec![b10])
            .await
            .expect("seed BookB");

        let full_entries = repo
            .list_entries_for_books(&["BookA".to_string(), "BookB".to_string()])
            .await
            .expect("list full entries");
        let expected_headers: Vec<WorldEntryHeader> = full_entries
            .iter()
            .map(WorldEntryHeader::from_entry)
            .collect();

        // Duplicate & empty book names are ignored; every single header field matches `from_entry`.
        let headers = repo
            .list_entry_headers_for_books(&[
                "BookA".to_string(),
                "".to_string(),
                "BookA".to_string(),
                "BookB".to_string(),
            ])
            .await
            .expect("list entry headers");
        assert_eq!(headers, expected_headers);

        // `to_matcher_stub` preserves all header/matching fields while keeping heavy body fields empty.
        let stub = headers[0].to_matcher_stub();
        assert!(stub.content.is_empty());
        assert!(stub.l0_line.is_empty());
        assert!(stub.l1_card.is_empty());
        assert!(stub.extra_raw_json.is_empty());
        assert_eq!(WorldEntryHeader::from_entry(&stub), headers[0]);

        // `get_entries_by_keys` returns the exact requested subset across books with full content.
        let fetched = repo
            .get_entries_by_keys(&[
                ("BookB".to_string(), 10),
                ("BookA".to_string(), 1),
                ("BookA".to_string(), 1),
                ("BookA".to_string(), 999),
                ("".to_string(), 1),
            ])
            .await
            .expect("get entries by keys");
        assert_eq!(fetched.len(), 2);
        assert_eq!(fetched[0].book_name, "BookA");
        assert_eq!(fetched[0].uid, 1);
        assert!(fetched[0].content.contains("Heavy prose body for BookA#1"));
        assert_eq!(fetched[1].book_name, "BookB");
        assert_eq!(fetched[1].uid, 10);
        assert!(fetched[1].content.contains("Heavy prose body for BookB#10"));
    }
}
