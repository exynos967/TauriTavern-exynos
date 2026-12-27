use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use crate::repositories::VecByteReader;
use async_trait::async_trait;
use indexmap::IndexMap;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::chat_jsonl::RecordPrefix;
use crate::sqlite::{SqliteLibrary, query_vec};
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::chat::{
    AppendChatMessageRequest, ChatCommitResult, DeleteChatMessagesRequest, SwitchChatSwipeRequest,
    UpdateChatMessageRequest, UpdateChatMetadataRequest,
};
use tt_domain::errors::DomainError;
use tt_ports::byte_reader::ByteReader;
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatCommitTarget, ChatSwipeSource,
    RestoredChatPayload,
};

use super::{CommitMeta, SqliteChatRepository, append_message_rows, require_chat_row};

const COLD_KEY: &str = "tt_swipe_cold";
type Fields<'a> = IndexMap<String, &'a RawValue>;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColdReference {
    source_id: u32,
    record: usize,
}

/// Snapshot of a chat opened for cold-swipes projection. Captures the header and
/// all original message JSON strings so later replacements of the live chat do
/// not corrupt in-flight cold references.
struct SqliteSwipeSource {
    header_raw: String,
    records: Vec<String>,
    revision: i64,
}

impl SqliteSwipeSource {
    async fn open(
        library: &Arc<SqliteLibrary>,
        kind: &'static str,
        owner_key: String,
        stem: String,
    ) -> Result<Arc<dyn ChatSwipeSource>, DomainError> {
        let (header_raw, records, revision) = library
            .read_async(move |conn| {
                let (chat_id, header_raw, revision): (i64, String, i64) = require_chat_row(
                    conn,
                    kind,
                    &owner_key,
                    &stem,
                    "id, header_raw, revision",
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Open swipe source header",
                )?;
                let records = query_vec(
                    conn,
                    super::CHAT_MESSAGES_SQL,
                    [chat_id],
                    |r| r.get(0),
                    [
                        "Prepare swipe source messages",
                        "Query swipe source messages",
                        "Collect swipe source messages",
                    ],
                )?;
                Ok((header_raw, records, revision))
            })
            .await?;

        Ok(Arc::new(Self {
            header_raw,
            records,
            revision,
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

    pub(super) fn restore_payload_bytes(
        &self,
        source_id: u32,
        input: &[u8],
    ) -> Result<Vec<u8>, DomainError> {
        let mut out = Vec::with_capacity(input.len() + 256);
        let mut prefix = RecordPrefix::default();
        let mut is_header = true;

        for raw_line in input.split(|&b| b == b'\n') {
            let range = prefix.normalize(raw_line);
            if range.is_empty() {
                continue;
            }
            let rec = &raw_line[range];
            if is_header {
                is_header = false;
                out.extend_from_slice(rec);
            } else {
                restore_cold_record(rec, source_id, self, &mut out)?;
            }
            out.push(b'\n');
        }
        Ok(out)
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

fn restore_cold_fields_from_original(
    fields: &Fields<'_>,
    orig_raw: &str,
    output: &mut Vec<u8>,
) -> Result<(), DomainError> {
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

    write_message_with_swipes(output, fields, &restored_swipes, &restored_info, None)
        .map_err(|e| DomainError::InternalError(format!("Restore cold swipe failed: {e}")))?;
    Ok(())
}

/// Restores unloaded `tt_swipe_cold` slots on a single incoming message JSON directly from
/// the existing persisted SQLite `raw_json` row in-memory.
pub(super) fn restore_cold_record_from_existing(
    incoming_raw: &str,
    existing_raw: &str,
) -> Result<String, DomainError> {
    let fields = parse_fields(incoming_raw.as_bytes())?;
    let Some(cold_raw) = fields.get(COLD_KEY) else {
        return Ok(incoming_raw.to_owned());
    };
    let _: ColdReference = serde_json::from_str(cold_raw.get())
        .map_err(|e| DomainError::InvalidData(format!("Invalid cold swipe reference: {e}")))?;
    let mut out = Vec::with_capacity(incoming_raw.len() + existing_raw.len());
    restore_cold_fields_from_original(&fields, existing_raw, &mut out)?;
    String::from_utf8(out)
        .map_err(|e| DomainError::InternalError(format!("Restored cold record UTF-8 error: {e}")))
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
    restore_cold_fields_from_original(&fields, orig_raw, output)
}

#[async_trait]
impl ChatSwipeSource for SqliteSwipeSource {
    fn revision(&self) -> Option<i64> {
        Some(self.revision)
    }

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
            let restored = Self::restore_payload_bytes(&self, source_id, &raw)?;
            let out_file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&output)
                .map_err(|e| {
                    DomainError::InternalError(format!("Create cold restore output: {e}"))
                })?;
            let mut writer = BufWriter::new(out_file);
            writer.write_all(&restored).map_err(|e| {
                DomainError::InternalError(format!("Write cold restore output: {e}"))
            })?;
            writer.flush().map_err(|e| {
                DomainError::InternalError(format!("Flush cold restore output: {e}"))
            })?;
            let sha256 = hash.then(|| {
                let mut h = Sha256::new();
                h.update(&restored);
                h.finalize().into()
            });
            Ok(RestoredChatPayload {
                size: restored.len() as u64,
                sha256,
            })
        })
        .await
        .map_err(|e| DomainError::InternalError(format!("Restore payload task failed: {e}")))?
    }

    async fn restore_payload_bytes(
        self: Arc<Self>,
        source_id: u32,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, DomainError> {
        tokio::task::spawn_blocking(move || Self::restore_payload_bytes(&self, source_id, &input))
            .await
            .map_err(|e| {
                DomainError::InternalError(format!("Restore payload bytes task failed: {e}"))
            })?
    }
}

#[async_trait]
impl ChatCommitRepository for SqliteChatRepository {
    async fn open_payload_jsonl(
        &self,
        target: ChatCommitTarget,
    ) -> Result<Box<dyn ByteReader>, DomainError> {
        let (reader, _) = self.open_payload_jsonl_with_revision(target).await?;
        Ok(reader)
    }

    async fn open_payload_jsonl_with_revision(
        &self,
        target: ChatCommitTarget,
    ) -> Result<(Box<dyn ByteReader>, i64), DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&target)?;
        let (bytes, revision) = self
            .library
            .read_async(move |conn| {
                Self::build_jsonl_bytes_with_revision_from_db(conn, kind, &owner_key, &stem)
            })
            .await?;
        Ok((Box::new(VecByteReader::new(bytes)), revision))
    }

    async fn open_payload_json(
        &self,
        target: ChatCommitTarget,
    ) -> Result<(Box<dyn ByteReader>, i64), DomainError> {
        let (kind, owner_key, stem) = Self::target_keys(&target)?;
        let (json_bytes, revision) = self
            .library
            .read_async(move |conn| {
                let (chat_id, header_raw, revision): (i64, String, i64) = require_chat_row(
                    conn,
                    kind,
                    &owner_key,
                    &stem,
                    "id, header_raw, revision",
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    "Open JSON array header",
                )?;
                let mut out = Vec::with_capacity(header_raw.len() + 256);
                out.push(b'[');
                out.extend_from_slice(header_raw.as_bytes());
                append_message_rows(
                    conn,
                    chat_id,
                    &mut out,
                    b',',
                    [
                        "Prepare open_payload_json messages",
                        "Query open_payload_json messages",
                        "Read json message row",
                    ],
                )?;
                out.push(b']');
                Ok((out, revision))
            })
            .await?;
        Ok((Box::new(VecByteReader::new(json_bytes)), revision))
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
        self.begin_with_expected_revision(target, operation, None)
            .await
    }

    async fn begin_with_expected_revision(
        &self,
        target: ChatCommitTarget,
        operation: ChatCommitOperation,
        expected_revision: Option<i64>,
    ) -> Result<CommitBegin, DomainError> {
        // Validate target keys upfront (fail-fast).
        let _ = Self::target_keys(&target)?;
        self.commits
            .begin(CommitMeta {
                target,
                operation,
                expected_revision,
            })
            .await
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
    ) -> Result<
        (
            ChatCommitTarget,
            Option<tt_contracts::chat::ChatVariableProjection>,
        ),
        DomainError,
    > {
        let (target, projection, _) = self.finish_with_revision(session_id, expected_size).await?;
        Ok((target, projection))
    }

    async fn finish_with_revision(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<
        (
            ChatCommitTarget,
            Option<tt_contracts::chat::ChatVariableProjection>,
            i64,
        ),
        DomainError,
    > {
        let library = Arc::clone(&self.library);
        self.commits
            .finish(session_id, expected_size, |session| async move {
                let target = session.metadata.target;
                let expected_revision = session.metadata.expected_revision;
                let (kind, owner_key, stem) = Self::target_keys(&target)?;
                let op = session.metadata.operation;
                let bytes = session
                    .stage
                    .take_bytes_async(|e| DomainError::InternalError(e.to_string()))
                    .await?;

                let (bytes, op) = match op {
                    ChatCommitOperation::Payload {
                        force,
                        cold_source: Some(cold),
                    } => {
                        let restored = cold.source.restore_payload_bytes(cold.id, bytes).await?;
                        (
                            restored,
                            ChatCommitOperation::Payload {
                                force,
                                cold_source: None,
                            },
                        )
                    }
                    op => (bytes, op),
                };
                let (projection, committed_revision) = library
                    .tx_async(move |tx| {
                        let projection = match op {
                            ChatCommitOperation::Payload { force, .. } => {
                                Self::upsert_chat_bytes_with_revision_in_tx(
                                    tx,
                                    kind,
                                    &owner_key,
                                    &stem,
                                    &bytes,
                                    force,
                                    expected_revision,
                                )?;
                                Self::reconcile_chat_variables(tx, kind, &owner_key, &stem)?
                            }
                            ChatCommitOperation::Metadata => {
                                Self::update_chat_metadata_in_tx(
                                    tx,
                                    kind,
                                    &owner_key,
                                    &stem,
                                    &bytes,
                                    None,
                                    expected_revision,
                                )?;
                                Self::reconcile_chat_variables(tx, kind, &owner_key, &stem)?
                            }
                            ChatCommitOperation::MetadataExtension { namespace } => {
                                let rev = Self::update_chat_metadata_in_tx(
                                    tx,
                                    kind,
                                    &owner_key,
                                    &stem,
                                    &bytes,
                                    Some(&namespace),
                                    expected_revision,
                                )?;
                                return Ok((None, rev));
                            }
                        };
                        // Re-read authoritative committed revision inside the same write tx so
                        // any header projection write made by `reconcile_chat_variables` is reflected.
                        let rev: i64 = require_chat_row(
                            tx,
                            kind,
                            &owner_key,
                            &stem,
                            "revision",
                            |r| r.get(0),
                            "Read committed chat revision",
                        )?;
                        Ok((projection, rev))
                    })
                    .await?;
                Ok((target, projection, committed_revision))
            })
            .await
    }

    async fn abort(&self, session_id: &str) -> Result<(), DomainError> {
        self.commits.abort(session_id).await
    }

    async fn append_chat_message(
        &self,
        request: AppendChatMessageRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        self.append_chat_message_internal(request).await
    }

    async fn update_chat_message(
        &self,
        request: UpdateChatMessageRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        self.update_chat_message_internal(request).await
    }

    async fn delete_chat_messages(
        &self,
        request: DeleteChatMessagesRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        self.delete_chat_messages_internal(request).await
    }

    async fn switch_chat_swipe(
        &self,
        request: SwitchChatSwipeRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        self.switch_chat_swipe_internal(request).await
    }

    async fn update_chat_metadata(
        &self,
        request: UpdateChatMetadataRequest,
    ) -> Result<ChatCommitResult, DomainError> {
        self.update_chat_metadata_direct_internal(request).await
    }
}
