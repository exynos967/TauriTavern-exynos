use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use rusqlite::{OptionalExtension, params};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::chat_jsonl::RecordPrefix;
use crate::sqlite::{SqliteLibrary, map_sqlite_error};
use tt_contracts::byte_commit::CommitBegin;
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatCommitTarget, ChatSwipeSource,
    RestoredChatPayload,
};

use super::{CommitMeta, SqliteChatRepository};

const COLD_KEY: &str = "tt_swipe_cold";
type Fields<'a> = IndexMap<String, &'a RawValue>;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColdReference {
    source_id: u32,
    record: usize,
}

pub(super) struct VecByteReader {
    data: Vec<u8>,
    offset: usize,
}

impl VecByteReader {
    pub(super) fn new(data: Vec<u8>) -> Self {
        Self { data, offset: 0 }
    }
}

#[async_trait]
impl ByteReader for VecByteReader {
    async fn read_chunk(&mut self, max_bytes: usize) -> Result<Vec<u8>, DomainError> {
        if self.offset >= self.data.len() || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let end = (self.offset + max_bytes).min(self.data.len());
        let chunk = self.data[self.offset..end].to_vec();
        self.offset = end;
        Ok(chunk)
    }
}

/// Snapshot of a chat opened for cold-swipes projection. Captures the header and
/// all original message JSON strings so later replacements of the live chat do
/// not corrupt in-flight cold references.
struct SqliteSwipeSource {
    header_raw: String,
    records: Vec<String>,
}

impl SqliteSwipeSource {
    async fn open(
        library: &Arc<SqliteLibrary>,
        kind: &'static str,
        owner_key: String,
        stem: String,
    ) -> Result<Arc<dyn ChatSwipeSource>, DomainError> {
        let (header_raw, records) = library
            .read_async(move |conn| {
                let row: Option<(i64, String)> = conn
                    .query_row(
                        "SELECT id, header_raw FROM chats
                         WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                        params![kind, owner_key, stem],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Open swipe source header", e))?;
                let Some((chat_id, header_raw)) = row else {
                    return Err(DomainError::NotFound(format!(
                        "Chat not found: {kind}/{owner_key}/{stem}"
                    )));
                };
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare swipe source messages", e))?;
                let records = stmt
                    .query_map([chat_id], |r| r.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query swipe source messages", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| map_sqlite_error("Collect swipe source messages", e))?;
                Ok((header_raw, records))
            })
            .await?;

        Ok(Arc::new(Self {
            header_raw,
            records,
        }))
    }

    fn original_record(&self, record_number: usize) -> Result<&str, DomainError> {
        if record_number == 0 {
            return Err(DomainError::InvalidData(
                "Cold swipe source record 0 is header".to_string(),
            ));
        }
        self.records
            .get(record_number - 1)
            .map(String::as_str)
            .ok_or_else(|| {
                DomainError::InvalidData(format!(
                    "Cold swipe source record {record_number} is unavailable"
                ))
            })
    }
}

fn parse_fields(input: &[u8]) -> Result<Fields<'_>, DomainError> {
    let text = std::str::from_utf8(input)
        .map_err(|e| DomainError::InvalidData(format!("Invalid UTF-8 message: {e}")))?;
    serde_json::from_str(text)
        .map_err(|e| DomainError::InvalidData(format!("Invalid JSON message: {e}")))
}

fn array<'a>(fields: &Fields<'a>, key: &str) -> Option<Vec<&'a RawValue>> {
    serde_json::from_str(fields.get(key)?.get()).ok()
}

fn swipe_arrays<'a>(fields: &Fields<'a>) -> Option<(usize, Vec<&'a RawValue>, Vec<&'a RawValue>)> {
    let index = serde_json::from_str::<usize>(fields.get("swipe_id")?.get()).ok()?;
    let swipes = array(fields, "swipes")?;
    let info = array(fields, "swipe_info")?;
    (swipes.len() > 1 && index < swipes.len() && info.len() == swipes.len())
        .then_some((index, swipes, info))
}

fn write_message_with_swipes(
    output: &mut impl Write,
    fields: &Fields<'_>,
    swipes: &[Option<&RawValue>],
    info: &[Option<&RawValue>],
    cold: Option<&ColdReference>,
) -> io::Result<()> {
    let mut serializer = serde_json::Serializer::new(output);
    let mut map = serde::Serializer::serialize_map(&mut serializer, None)?;
    for (key, value) in fields {
        match key.as_str() {
            "swipes" => map.serialize_entry(key, swipes)?,
            "swipe_info" => map.serialize_entry(key, info)?,
            COLD_KEY => {}
            _ => map.serialize_entry(key, value)?,
        }
    }
    if let Some(cold) = cold {
        map.serialize_entry(COLD_KEY, cold)?;
    }
    map.end()?;
    Ok(())
}

fn project_cold_message(
    raw: &str,
    source_id: u32,
    record_number: usize,
    output: &mut Vec<u8>,
) -> Result<(), DomainError> {
    let fields = parse_fields(raw.as_bytes())?;
    if let Some((index, swipes, info)) = swipe_arrays(&fields)
        && swipes.iter().all(|v| v.get().starts_with('"'))
        && info.iter().all(|v| v.get().starts_with('{'))
    {
        let mut cold_swipes = vec![None; swipes.len()];
        let mut cold_info = vec![None; info.len()];
        cold_swipes[index] = Some(swipes[index]);
        cold_info[index] = Some(info[index]);
        write_message_with_swipes(
            output,
            &fields,
            &cold_swipes,
            &cold_info,
            Some(&ColdReference {
                source_id,
                record: record_number,
            }),
        )
        .map_err(|e| DomainError::InternalError(format!("Project cold swipe failed: {e}")))?;
        return Ok(());
    }
    output.extend_from_slice(raw.as_bytes());
    Ok(())
}

fn restore_cold_record(
    line_bytes: &[u8],
    source_id: u32,
    source: &SqliteSwipeSource,
    output: &mut Vec<u8>,
) -> Result<(), DomainError> {
    let fields = parse_fields(line_bytes)?;
    let Some(cold_raw) = fields.get(COLD_KEY) else {
        output.extend_from_slice(line_bytes);
        return Ok(());
    };
    let cold: ColdReference = serde_json::from_str(cold_raw.get())
        .map_err(|e| DomainError::InvalidData(format!("Invalid cold swipe reference: {e}")))?;
    if cold.source_id != source_id {
        return Err(DomainError::InvalidData(
            "Cold swipe reference belongs to a different source".to_string(),
        ));
    }
    let orig_raw = source.original_record(cold.record)?;
    let orig_fields = parse_fields(orig_raw.as_bytes())?;
    let Some((_, orig_swipes, orig_info)) = swipe_arrays(&orig_fields) else {
        return Err(DomainError::InvalidData(
            "Original cold swipe record lacks swipe arrays".to_string(),
        ));
    };

    let live_swipes: Vec<Option<&RawValue>> = fields
        .get("swipes")
        .ok_or_else(|| DomainError::InvalidData("Missing swipes array on cold record".into()))
        .and_then(|v| {
            serde_json::from_str(v.get())
                .map_err(|e| DomainError::InvalidData(format!("Invalid live swipes: {e}")))
        })?;
    let live_info: Vec<Option<&RawValue>> = fields
        .get("swipe_info")
        .ok_or_else(|| DomainError::InvalidData("Missing swipe_info array on cold record".into()))
        .and_then(|v| {
            serde_json::from_str(v.get())
                .map_err(|e| DomainError::InvalidData(format!("Invalid live swipe_info: {e}")))
        })?;

    if live_swipes.len() < orig_swipes.len() || live_info.len() != live_swipes.len() {
        return Err(DomainError::InvalidData(
            "Cold swipe array cannot be truncated before loading slots".to_string(),
        ));
    }

    let mut restored_swipes: Vec<Option<&RawValue>> = Vec::with_capacity(live_swipes.len());
    let mut restored_info: Vec<Option<&RawValue>> = Vec::with_capacity(live_info.len());
    for idx in 0..live_swipes.len() {
        let s = live_swipes[idx].or_else(|| orig_swipes.get(idx).copied());
        let i = live_info[idx].or_else(|| orig_info.get(idx).copied());
        if s.is_none() || i.is_none() {
            return Err(DomainError::InvalidData(format!(
                "Cold swipe slot {idx} missing in both live and original record"
            )));
        }
        restored_swipes.push(s);
        restored_info.push(i);
    }

    write_message_with_swipes(output, &fields, &restored_swipes, &restored_info, None)
        .map_err(|e| DomainError::InternalError(format!("Restore cold swipe failed: {e}")))?;
    Ok(())
}

#[async_trait]
impl ChatSwipeSource for SqliteSwipeSource {
    fn projection(self: Arc<Self>, source_id: u32) -> Box<dyn ByteReader> {
        let mut out = Vec::with_capacity(self.header_raw.len() + 256);
        out.extend_from_slice(self.header_raw.as_bytes());
        out.push(b'\n');
        let last_idx = self.records.len().saturating_sub(1);
        for (idx, raw) in self.records.iter().enumerate() {
            if idx < last_idx {
                if project_cold_message(raw, source_id, idx + 1, &mut out).is_err() {
                    out.extend_from_slice(raw.as_bytes());
                }
            } else {
                out.extend_from_slice(raw.as_bytes());
            }
            out.push(b'\n');
        }
        Box::new(VecByteReader::new(out))
    }

    async fn record(self: Arc<Self>, record: usize) -> Result<Box<dyn ByteReader>, DomainError> {
        let raw = self.original_record(record)?.as_bytes().to_vec();
        Ok(Box::new(VecByteReader::new(raw)))
    }

    async fn restore_payload(
        self: Arc<Self>,
        source_id: u32,
        input: &Path,
        output: &Path,
        hash: bool,
    ) -> Result<RestoredChatPayload, DomainError> {
        let input = input.to_path_buf();
        let output = output.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let raw = std::fs::read(&input)
                .map_err(|e| DomainError::InternalError(format!("Read cold restore input: {e}")))?;
            let out_file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&output)
                .map_err(|e| {
                    DomainError::InternalError(format!("Create cold restore output: {e}"))
                })?;
            let mut writer = BufWriter::new(out_file);
            let mut hasher = hash.then(Sha256::new);
            let mut prefix = RecordPrefix::default();
            let mut line_buf = Vec::new();
            let mut total_size = 0u64;
            let mut is_header = true;

            for raw_line in raw.split(|&b| b == b'\n') {
                let range = prefix.normalize(raw_line);
                if range.is_empty() {
                    continue;
                }
                let rec = &raw_line[range];
                line_buf.clear();
                if is_header {
                    is_header = false;
                    line_buf.extend_from_slice(rec);
                } else {
                    restore_cold_record(rec, source_id, &self, &mut line_buf)?;
                }
                line_buf.push(b'\n');
                writer.write_all(&line_buf).map_err(|e| {
                    DomainError::InternalError(format!("Write cold restore output: {e}"))
                })?;
                if let Some(ref mut h) = hasher {
                    h.update(&line_buf);
                }
                total_size += line_buf.len() as u64;
            }
            writer.flush().map_err(|e| {
                DomainError::InternalError(format!("Flush cold restore output: {e}"))
            })?;
            Ok(RestoredChatPayload {
                size: total_size,
                sha256: hasher.map(|h| h.finalize().into()),
            })
        })
        .await
        .map_err(|e| DomainError::InternalError(format!("Restore payload task failed: {e}")))?
    }
}

#[async_trait]
impl ChatCommitRepository for SqliteChatRepository {
    async fn open_payload_jsonl(
        &self,
        target: ChatCommitTarget,
    ) -> Result<Box<dyn ByteReader>, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&target)?;
        let bytes = self
            .library
            .read_async(move |conn| Self::build_jsonl_bytes_from_db(conn, kind, &owner_key, &stem))
            .await?;
        Ok(Box::new(VecByteReader::new(bytes)))
    }

    async fn open_payload_json(
        &self,
        target: ChatCommitTarget,
    ) -> Result<Box<dyn ByteReader>, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&target)?;
        let json_bytes = self
            .library
            .read_async(move |conn| {
                let row: Option<(i64, String)> = conn
                    .query_row(
                        "SELECT id, header_raw FROM chats
                         WHERE kind = ?1 AND owner_key = ?2 AND file_name = ?3",
                        params![kind, owner_key, stem],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| map_sqlite_error("Open JSON array header", e))?;
                let Some((chat_id, header_raw)) = row else {
                    return Err(DomainError::NotFound(format!(
                        "Chat not found: {kind}/{owner_key}/{stem}"
                    )));
                };
                let mut out = Vec::with_capacity(header_raw.len() + 256);
                out.push(b'[');
                out.extend_from_slice(header_raw.as_bytes());
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT raw_json FROM chat_messages WHERE chat_id = ?1 ORDER BY msg_idx ASC",
                    )
                    .map_err(|e| map_sqlite_error("Prepare open_payload_json messages", e))?;
                let rows = stmt
                    .query_map([chat_id], |r| r.get::<_, String>(0))
                    .map_err(|e| map_sqlite_error("Query open_payload_json messages", e))?;
                for row in rows {
                    let raw = row.map_err(|e| map_sqlite_error("Read json message row", e))?;
                    out.push(b',');
                    out.extend_from_slice(raw.as_bytes());
                }
                out.push(b']');
                Ok(out)
            })
            .await?;
        Ok(Box::new(VecByteReader::new(json_bytes)))
    }

    async fn open_swipe_source(
        &self,
        target: ChatCommitTarget,
    ) -> Result<Arc<dyn ChatSwipeSource>, DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&target)?;
        SqliteSwipeSource::open(&self.library, kind, owner_key, stem).await
    }

    async fn begin(
        &self,
        target: ChatCommitTarget,
        operation: ChatCommitOperation,
    ) -> Result<CommitBegin, DomainError> {
        // Validate target keys upfront (fail-fast).
        let _ = Self::target_keys(&target)?;
        self.commits.begin(CommitMeta { target, operation }).await
    }

    async fn append(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.commits.append(session_id, offset, bytes, |_| {}).await
    }

    async fn finish(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<ChatCommitTarget, DomainError> {
        let library = Arc::clone(&self.library);
        self.commits
            .finish(session_id, expected_size, |session| async move {
                let target = session.metadata.target;
                let (kind, owner_key, stem) = Self::target_keys(&target)?;
                let op = session.metadata.operation;

                match op {
                    ChatCommitOperation::Payload {
                        force,
                        cold_source: Some(cold),
                    } => {
                        let temp_in = session.stage.path().to_path_buf();
                        let temp_out = session.stage.publish_path();
                        let raw_in = tokio::task::spawn_blocking(move || {
                            session.stage.take_bytes_blocking()
                        })
                        .await
                        .map_err(|e| DomainError::InternalError(e.to_string()))??;
                        if let Some(parent) = temp_in.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        tokio::fs::write(&temp_in, &raw_in).await.map_err(|e| {
                            DomainError::InternalError(format!("Write cold stage input: {e}"))
                        })?;
                        let res = cold
                            .source
                            .restore_payload(cold.id, &temp_in, &temp_out, false)
                            .await;
                        let _ = tokio::fs::remove_file(&temp_in).await;
                        let _ = res?;
                        let restored = tokio::fs::read(&temp_out).await.map_err(|e| {
                            DomainError::InternalError(format!("Read cold restored bytes: {e}"))
                        })?;
                        let _ = tokio::fs::remove_file(&temp_out).await;
                        library
                            .tx_async(move |tx| {
                                Self::upsert_chat_bytes_in_tx(
                                    tx, kind, &owner_key, &stem, &restored, force,
                                )?;
                                Ok(())
                            })
                            .await?;
                    }
                    ChatCommitOperation::Payload {
                        force,
                        cold_source: None,
                    } => {
                        let bytes = tokio::task::spawn_blocking(move || {
                            session.stage.take_bytes_blocking()
                        })
                        .await
                        .map_err(|e| DomainError::InternalError(e.to_string()))??;
                        library
                            .tx_async(move |tx| {
                                Self::upsert_chat_bytes_in_tx(
                                    tx, kind, &owner_key, &stem, &bytes, force,
                                )?;
                                Ok(())
                            })
                            .await?;
                    }
                    ChatCommitOperation::Metadata => {
                        let bytes = tokio::task::spawn_blocking(move || {
                            session.stage.take_bytes_blocking()
                        })
                        .await
                        .map_err(|e| DomainError::InternalError(e.to_string()))??;
                        library
                            .tx_async(move |tx| {
                                Self::update_chat_metadata_in_tx(
                                    tx, kind, &owner_key, &stem, &bytes, None,
                                )
                            })
                            .await?;
                    }
                    ChatCommitOperation::MetadataExtension { namespace } => {
                        let bytes = tokio::task::spawn_blocking(move || {
                            session.stage.take_bytes_blocking()
                        })
                        .await
                        .map_err(|e| DomainError::InternalError(e.to_string()))??;
                        library
                            .tx_async(move |tx| {
                                Self::update_chat_metadata_in_tx(
                                    tx,
                                    kind,
                                    &owner_key,
                                    &stem,
                                    &bytes,
                                    Some(&namespace),
                                )
                            })
                            .await?;
                    }
                }
                Ok(target)
            })
            .await
    }

    async fn abort(&self, session_id: &str) -> Result<(), DomainError> {
        self.commits.abort(session_id).await
    }
}
