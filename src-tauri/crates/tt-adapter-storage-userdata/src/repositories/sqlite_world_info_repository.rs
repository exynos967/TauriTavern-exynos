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
    reconstruct_world_book_json_from_conn, upsert_single_entries_in_tx,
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
use tt_ports::repositories::world_info_repository::{WorldEntryFtsHit, WorldInfoRepository};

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
            .delete_row_async(
                "DELETE FROM world_books WHERE name = ?1",
                db_name,
                "Delete world_book",
                Some(format!("World info file {file_name} doesn't exist")),
            )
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
                        params![order_json, count, now, db_name],
                    )
                    .map_err(|e| map_sqlite_error("Update world_books after delete_entries", e))?;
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
}
