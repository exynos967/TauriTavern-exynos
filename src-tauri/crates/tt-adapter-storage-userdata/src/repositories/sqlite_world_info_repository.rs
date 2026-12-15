use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::value::RawValue;
use tokio::fs;

use crate::png_card_metadata::read_text_chunks_from_png;
use crate::repositories::file_world_info_repository::{
    extract_world_info_entry, replacement_world_info_document,
};
use crate::sqlite_migration::upsert_world_info_in_tx;
use tt_adapter_storage_core::commit_stage::{CommitSessions, PageGeneration};
use tt_adapter_storage_core::sillytavern_sorting::{
    compare_sillytavern_name, sort_strings_sillytavern_name,
};
use tt_adapter_storage_core::sqlite::rusqlite::{OptionalExtension, params};
use tt_adapter_storage_core::sqlite::{SqliteLibrary, map_sqlite_error, now_epoch_ms};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::world_info::{
    WORLD_INFO_EXTENSION, sanitize_world_info_file_name, sanitize_world_info_import_name,
};
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorldInfoSearchHit {
    pub world_name: String,
    pub uid: String,
    pub comment: String,
    pub keys_text: String,
    pub content: String,
}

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

    /// Surgically updates a single world info entry in SQLite (updating only the
    /// affected `world_info_entries` row, its FTS5 index row, and the `entries[uid]`
    /// field in `world_infos.raw_json` via `JsonDocument` without parsing sibling entries).
    pub async fn upsert_world_info_entry(
        &self,
        world_name: &str,
        uid: &str,
        entry_json: &[u8],
    ) -> Result<(), DomainError> {
        let db_name = Self::normalize_world_db_name(world_name)?;
        let uid_owned = uid.to_owned();
        let entry_val: serde_json::Value = serde_json::from_slice(entry_json).map_err(|e| {
            DomainError::InvalidData(format!("Invalid world info entry JSON: {e}"))
        })?;
        if !entry_val.is_object() {
            return Err(DomainError::InvalidData(
                "World info entry must be a JSON object".to_string(),
            ));
        }
        let raw_entry_value = RawValue::from_string(
            std::str::from_utf8(entry_json)
                .map_err(|e| DomainError::InvalidData(format!("Invalid UTF-8 entry JSON: {e}")))?
                .to_owned(),
        )
        .map_err(|e| DomainError::InvalidData(format!("Invalid entry JSON: {e}")))?;

        let parsed_entry = extract_world_info_entry(&uid_owned, 0, &entry_val);
        let now = now_epoch_ms();

        self.library
            .tx_async(move |tx| {
                let raw_doc: Option<String> = tx
                    .query_row(
                        "SELECT raw_json FROM world_infos WHERE name = ?1",
                        [&db_name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Load world_info for entry update", e))?;
                let Some(raw_doc) = raw_doc else {
                    return Err(DomainError::NotFound(format!(
                        "World info '{}' doesn't exist",
                        db_name
                    )));
                };

                let mut doc = JsonDocument::parse(raw_doc.as_bytes()).map_err(|e| {
                    DomainError::InvalidData(format!("Corrupt world_info JSON '{}': {e}", db_name))
                })?;
                let entries_obj = doc.object_entry(&["entries"]).map_err(|e| {
                    DomainError::InvalidData(format!(
                        "World info '{}' entries is not an object: {e}",
                        db_name
                    ))
                })?;
                entries_obj.set(&uid_owned, raw_entry_value);
                let updated_raw = doc.to_string();

                tx.execute(
                    "INSERT INTO world_info_entries
                        (world_name, uid, comment, keys_text, secondary_keys_text, content, entry_raw_json, entry_order)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(world_name, uid) DO UPDATE SET
                        comment = excluded.comment,
                        keys_text = excluded.keys_text,
                        secondary_keys_text = excluded.secondary_keys_text,
                        content = excluded.content,
                        entry_raw_json = excluded.entry_raw_json,
                        entry_order = excluded.entry_order",
                    params![
                        db_name,
                        parsed_entry.uid,
                        parsed_entry.comment,
                        parsed_entry.keys_text,
                        parsed_entry.secondary_keys_text,
                        parsed_entry.content,
                        parsed_entry.entry_raw_json,
                        parsed_entry.entry_order,
                    ],
                )
                .map_err(|e| map_sqlite_error("Upsert single world_info_entry", e))?;

                let entry_count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM world_info_entries WHERE world_name = ?1",
                        [&db_name],
                        |r| r.get(0),
                    )
                    .map_err(|e| map_sqlite_error("Count world_info_entries", e))?;

                tx.execute(
                    "UPDATE world_infos SET raw_json = ?1, entry_count = ?2, updated_at_ms = ?3 WHERE name = ?4",
                    params![updated_raw, entry_count, now, db_name],
                )
                .map_err(|e| map_sqlite_error("Update world_infos raw_json", e))?;

                Ok(())
            })
            .await
    }

    /// Searches world info entries using the SQLite FTS5 trigram index (with automatic
    /// `INSTR` fallback for 1–2 char queries that are shorter than a trigram).
    pub async fn search_world_info_entries(
        &self,
        world_name: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<WorldInfoSearchHit>, DomainError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let world_filter = match world_name {
            Some(name) if !name.is_empty() => Some(Self::normalize_world_db_name(name)?),
            _ => None,
        };
        let q = trimmed.to_owned();
        let limit_i64 = limit.min(500) as i64;

        self.library
            .read_async(move |conn| {
                let use_fts = q.chars().count() >= 3;
                let mut hits = Vec::new();
                if use_fts {
                    let fts_expr = format!("\"{}\"", q.replace('"', "\"\""));
                    let sql = if world_filter.is_some() {
                        "SELECT e.world_name, e.uid, e.comment, e.keys_text, e.content
                         FROM world_info_entries_fts f
                         JOIN world_info_entries e ON e.id = f.rowid
                         WHERE world_info_entries_fts MATCH ?1 AND e.world_name = ?2
                         ORDER BY e.entry_order ASC, e.id ASC
                         LIMIT ?3"
                    } else {
                        "SELECT e.world_name, e.uid, e.comment, e.keys_text, e.content
                         FROM world_info_entries_fts f
                         JOIN world_info_entries e ON e.id = f.rowid
                         WHERE world_info_entries_fts MATCH ?1
                         ORDER BY e.world_name ASC, e.entry_order ASC, e.id ASC
                         LIMIT ?2"
                    };
                    let mut stmt = conn
                        .prepare_cached(sql)
                        .map_err(|e| map_sqlite_error("Prepare world_info FTS5 search", e))?;
                    let map_row = |row: &tt_adapter_storage_core::sqlite::rusqlite::Row<'_>| {
                        Ok(WorldInfoSearchHit {
                            world_name: row.get(0)?,
                            uid: row.get(1)?,
                            comment: row.get(2)?,
                            keys_text: row.get(3)?,
                            content: row.get(4)?,
                        })
                    };
                    if let Some(ref wf) = world_filter {
                        let rows = stmt
                            .query_map(params![fts_expr, wf, limit_i64], map_row)
                            .map_err(|e| map_sqlite_error("Query world_info FTS5", e))?;
                        for row in rows {
                            hits.push(
                                row.map_err(|e| map_sqlite_error("Read world_info FTS5 row", e))?,
                            );
                        }
                    } else {
                        let rows = stmt
                            .query_map(params![fts_expr, limit_i64], map_row)
                            .map_err(|e| map_sqlite_error("Query world_info FTS5", e))?;
                        for row in rows {
                            hits.push(
                                row.map_err(|e| map_sqlite_error("Read world_info FTS5 row", e))?,
                            );
                        }
                    }
                } else {
                    let needle = q.to_lowercase();
                    let sql = if world_filter.is_some() {
                        "SELECT world_name, uid, comment, keys_text, content
                         FROM world_info_entries
                         WHERE world_name = ?2 AND (
                             INSTR(LOWER(comment), ?1) > 0
                             OR INSTR(LOWER(keys_text), ?1) > 0
                             OR INSTR(LOWER(secondary_keys_text), ?1) > 0
                             OR INSTR(LOWER(content), ?1) > 0
                         )
                         ORDER BY entry_order ASC, id ASC
                         LIMIT ?3"
                    } else {
                        "SELECT world_name, uid, comment, keys_text, content
                         FROM world_info_entries
                         WHERE INSTR(LOWER(comment), ?1) > 0
                            OR INSTR(LOWER(keys_text), ?1) > 0
                            OR INSTR(LOWER(secondary_keys_text), ?1) > 0
                            OR INSTR(LOWER(content), ?1) > 0
                         ORDER BY world_name ASC, entry_order ASC, id ASC
                         LIMIT ?2"
                    };
                    let mut stmt = conn
                        .prepare_cached(sql)
                        .map_err(|e| map_sqlite_error("Prepare world_info short search", e))?;
                    let map_row = |row: &tt_adapter_storage_core::sqlite::rusqlite::Row<'_>| {
                        Ok(WorldInfoSearchHit {
                            world_name: row.get(0)?,
                            uid: row.get(1)?,
                            comment: row.get(2)?,
                            keys_text: row.get(3)?,
                            content: row.get(4)?,
                        })
                    };
                    if let Some(ref wf) = world_filter {
                        let rows = stmt
                            .query_map(params![needle, wf, limit_i64], map_row)
                            .map_err(|e| map_sqlite_error("Query world_info short search", e))?;
                        for row in rows {
                            hits.push(
                                row.map_err(|e| map_sqlite_error("Read world_info row", e))?,
                            );
                        }
                    } else {
                        let rows = stmt
                            .query_map(params![needle, limit_i64], map_row)
                            .map_err(|e| map_sqlite_error("Query world_info short search", e))?;
                        for row in rows {
                            hits.push(
                                row.map_err(|e| map_sqlite_error("Read world_info row", e))?,
                            );
                        }
                    }
                }
                Ok(hits)
            })
            .await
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
            .read_async(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT raw_json FROM world_infos WHERE name = ?1",
                        [&db_name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Read world_info raw_json", e))?;
                let Some(raw) = raw else {
                    return Ok(None);
                };
                serde_json::from_str::<&RawValue>(&raw).map_err(|error| {
                    DomainError::InvalidData(format!("World info {db_name}: {error}"))
                })?;
                Ok(Some(raw.into_bytes()))
            })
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
                let bytes = tokio::task::spawn_blocking(move || stage.take_bytes_blocking())
                    .await
                    .map_err(|error| {
                        DomainError::InternalError(format!("World info commit task failed: {error}"))
                    })??;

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
            .write_async(move |conn| {
                let deleted = conn
                    .execute("DELETE FROM world_infos WHERE name = ?1", [&db_name])
                    .map_err(|e| map_sqlite_error("Delete world_info", e))?;
                if deleted == 0 {
                    return Err(DomainError::NotFound(format!(
                        "World info file {} doesn't exist",
                        file_name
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
                let mut stmt = conn
                    .prepare_cached("SELECT name FROM world_infos")
                    .map_err(|e| map_sqlite_error("Prepare list world_names", e))?;
                let mut names = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query list world_names", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Read list world_names row", e))?;
                sort_strings_sillytavern_name(&mut names);
                Ok(names)
            })
            .await
    }

    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
        self.library
            .read_async(|conn| {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT name, display_name, extensions_raw FROM world_infos",
                    )
                    .map_err(|e| map_sqlite_error("Prepare list world_info", e))?;
                let mut rows: Vec<(String, WorldInfoListItem)> = stmt
                    .query_map([], |row| {
                        let file_id: String = row.get(0)?;
                        let display_name: String = row.get(1)?;
                        let extensions_raw: String = row.get(2)?;
                        Ok((file_id, display_name, extensions_raw))
                    })
                    .map_err(|e| map_sqlite_error("Query list world_info", e))?
                    .map(|res| {
                        let (file_id, display_name, extensions_raw) =
                            res.map_err(|e| map_sqlite_error("Read list world_info row", e))?;
                        let name = if display_name.is_empty() {
                            file_id.clone()
                        } else {
                            display_name
                        };
                        let extensions = RawValue::from_string(extensions_raw).unwrap_or_else(|_| {
                            RawValue::from_string("{}".to_owned()).expect("`{}` is JSON")
                        });
                        let sort_key = format!("{file_id}.json");
                        Ok((
                            sort_key,
                            WorldInfoListItem {
                                file_id,
                                name,
                                extensions,
                            },
                        ))
                    })
                    .collect::<Result<Vec<_>, DomainError>>()?;

                rows.sort_by(|(left_key, _), (right_key, _)| {
                    compare_sillytavern_name(left_key, right_key)
                });
                Ok(rows.into_iter().map(|(_, item)| item).collect())
            })
            .await
    }
}
