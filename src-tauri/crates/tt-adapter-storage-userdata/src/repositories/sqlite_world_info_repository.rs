use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::value::RawValue;
use tokio::fs;

use crate::png_card_metadata::read_text_chunks_from_png;
use crate::repositories::world_info_doc::replacement_world_info_document;
use crate::sqlite_migration::upsert_world_info_in_tx;
use tt_adapter_storage_core::commit_stage::{CommitSessions, PageGeneration};
use tt_adapter_storage_core::png_metadata::{replace_text_chunks, write_text_chunk};
use tt_adapter_storage_core::repositories::list_sorted_world_names;
use tt_adapter_storage_core::sillytavern_sorting::compare_sillytavern_name;
use tt_adapter_storage_core::sqlite::rusqlite::params;
use tt_adapter_storage_core::sqlite::world_info_sql::{
    WORLD_ENTRY_SELECT_COLUMNS, decode_world_entry_row, list_world_books_meta_conn,
    read_world_book_meta, read_world_entries_for_book, read_world_entry_by_uid,
    rebuild_book_world_edges_in_tx, reconstruct_world_book_json_from_conn,
    replace_book_entries_in_tx, upsert_single_entries_in_tx,
};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error, now_epoch_ms, query_vec};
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
    WorldBookReplaceMode, WorldEdge, WorldEntryFtsHit, WorldInfoRepository,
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
    commit_sessions: CommitSessions<()>,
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

    async fn write_world_info_json(&self, name: &str, json: Vec<u8>) -> Result<(), DomainError> {
        let db_name = Self::normalize_world_db_name(name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                upsert_world_info_in_tx(tx, &db_name, &json, now)?;
                Ok(())
            })
            .await
    }

    async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
        self.commit_sessions.begin(()).await
    }

    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.commit_sessions
            .append(session_id, offset, bytes, |()| {})
            .await
    }

    async fn finish_commit(&self, session_id: &str, expected_size: u64) -> Result<(), DomainError> {
        let library = Arc::clone(&self.library);
        self.commit_sessions
            .finish(session_id, expected_size, |session| async move {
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
                        upsert_world_info_in_tx(tx, &db_name, doc_bytes, now)?;
                        Ok(())
                    })
                    .await
            })
            .await
    }

    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.commit_sessions.abort(session_id).await
    }

    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
        let db_name = Self::normalize_world_db_name(name)?;
        let file_name = format!("{db_name}.json");
        self.library
            .tx_async(move |tx| {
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
                Ok(())
            })
            .await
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
                    "SELECT name, display_name, book_meta_raw FROM world_books",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                    [
                        "Prepare list world_info",
                        "Query list world_info",
                        "Read list world_info row",
                    ],
                )?
                .into_iter()
                .map(|(file_id, display_name, book_meta_raw)| {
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

    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError> {
        let mut results = self.upsert_entries_batch(book_name, vec![entry]).await?;
        results.pop().ok_or_else(|| {
            DomainError::InternalError("Upsert entry returned empty result".to_string())
        })
    }

    async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| upsert_single_entries_in_tx(tx, &db_name, entries, now))
            .await
    }

    async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        let db_name = Self::normalize_world_db_name(book_name)?;
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| replace_book_entries_in_tx(tx, &db_name, entries, mode, now))
            .await
    }

    async fn delete_entries(&self, book_name: &str, uids: &[i64]) -> Result<usize, DomainError> {
        if uids.is_empty() {
            return Ok(0);
        }
        let db_name = Self::normalize_world_db_name(book_name)?;
        let uids_owned = uids.to_vec();
        let now = now_epoch_ms();
        self.library
            .tx_async(move |tx| {
                let Some(meta) = read_world_book_meta(tx, &db_name)? else {
                    return Ok(0);
                };
                let mut removed = 0usize;
                let mut removed_keys = std::collections::HashSet::<String>::new();
                for uid in &uids_owned {
                    let keys: Vec<String> = query_vec(
                        tx,
                        "SELECT entry_key FROM world_entries WHERE book_name = ?1 AND uid = ?2",
                        params![&db_name, uid],
                        |r| r.get(0),
                        [
                            "Prepare lookup deleted world_entry key",
                            "Query deleted world_entry key",
                            "Read deleted world_entry key",
                        ],
                    )?;
                    for k in keys {
                        removed_keys.insert(k);
                    }
                    removed += tx
                        .execute(
                            "DELETE FROM world_entries WHERE book_name = ?1 AND uid = ?2",
                            params![&db_name, uid],
                        )
                        .map_err(|e| map_sqlite_error("Delete world_entry by uid", e))?;
                }
                if removed > 0 {
                    let next_order: Vec<String> = meta
                        .entry_key_order
                        .into_iter()
                        .filter(|k| !removed_keys.contains(k))
                        .collect();
                    let order_json = serde_json::to_string(&next_order).map_err(|e| {
                        DomainError::InternalError(format!("Serialize entry_key_order: {e}"))
                    })?;
                    let count: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM world_entries WHERE book_name = ?1",
                            [&db_name],
                            |r| r.get(0),
                        )
                        .map_err(|e| map_sqlite_error("Count remaining world_entries", e))?;
                    tx.execute(
                        "UPDATE world_books
                         SET entry_key_order_json = ?1, entry_count = ?2, revision = revision + 1, updated_at_ms = ?3
                         WHERE name = ?4",
                        params![order_json, count, now, &db_name],
                    )
                    .map_err(|e| map_sqlite_error("Update world_books after delete_entries", e))?;
                    rebuild_book_world_edges_in_tx(tx, &db_name, now)?;
                }
                Ok(removed)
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
        let encoded = BASE64.encode(&json_bytes);
        let container = base_png.unwrap_or(MINIMAL_1X1_PNG);
        let mut chunks = Vec::new();
        write_text_chunk(&mut chunks, "naidata", &encoded);
        replace_text_chunks(container, &["naidata"], &chunks)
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
}
