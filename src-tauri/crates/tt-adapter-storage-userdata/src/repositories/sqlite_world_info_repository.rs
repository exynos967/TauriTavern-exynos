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
use tt_adapter_storage_core::repositories::list_sorted_world_names;
use tt_adapter_storage_core::sillytavern_sorting::compare_sillytavern_name;
use tt_adapter_storage_core::sqlite::{SqliteLibrary, now_epoch_ms, query_optional, query_vec};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::errors::DomainError;
use tt_domain::models::world_info::{
    WORLD_INFO_EXTENSION, sanitize_world_info_file_name, sanitize_world_info_import_name,
};
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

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
            .read_async(move |conn| {
                let raw: Option<String> = query_optional(
                    conn,
                    "SELECT raw_json FROM world_infos WHERE name = ?1",
                    [&db_name],
                    |r| r.get(0),
                    "Read world_info raw_json",
                )?;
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
                "DELETE FROM world_infos WHERE name = ?1",
                db_name,
                "Delete world_info",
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
                    "SELECT name, display_name, extensions_raw FROM world_infos",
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
                .map(|(file_id, display_name, extensions_raw)| {
                    let name = if display_name.is_empty() {
                        file_id.clone()
                    } else {
                        display_name
                    };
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
}
